//! The only module that knows metal2vulkan. A guest object number is
//! independent of a Vulkan allocation or an index in the runtime's arrays.
pub(crate) mod arguments;
#[cfg(pvg_copy_timing)]
mod copy_timing;
mod direct;
mod imports;
mod ordered;
mod render;
pub(crate) mod scanout;
mod staging;
mod texture_pages;
// The live worker owns one device. Parallel device lifetimes in the same
// GPU test process can hang on the GB10. CPU scanout leases also use this
// lock in tests because they contribute to the same process-wide byte count.
#[cfg(test)]
pub(crate) static TEST_DEVICE: std::sync::Mutex<()> = std::sync::Mutex::new(());
use crate::abi::{Encoder, Op, Segment, Side, Texture2D};
use crate::blit;
use crate::memory::{BufferRange, ImageLayout, View};
use anyhow::{Context, Result, bail, ensure};
pub(crate) use imports::SurfaceBuffer;
use metal2vulkan_runtime as rt;
use staging::Backing;
pub(crate) use staging::Shape;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttachmentUse {
    General,
    BufferTexture,
    LinearAllowed,
    Adaptive,
    DiscardedColor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
    Standalone,
    InPlace,
    Copied,
}

struct Texture {
    image: rt::Texture,
    _index: Option<IndexLease>,
    desc: Texture2D,
    // A texture outlives deletion or reuse of its guest buffer number.
    // Hold the same allocation for row blits as the runtime image does.
    rows: Option<(ImageLayout, Rc<rt::Buffer>)>,
    backing: Backing,
}

// Each retained image holds a descriptor slot. Heap images hold only a
// placement on an existing block. Standalone colors also have a byte cap.
const MAX_PLACEMENTS: usize = 32;
const MAX_SPARE_COLORS: usize = 64;

// Metal object IDs are local to a task. The descriptor arrays are shared
// by every task on the same Vulkan device, even when guest IDs overlap.
#[derive(Default)]
struct Indices {
    granted: u32,
    free: Vec<u32>,
}
// The optional compiler can release sampler leases on its own thread.
type IndexPool = Arc<Mutex<Indices>>;
struct IndexLease(u32, IndexPool);
impl Drop for IndexLease {
    fn drop(&mut self) {
        self.1.lock().unwrap().free.push(self.0);
    }
}
// GPU work is drained before the live task may release any object.
// Drop the runtime state before making its descriptor slots available.
struct State<T> {
    object: T,
    _slots: Vec<IndexLease>,
}
impl<T> std::ops::Deref for State<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.object
    }
}
#[derive(Default)]
struct Profile {
    imports: u64,
    import_bytes: u64,
    encode_us: u64,
    wait_us: u64,
    gpu_us: u64,
    exec_us: u64,
    scan_us: u64,
    segments: u64,
    grouped: u64,
}

/// Maximum number of ready packets considered together by the live FIFO.
pub(crate) const GROUP_LIMIT: usize = 16;

pub struct Recording {
    buffer: rt::CommandBuffer,
    restore: Restore,
    start: Option<std::time::Instant>,
    count: u64,
}

// The restore may already be reading guest pages when encoding, adding
// a completion handler or committing the guest commands fails. Never
// return host access (including a retry) until that read has drained.
struct Restore(Option<rt::CommandBuffer>);

impl Drop for Restore {
    fn drop(&mut self) {
        if let Some(upload) = &self.0 {
            let _ = upload.wait_until_completed();
        }
    }
}

pub struct Completion {
    buffer: rt::CommandBuffer,
    restore: Restore,
}
impl Completion {
    pub fn ready(&self) -> bool {
        matches!(
            self.buffer.status(),
            rt::CommandBufferStatus::Completed | rt::CommandBufferStatus::Error
        )
    }
}

pub struct Gpu {
    profile: Option<Rc<RefCell<Profile>>>,
    heaps: BTreeMap<u32, (rt::Block, u64)>,
    // Keep the same Rc in every texture that can outlive its guest buffer.
    buffers: BTreeMap<u32, Rc<rt::Buffer>>,
    guest_imports: imports::GuestImports,
    clear_upload: Rc<std::cell::OnceCell<rt::Buffer>>,
    textures: BTreeMap<u32, Rc<Texture>>,
    // Only idle standalone memoryless images. Each task owns its own list.
    spare_colors: Vec<Rc<Texture>>,
    spare_placements: Vec<Rc<Texture>>,
    pipelines: BTreeMap<u32, arguments::Kernel>,
    tests: BTreeMap<u32, rt::DepthStencilState>,
    fences: BTreeMap<u32, rt::Fence>,
    graphics: BTreeMap<u32, render::Graphics>,
    samplers: BTreeMap<u32, State<rt::SamplerState>>,
    sampler_indices: IndexPool,
    indices: IndexPool,
    gb10: bool,
    ordered: Option<Rc<ordered::Compiler>>,
    pending: Vec<rt::CommandBuffer>,
    queue: rt::CommandQueue,
    device: rt::Device,
}

impl Texture2D {
    pub(crate) fn needs_staging(self) -> Result<bool> {
        let format = rt::PixelFormat::try_from(self.format)
            .map_err(|_| anyhow::anyhow!("unknown pixel format {}", self.format))?;
        Ok(metal2vulkan::metal::format::is_depth_stencil(format)
            || (self.storage == 2 && self.usage & 4 != 0))
    }
}

// Repeatedly loading the NVIDIA ICD can fail on GB10. Share the instance
// while retaining separate devices and descriptor tables for each check.
static INSTANCE: std::sync::OnceLock<Result<rt::Instance>> = std::sync::OnceLock::new();

impl Gpu {
    pub(crate) fn wait_for_devices() -> Result<()> {
        // Device destruction runs asynchronously, including after the last
        // Device handle drops. Wait before the replay process unloads Vulkan.
        if let Some(Ok(instance)) = INSTANCE.get() {
            ensure!(
                instance.wait_until_devices_torn_down(std::time::Duration::from_secs(10)),
                "Vulkan device did not retire"
            );
        }
        Ok(())
    }

    pub(crate) fn quiesce(&self, timeout: std::time::Duration) -> bool {
        let start = std::time::Instant::now();
        if let Some(compiler) = &self.ordered
            && !compiler.stop(timeout)
        {
            return false;
        }
        self.device.quiesce(timeout.saturating_sub(start.elapsed()))
    }

    pub fn new() -> Result<Self> {
        Self::create(false, texture_pages::from_env)
    }

    pub(crate) fn new_live() -> Result<Self> {
        Self::create(true, texture_pages::from_env)
    }

    pub(crate) fn is_gb10(&self) -> bool {
        self.gb10
    }

    fn create(
        live: bool,
        pages: impl FnOnce() -> Option<Arc<dyn rt::TexturePages>>,
    ) -> Result<Self> {
        #[cfg(test)]
        Self::wait_for_devices()?;
        let instance = INSTANCE
            .get_or_init(|| Ok(rt::Instance::new(&[])?))
            .as_ref()
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let physical = instance
            .physical_devices()?
            .into_iter()
            .next()
            .context("no Vulkan device")?;
        // SAFETY: this instance enumerated the physical device above.
        let properties = unsafe {
            instance
                .raw()
                .1
                .get_physical_device_properties(physical.raw())
        };
        let gb10 = (properties.vendor_id, properties.device_id) == (0x10de, 0x2e12);
        let mut options = rt::DeviceOptions::default();
        if cfg!(target_os = "linux") && gb10 {
            // Report a stalled submission before the runtime probes for device loss.
            options.progress_interval = std::time::Duration::from_secs(1);
            options.texture_pages = pages();
        }
        if live && gb10 {
            // GB10 can serialize queue submissions behind a Vulkan free.
            // Allow reuse across compositor bursts while the pool is small.
            options.private_idle_age = std::time::Duration::from_secs(15);
        }
        options.pipeline_cache_dir = std::env::var_os("VVV_C1_CACHE").map(Into::into);
        let device = rt::Device::new(&physical, options)?;
        let queue = device.new_command_queue(64)?;
        eprintln!(
            "metal2vulkan reports unified memory = {}",
            device.has_unified_memory()
        );
        Ok(Self {
            profile: std::env::var_os("VVV_C1_PROFILE").map(|_| Rc::default()),
            device,
            queue,
            tests: BTreeMap::new(),
            fences: BTreeMap::new(),
            graphics: BTreeMap::new(),
            samplers: BTreeMap::new(),
            sampler_indices: Arc::default(),
            indices: Arc::default(),
            gb10,
            ordered: None,
            pending: Vec::new(),
            heaps: BTreeMap::new(),
            buffers: BTreeMap::new(),
            guest_imports: Default::default(),
            clear_upload: Default::default(),
            textures: BTreeMap::new(),
            spare_colors: Vec::new(),
            spare_placements: Vec::new(),
            pipelines: BTreeMap::new(),
        })
    }

    pub fn task(&self) -> Self {
        Self {
            profile: self.profile.clone(),
            heaps: BTreeMap::new(),
            buffers: BTreeMap::new(),
            guest_imports: self.guest_imports.task(),
            clear_upload: self.clear_upload.clone(),
            textures: BTreeMap::new(),
            spare_colors: Vec::new(),
            spare_placements: Vec::new(),
            pipelines: BTreeMap::new(),
            tests: BTreeMap::new(),
            fences: BTreeMap::new(),
            graphics: BTreeMap::new(),
            samplers: BTreeMap::new(),
            pending: Vec::new(),
            sampler_indices: self.sampler_indices.clone(),
            indices: self.indices.clone(),
            gb10: self.gb10,
            ordered: self.ordered.clone(),
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }
    pub fn contains(&self, id: u32) -> bool {
        self.heaps.contains_key(&id)
            || self.buffers.contains_key(&id)
            || self.textures.contains_key(&id)
            || self.pipelines.contains_key(&id)
            || self.tests.contains_key(&id)
            || self.fences.contains_key(&id)
            || self.graphics.contains_key(&id)
            || self.samplers.contains_key(&id)
    }
    pub fn delete(&mut self, id: u32) {
        // Live object deletion follows retirement of every queued user.
        // Keep the descriptor lease with the image until it is evicted.
        if let Some(texture) = self.textures.remove(&id)
            && Rc::strong_count(&texture) == 1
        {
            match texture.backing {
                Backing::DiscardedColor => self.recycle_color(texture),
                Backing::SampledSurface => {
                    if let Some(image) = Rc::into_inner(texture) {
                        self.guest_imports.recycle_image(image);
                    }
                }
                Backing::Heap { heap, block, .. }
                    if self.heaps.get(&heap).is_some_and(|h| h.0.id == block) =>
                {
                    if self.spare_placements.len() == MAX_PLACEMENTS {
                        self.spare_placements.remove(0);
                    }
                    self.spare_placements.push(texture);
                }
                _ => {}
            }
        }
        if let Some(buffer) = self.buffers.remove(&id) {
            self.guest_imports.retire(&buffer);
        }
        if let Some((owner, _)) = self.heaps.remove(&id) {
            self.spare_placements
                .retain(|t| !matches!(t.backing, Backing::Heap { block, .. } if block == owner.id));
        }
    }

    fn recycle_color(&mut self, texture: Rc<Texture>) {
        // Leave room for small layers alongside two 4K RGBA16Float
        // attachments. Otherwise a single small layer can evict a 4K one.
        const MAX_TEXELS: u64 = (160 << 20) / 8;
        let texels = |t: &Texture| u64::from(t.desc.width) * u64::from(t.desc.height);
        let mut total = texels(&texture);
        if total > MAX_TEXELS {
            return;
        }
        for old in &self.spare_colors {
            total += texels(old);
        }
        while self.spare_colors.len() >= MAX_SPARE_COLORS || total > MAX_TEXELS {
            total -= texels(&self.spare_colors.remove(0));
        }
        self.spare_colors.push(texture);
    }

    pub fn delete_object(&mut self, code: u32, id: u32) {
        match code {
            1002 => {
                self.tests.remove(&id);
            }
            1003 => {
                self.samplers.remove(&id);
            }
            1006 => {
                self.pipelines.remove(&id);
            }
            1007 => {
                self.graphics.remove(&id);
            }
            1009 => {
                self.fences.remove(&id);
            }
            _ => {}
        }
    }
    fn index(&self, class: rt::IndexClass) -> Result<IndexLease, rt::Error> {
        let pool = if class == rt::IndexClass::Sampler {
            &self.sampler_indices
        } else {
            &self.indices
        };
        let mut indices = pool.lock().unwrap();
        let i = match indices.free.pop() {
            Some(i) => i,
            None => {
                let first = class.range().start + indices.granted;
                self.device.grant_indices(class, first, 1)?;
                indices.granted += 1;
                first
            }
        };
        Ok(IndexLease(i, pool.clone()))
    }

    /// Place disjoint guest buffer views on the same import. The runtime
    /// retires it after the final buffer and any queued uses of it are gone.
    pub fn import(&mut self, view: View, ranges: &[BufferRange]) -> Result<()> {
        self.import_block(view, ranges).map(drop)
    }

    fn import_view(&self, view: View) -> Result<rt::Block> {
        let ptr = view.base();
        let len = view.len() as u64;
        if let Some(p) = &self.profile {
            let mut p = p.borrow_mut();
            p.imports += 1;
            p.import_bytes += len;
        }
        let release = Box::new(move || drop(view));
        // SAFETY: the release callback owns the complete, fixed, shared RW
        // mapping. The RAM file is sealed against shrinking. On refusal the
        // runtime drops the closure without retaining the pointer.
        let (block, _) = unsafe { self.device.import_host_memory(ptr, len, Some(release)) }
            .context("import guest RAM by host pointer")?;
        Ok(block)
    }

    fn import_block(&mut self, view: View, ranges: &[BufferRange]) -> Result<rt::Block> {
        view.validate(ranges)?;
        for range in ranges {
            ensure!(
                !self.buffers.contains_key(&range.id),
                "live buffer {}",
                range.id
            );
        }
        let block = self.import_view(view)?;
        let mut buffers = Vec::with_capacity(ranges.len());
        for &BufferRange { id, offset, size } in ranges {
            let buffer = self.device.new_buffer(block.id, offset, size, None)?;
            buffers.push((id, Rc::new(buffer)));
        }
        self.buffers.extend(buffers);
        Ok(block)
    }

    pub fn pipeline(&mut self, id: u32, metallib: &[u8]) -> Result<()> {
        self.compute_pipeline(id, metallib, &Default::default())
    }
    pub fn compute_pipeline(
        &mut self,
        id: u32,
        metallib: &[u8],
        spec: &crate::abi::state::Compute,
    ) -> Result<()> {
        ensure!(!self.pipelines.contains_key(&id), "duplicate pipeline {id}");
        let mut descriptor = rt::ComputePipelineDescriptor::new(Self::stage(metallib)?);
        descriptor.max_total_threads_per_threadgroup = spec.max;
        descriptor.threadgroup_size_is_multiple_of_execution_width = spec.multiple;
        descriptor.support_indirect_command_buffers = spec.indirect;
        for (&slot, &value) in &spec.buffers {
            descriptor.buffers.insert(slot, value.try_into()?);
        }
        let device = &self.device;
        let mut slots = Vec::new();
        let pipeline = device
            .new_compute_pipeline_state(&descriptor, |s| self.sampler_ids(&mut slots, s.len()))
            .with_context(|| format!("compile compute pipeline {id}"))?;
        pipeline.set_tag(u64::from(id));
        self.pipelines.insert(
            id,
            arguments::Kernel {
                state: State {
                    object: pipeline,
                    _slots: slots,
                },
                function: arguments::Shader::new(descriptor.kernel),
            },
        );
        Ok(())
    }

    fn stage(metallib: &[u8]) -> Result<rt::StageSource> {
        Self::library_stage(rt::Library::from_metallib(metallib)?)
    }

    fn library_stage(lib: rt::Library) -> Result<rt::StageSource> {
        ensure!(lib.len() == 1, "expected a single function");
        let name = lib.functions().next().context("empty library")?.name;
        Ok(rt::StageSource::Function(rt::FunctionDescriptor::new(
            lib.function(name)?,
        )))
    }

    // A pipeline's constexpr samplers occupy the same array as explicit
    // samplers. Keep every grant until that pipeline is deleted.
    fn sampler_ids(
        &self,
        slots: &mut Vec<IndexLease>,
        count: usize,
    ) -> Result<Vec<u32>, rt::Error> {
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            let lease = self.index(rt::IndexClass::Sampler)?;
            ids.push(lease.0);
            slots.push(lease);
        }
        Ok(ids)
    }

    fn swizzle([r, g, b, a]: [u8; 4]) -> Result<rt::TextureSwizzleChannels> {
        let channel = |c: u8| {
            rt::TextureSwizzle::try_from(u32::from(c))
                .map_err(|_| anyhow::anyhow!("bad swizzle {c}"))
        };
        Ok(rt::TextureSwizzleChannels::new(
            channel(r)?,
            channel(g)?,
            channel(b)?,
            channel(a)?,
        ))
    }
    /// Key 1 is a maximum, so only expose a contiguous prefix of the
    /// sample counts the live decoder and the runtime can both handle.
    pub(crate) fn max_samples(&self) -> u32 {
        [2, 4]
            .into_iter()
            .take_while(|&n| self.device.supports_texture_sample_count(n))
            .last()
            .unwrap_or(1)
    }

    fn descriptor(spec: Texture2D, _use: AttachmentUse) -> Result<rt::TextureDescriptor> {
        let Texture2D {
            samples,
            width,
            height,
            format,
            usage,
            storage,
            swizzle,
        } = spec;
        let format = rt::PixelFormat::try_from(format)
            .map_err(|_| anyhow::anyhow!("unknown pixel format {format}"))?;
        let ty = match samples {
            1 => rt::TextureType::Type2D,
            2 | 4 => rt::TextureType::Type2DMultisample,
            _ => bail!("invalid sample count {samples}"),
        };
        let mut desc = rt::TextureDescriptor::new(ty, format, width, height);
        desc.sample_count = samples;
        #[cfg(pvg_linear)]
        {
            desc.allow_host_linear_attachment = _use == AttachmentUse::LinearAllowed;
        }
        desc.swizzle = Self::swizzle(swizzle)?;
        desc.storage_mode = match storage {
            0 => rt::StorageMode::Shared,
            1 => rt::StorageMode::Managed,
            2 => rt::StorageMode::Private,
            3 => rt::StorageMode::Memoryless,
            _ => bail!("invalid storage mode {storage}"),
        };
        desc.usage = rt::TextureUsage::try_from(usage)
            .map_err(|_| anyhow::anyhow!("unknown usage {usage}"))?;
        Ok(desc)
    }
    fn register_texture(
        &self,
        id: u32,
        spec: Texture2D,
        format: rt::PixelFormat,
    ) -> Result<Option<IndexLease>> {
        let usage = spec.usage;
        ensure!(!self.textures.contains_key(&id), "duplicate texture {id}");
        let reached = usage == 0
            || usage & (3 | 0x10000) != 0
            || (usage & 4 != 0 && !metal2vulkan::metal::format::is_depth_stencil(format));
        let lease = reached
            .then(|| self.index(rt::IndexClass::Texture))
            .transpose()?;
        Ok(lease)
    }
    pub fn texture_view(
        &mut self,
        id: u32,
        base: u32,
        format: u32,
        kind: u32,
        (levels, slices): (std::ops::Range<u32>, std::ops::Range<u32>),
        channels: Option<[u8; 4]>,
    ) -> Result<()> {
        let parent = self
            .textures
            .get(&base)
            .context("missing view parent")?
            .clone();
        let mut spec = parent.desc;
        spec.format = format;
        spec.width = (spec.width >> levels.start).max(1);
        spec.height = (spec.height >> levels.start).max(1);
        let fmt = rt::PixelFormat::try_from(format)
            .map_err(|_| anyhow::anyhow!("bad pixel format {format}"))?;
        let lease = self.register_texture(id, spec, fmt)?;
        let index = lease.as_ref().map(|i| i.0);
        let ty = match (kind, spec.samples) {
            (2 | 3 | 5 | 6 | 7, 1) => kind.try_into()?,
            (4, 2 | 4) => rt::TextureType::Type2DMultisample,
            _ => bail!("view and parent sample counts differ"),
        };
        let image = if let Some(channels) = channels {
            let swizzle = Self::swizzle(channels)?;
            spec.swizzle = channels;
            parent
                .image
                .new_texture_view_with_swizzle(fmt, ty, levels, slices, swizzle, index)?
        } else {
            parent
                .image
                .new_texture_view(fmt, ty, levels, slices, index)?
        };
        // Views follow the general image. Keep its aliases on that image
        // as well, without releasing a descriptor used by queued work.
        if let Backing::Adaptive(alt) = &parent.backing {
            alt.enabled.set(false);
        }
        self.textures.insert(
            id,
            Rc::new(Texture {
                image,
                backing: Backing::View(parent),
                _index: lease,
                desc: spec,
                rows: None,
            }),
        );
        Ok(())
    }
    pub fn planar(
        &mut self,
        id: u32,
        spec: Texture2D,
        planes: &[(u64, u64)],
        format: u32,
    ) -> Result<bool> {
        let desc = Self::descriptor(spec, AttachmentUse::General)?;
        if metal2vulkan::metal::format::plane_formats(desc.pixel_format).is_none()
            && metal2vulkan::metal::format::second_plane(desc.pixel_format).is_none()
        {
            return Ok(false);
        }
        let layout = planes
            .try_into()
            .map_err(|_| anyhow::anyhow!("expected two planes for {format:#x}"))?;
        let range = match &format.to_be_bytes() {
            b"420f" | b"xf20" | b"444f" => rt::YCbCrRange::Full,
            _ => rt::YCbCrRange::Video,
        };
        let lease = self.register_texture(id, spec, desc.pixel_format)?;
        let buffer = self.buffer(id)?;
        let image = buffer.new_ycbcr_texture(
            &desc,
            lease.as_ref().map(|l| l.0),
            layout,
            (range, rt::YCbCrMatrix::Bt601),
        )?;
        // Planar images have no retained row buffer. Their views can still
        // reference the import after deletion. Bypass reuse for this stream.
        self.guest_imports.forget(buffer);
        self.textures.insert(
            id,
            Rc::new(Texture {
                image,
                backing: Backing::Direct,
                _index: lease,
                desc: spec,
                rows: None,
            }),
        );
        Ok(true)
    }
    fn heap_descriptor(spec: Texture2D, levels: u32) -> Result<rt::TextureDescriptor> {
        let mut desc = Self::descriptor(spec, AttachmentUse::General)?;
        desc.mipmap_level_count = levels;
        Ok(desc)
    }
    pub fn heap_size(&self, spec: Texture2D, levels: u32) -> Result<(u64, u64)> {
        let desc = Self::heap_descriptor(spec, levels)?;
        let fit = self.device.heap_texture_size_and_align(&desc)?;
        Ok((fit.size, fit.align))
    }
    pub fn private_heap(&mut self, id: u32, size: u64) -> Result<()> {
        ensure!((1..=1 << 32).contains(&size), "invalid heap size");
        ensure!(!self.heaps.contains_key(&id), "duplicate heap {id}");
        let block = self.device.take_block(rt::MemoryClass::Private, size)?;
        self.heaps.insert(id, (block, size));
        Ok(())
    }
    fn range(&self, id: u32) -> Result<rt::HeapRange> {
        let (block, len) = self.heaps.get(&id).context("missing heap")?;
        Ok(rt::HeapRange {
            block: block.id,
            offset: 0,
            len: *len,
        })
    }
    pub fn heap_buffer(&mut self, id: u32, heap: u32, offset: u64, length: u64) -> Result<()> {
        let b = self
            .device
            .new_heap_buffer(self.range(heap)?, offset, length)?;
        self.buffers.insert(id, Rc::new(b));
        Ok(())
    }
    pub fn heap_texture(
        &mut self,
        id: u32,
        spec: Texture2D,
        levels: u32,
        heap: u32,
        offset: u64,
    ) -> Result<()> {
        let range = self.range(heap)?;
        // A private heap placement has no initial clear. Keep the runtime
        // placement alive so writes via other aliases still invalidate its
        // layout. A matching guest heap number alone can refer to new bytes.
        let cache = levels == 1 && spec.storage == 2 && spec.samples == 1 && spec.format == 115;
        if cache
            && let Some(i) = self.spare_placements.iter().rposition(|t| {
                t.desc == spec
                    && matches!(t.backing, Backing::Heap { block, offset: at, .. }
                        if block == range.block && at == offset)
            })
        {
            ensure!(!self.textures.contains_key(&id), "duplicate texture {id}");
            self.textures.insert(id, self.spare_placements.remove(i));
            return Ok(());
        }
        let desc = Self::heap_descriptor(spec, levels)?;
        let lease = self.register_texture(id, spec, desc.pixel_format)?;
        let image =
            self.device
                .new_heap_texture(&desc, lease.as_ref().map(|l| l.0), range, offset)?;
        self.textures.insert(
            id,
            Rc::new(Texture {
                image,
                backing: if cache {
                    Backing::Heap {
                        heap,
                        block: range.block,
                        offset,
                    }
                } else {
                    Backing::Direct
                },
                _index: lease,
                desc: spec,
                rows: None,
            }),
        );
        Ok(())
    }
    pub(crate) fn buffer_length(&self, id: u32) -> Result<u64> {
        Ok(self.buffer(id)?.length())
    }
    #[cfg(test)]
    pub fn buffer_gpu_address(&self, id: u32) -> Result<u64> {
        Ok(self.buffer(id)?.gpu_address())
    }

    fn bound_buffer(&self, id: u32, offset: u64) -> Result<Option<&rt::Buffer>> {
        if id == 0 {
            return Ok(None);
        }
        let buffer = self.buffer(id)?;
        ensure!(offset < buffer.length(), "buffer {id} offset out of bounds");
        Ok(Some(buffer))
    }

    fn bound_sampler(&self, id: u32) -> Result<Option<&rt::SamplerState>> {
        if id == 0 {
            return Ok(None);
        }
        Ok(Some(
            self.samplers
                .get(&id)
                .with_context(|| format!("missing sampler {id}"))?,
        ))
    }

    pub fn sampler_host_info(&self, id: u32) -> Result<[u64; 2]> {
        let resource = self
            .bound_sampler(id)?
            .context("missing sampler")?
            .gpu_resource_id();
        Ok([resource.to_bits(), u64::from(resource.index)])
    }

    pub fn texture_host_info(&self, id: u32) -> Result<[u64; 2]> {
        let texture = self.texture_by_id(id)?;
        // The guest can retain this ID in an argument buffer. Keep later
        // passes on the same image, as for a persistent texture view.
        if let Backing::Adaptive(alt) = &texture.backing {
            alt.enabled.set(false);
        }
        let resource = texture.image.gpu_resource_id();
        Ok([resource.to_bits(), u64::from(resource.index)])
    }

    pub fn compute_info(&self, id: u32) -> Result<([u64; 3], bool)> {
        let p = self
            .pipelines
            .get(&id)
            .context("missing compute pipeline")?;
        Ok((
            [
                p.state.max_total_threads_per_threadgroup().into(),
                p.state.thread_execution_width().into(),
                p.state.static_threadgroup_memory_length().into(),
            ],
            p.state.support_indirect_command_buffers(),
        ))
    }
    pub fn texture(
        &mut self,
        id: u32,
        spec: Texture2D,
        layout: Option<ImageLayout>,
        policy: AttachmentUse,
    ) -> Result<Placement> {
        ensure!(
            layout.is_none() || spec.samples == 1,
            "multisampled linear texture"
        );
        let mut desc = Self::descriptor(spec, policy)?;
        // Creating a linear image over a host import waits for a save
        // and restore of the guest pixels. A retired shader-read image
        // already in place over this same live buffer needs neither.
        let sampled = policy == AttachmentUse::Adaptive
            && spec.usage == 1
            && spec.storage <= 1
            && layout.is_some_and(|rows| rows.buffer == id);
        if sampled && let Some(rows) = layout {
            ensure!(!self.textures.contains_key(&id), "duplicate texture {id}");
            if let Some(image) = self
                .guest_imports
                .take_image(self.shared_buffer(id)?, rows, spec)
            {
                self.textures.insert(id, Rc::new(image));
                return Ok(Placement::InPlace);
            }
        }
        // Small shared glyphs often arrive in batches. Creating an in-place
        // host image blocks the CPU on a layout transition for each glyph.
        // Let the runtime restore the rows on use, including after CPU edits.
        desc.prefer_host_copy = policy == AttachmentUse::BufferTexture
            && spec.storage == 0
            && spec.usage == 1
            && layout.is_some_and(|rows| {
                rows.row_bytes
                    .checked_mul(spec.height.into())
                    .is_some_and(|n| n <= 1 << 20)
            });
        // A persistent image may be read before the first write. Only a
        // memoryless color discarded on entry and exit can skip a fresh
        // allocation and the runtime's initial zero fill.
        let discarded = policy == AttachmentUse::DiscardedColor
            && layout.is_none()
            && desc.storage_mode == rt::StorageMode::Memoryless
            && desc.pixel_format == rt::PixelFormat::RGBA16Float
            && spec.samples == 1
            && spec.usage == 5;
        if discarded && let Some(i) = self.spare_colors.iter().rposition(|t| t.desc == spec) {
            ensure!(!self.textures.contains_key(&id), "duplicate texture {id}");
            self.textures.insert(id, self.spare_colors.remove(i));
            return Ok(Placement::Standalone);
        }
        let lease = self.register_texture(id, spec, desc.pixel_format)?;
        let index = lease.as_ref().map(|l| l.0);
        // Unified memory alone doesn't imply that a linear image supports
        // this usage. Preserve the guest's usage bits in both paths.
        let (image, placement, rows) = match layout {
            Some(place) => {
                let buffer = self.shared_buffer(place.buffer)?;
                let offset = place.offset;
                let pitch = place.row_bytes;
                let (image, placement) = match buffer.texture_copy_cause(&desc, offset, pitch)? {
                    None => (
                        buffer.new_texture_in_place(&desc, index, offset, pitch)?,
                        Placement::InPlace,
                    ),
                    Some(cause) => {
                        if crate::trace() {
                            eprintln!(
                                "texture {id} needs a separate image for {cause:?} {spec:?} pitch={pitch}"
                            );
                        }
                        (
                            buffer.new_texture(&desc, index, offset, pitch)?,
                            Placement::Copied,
                        )
                    }
                };
                (image, placement, Some((place, buffer.clone())))
            }
            None => (
                self.device.new_texture(&desc, index)?,
                Placement::Standalone,
                None,
            ),
        };
        let backing = match layout {
            Some(_) if sampled && placement == Placement::InPlace => Backing::SampledSurface,
            Some(place) if policy == AttachmentUse::Adaptive && placement == Placement::Copied => {
                self.direct_image(id, spec, place)?
            }
            None if discarded => Backing::DiscardedColor,
            _ => Backing::Direct,
        };
        self.textures.insert(
            id,
            Rc::new(Texture {
                image,
                backing,
                _index: lease,
                desc: spec,
                rows,
            }),
        );
        Ok(placement)
    }

    // Paged textures can own a buffer under the same ID. Only a plain
    // buffer has no texture validity or staging state to refresh.
    pub(crate) fn plain_buffer(&self, id: u32) -> bool {
        self.buffers.contains_key(&id) && !self.textures.contains_key(&id)
    }

    fn buffer(&self, id: u32) -> Result<&rt::Buffer> {
        Ok(self.shared_buffer(id)?.as_ref())
    }

    fn shared_buffer(&self, id: u32) -> Result<&Rc<rt::Buffer>> {
        match self.buffers.get(&id) {
            Some(buffer) => Ok(buffer),
            None => self.paged_buffer(id),
        }
    }

    pub(crate) fn texture_info(&self, id: u32) -> Result<Texture2D> {
        Ok(self.texture_by_id(id)?.desc)
    }

    fn texture_by_id(&self, id: u32) -> Result<&Texture> {
        self.textures
            .get(&id)
            .map(Rc::as_ref)
            .with_context(|| format!("missing texture {id}"))
    }

    fn image(&self, id: u32) -> Result<&rt::Texture> {
        Ok(&self.texture_by_id(id)?.image)
    }

    fn transfer(
        &self,
        encoder: &mut rt::BlitCommandEncoder,
        from: Side,
        to: Side,
        size: [u32; 3],
    ) -> Result<()> {
        // Name the real buffers to the runtime so it orders earlier image
        // writes and sees the buffer write before later texture consumers.
        let buffer = |side| match side {
            Side::Buffer { id, .. } => self.buffer(id),
            Side::Texture { id, .. } => self
                .texture_by_id(id)?
                .rows
                .as_ref()
                .map(|(_, buffer)| buffer.as_ref())
                .context("missing linear texture backing"),
        };
        if let Some(rows) = blit::plan(
            from,
            to,
            size,
            |id| {
                let texture = self.texture_by_id(id)?;
                Ok(blit::Image {
                    desc: texture.desc,
                    layout: texture.rows.as_ref().map(|(layout, _)| *layout),
                })
            },
            |side| {
                let b = buffer(side)?;
                Ok(blit::Allocation {
                    block: b.block().get(),
                    offset: b.offset(),
                    length: b.length(),
                })
            },
        )? {
            let src = buffer(from)?;
            let dst = buffer(to)?;
            for i in 0..u64::from(rows.count) {
                encoder.copy_from_buffer_to_buffer(
                    src,
                    rows.from.offset + i * rows.from.row_bytes,
                    dst,
                    rows.to.offset + i * rows.to.row_bytes,
                    rows.bytes,
                )?;
            }
            return Ok(());
        }
        let place = |origin, level, slice| rt::TexturePlace {
            level,
            origin,
            slice,
        };
        let layout = |offset, row_bytes, image_bytes| rt::BufferLayout {
            offset,
            bytes_per_row: row_bytes,
            bytes_per_image: image_bytes,
        };
        match (from, to) {
            (
                Side::Buffer {
                    id,
                    offset,
                    row_bytes,
                    image_bytes,
                },
                Side::Texture {
                    id: dst,
                    origin,
                    level,
                    slice,
                },
            ) => encoder.copy_from_buffer(
                self.buffer(id)?,
                layout(offset, row_bytes, image_bytes),
                size,
                self.image(dst)?,
                place(origin, level, slice),
            )?,
            (
                Side::Texture {
                    id: src,
                    origin,
                    level,
                    slice,
                },
                Side::Buffer {
                    id,
                    offset,
                    row_bytes,
                    image_bytes,
                },
            ) => encoder.copy_from_texture_to_buffer(
                self.image(src)?,
                place(origin, level, slice),
                size,
                self.buffer(id)?,
                layout(offset, row_bytes, image_bytes),
            )?,
            (
                Side::Texture {
                    id: src,
                    origin: a,
                    level: sa,
                    slice: src_slice,
                },
                Side::Texture {
                    id: dst,
                    origin: b,
                    level: sb,
                    slice: dst_slice,
                },
            ) => encoder.copy_from_texture(
                self.image(src)?,
                place(a, sa, src_slice),
                size,
                self.image(dst)?,
                place(b, sb, dst_slice),
            )?,
            _ => bail!("missing texture in image transfer"),
        }
        Ok(())
    }

    pub fn new_fence(&mut self, id: u32) {
        self.fences.insert(id, self.device.new_fence());
    }

    fn fence(&self, id: u32) -> Result<&rt::Fence> {
        self.fences
            .get(&id)
            .with_context(|| format!("missing fence {id}"))
    }

    fn encode(
        &self,
        cb: &rt::CommandBuffer,
        segment: &Segment,
        ordered: Option<&rt::Texture>,
    ) -> Result<()> {
        match segment.encoder {
            Encoder::Render { width, height } => {
                self.render(cb, width, height, &segment.ops, ordered)?
            }
            Encoder::Compute => {
                let mut encoder = cb.compute_command_encoder(rt::DispatchType::Serial)?;
                for op in &segment.ops {
                    match *op {
                        Op::Pipeline(id) => encoder.set_compute_pipeline_state(
                            &self
                                .pipelines
                                .get(&id)
                                .with_context(|| format!("missing pipeline {id}"))?
                                .state,
                        )?,
                        Op::Arguments {
                            stage: None,
                            slot,
                            ref bytes,
                        } => encoder.set_bytes(bytes, slot)?,
                        Op::UseResources {
                            ref ids,
                            usage,
                            stages: None,
                        } => {
                            let usage = resource_usage(usage)?;
                            for &id in ids {
                                let resource = if let Some(image) = self.textures.get(&id) {
                                    rt::Resource::Texture(image.sampled())
                                } else {
                                    rt::Resource::Buffer(self.buffer(id)?)
                                };
                                encoder.use_resource(resource, usage)?;
                            }
                        }
                        Op::Buffer { slot, id, offset } => {
                            encoder.set_buffer(self.bound_buffer(id, offset)?, offset, slot)?;
                        }
                        Op::Texture { slot, id } => {
                            let texture = (id != 0).then(|| self.texture_by_id(id)).transpose()?;
                            encoder.set_texture(texture.map(|t| t.sampled()), slot)?;
                        }
                        Op::Sampler { slot, id } => {
                            encoder.set_sampler_state(self.bound_sampler(id)?, slot)?
                        }
                        Op::GroupMemory { bytes, slot } => {
                            encoder.set_threadgroup_memory_length(bytes, slot)?
                        }
                        Op::Threads(grid, threads) => encoder.dispatch_threads(grid, threads)?,
                        Op::BufferOffset { slot, offset } => {
                            encoder.set_buffer_offset(offset, slot)?
                        }
                        Op::Imageblock(w, h) => encoder.set_imageblock_size(w, h)?,
                        Op::Dispatch { groups, threads } => {
                            encoder.dispatch_threadgroups(groups, threads)?
                        }
                        Op::DispatchIndirect {
                            threads,
                            offset,
                            id,
                        } => {
                            // A previous GPU pass can write the group counts. Let the runtime
                            // check the range and track this buffer as an indirect read.
                            encoder.dispatch_threadgroups_with_indirect_buffer(
                                self.buffer(id)?,
                                offset,
                                threads,
                            )?
                        }
                        Op::Barrier => encoder.memory_barrier(),
                        Op::UpdateFence(id) => encoder.update_fence(self.fence(id)?)?,
                        Op::WaitForFence(id) => encoder.wait_for_fence(self.fence(id)?)?,
                        _ => {
                            bail!("non-compute operation")
                        }
                    }
                }
                encoder.end_encoding();
            }
            Encoder::Blit => {
                let mut encoder = cb.blit_command_encoder()?;
                for op in &segment.ops {
                    match *op {
                        Op::UpdateFence(id) => encoder.update_fence(self.fence(id)?)?,
                        Op::WaitForFence(id) => encoder.wait_for_fence(self.fence(id)?)?,
                        Op::CopyLevels {
                            src,
                            dst,
                            source_level,
                            destination_level,
                            count,
                        } => {
                            let source = self.image(src)?;
                            let dest = self.image(dst)?;
                            let a = source.descriptor();
                            let b = dest.descriptor();
                            ensure!(
                                count > 0
                                    && source_level
                                        .checked_add(count)
                                        .is_some_and(|n| n <= a.mipmap_level_count)
                                    && destination_level
                                        .checked_add(count)
                                        .is_some_and(|n| n <= b.mipmap_level_count),
                                "copy outside texture levels"
                            );
                            for i in 0..count {
                                let from = source_level + i;
                                let to = destination_level + i;
                                let size = [a.width, a.height, a.depth].map(|n| (n >> from).max(1));
                                if from == 0 && to == 0 && size[2] == 1 {
                                    // Packed IOSurfaces can use a single buffer copy.
                                    let side = |id| Side::Texture {
                                        slice: 0,
                                        id,
                                        origin: [0; 3],
                                        level: 0,
                                    };
                                    self.transfer(&mut encoder, side(src), side(dst), size)?;
                                } else {
                                    let place = |level| rt::TexturePlace {
                                        level,
                                        ..Default::default()
                                    };
                                    encoder.copy_from_texture(
                                        source,
                                        place(from),
                                        size,
                                        dest,
                                        place(to),
                                    )?;
                                }
                            }
                        }
                        Op::Mipmaps(id) => encoder.generate_mipmaps(self.image(id)?)?,
                        Op::Fill {
                            id,
                            start,
                            end,
                            value,
                        } => encoder.fill_buffer(self.buffer(id)?, start..end, value)?,
                        Op::Copy {
                            src,
                            dst,
                            from,
                            to,
                            size,
                        } => encoder.copy_from_buffer_to_buffer(
                            self.buffer(src)?,
                            from,
                            self.buffer(dst)?,
                            to,
                            size,
                        )?,
                        Op::Transfer { from, to, size } => self
                            .transfer(&mut encoder, from, to, size)
                            .with_context(|| format!("blit {op:?}"))?,
                        _ => bail!("non-blit operation"),
                    }
                }
                encoder.end_encoding();
            }
        }
        Ok(())
    }

    fn submit(&mut self, segments: &[Segment], tag: u64) -> Result<()> {
        for (i, segment) in segments.iter().enumerate() {
            let cb = self.queue.command_buffer()?;
            cb.set_tag(tag);
            self.encode(&cb, segment, self.ordered_target(&segment.ops, true))
                .with_context(|| format!("encode segment {i}"))?;
            cb.commit()?;
            self.pending.push(cb);
        }
        Ok(())
    }

    fn complete(cb: &rt::CommandBuffer) -> Result<()> {
        cb.wait_until_completed()?;
        ensure!(
            cb.status() == rt::CommandBufferStatus::Completed,
            "GPU completion failed: {:?}",
            cb.error()
        );
        Ok(())
    }

    pub fn run(&mut self, segments: &[Segment]) -> Result<()> {
        self.run_tagged(segments, 0)
    }

    pub fn run_tagged(&mut self, segments: &[Segment], tag: u64) -> Result<()> {
        let start = self.start_sample();
        let mut result = self.submit(segments, tag);
        if let Some(time) = start {
            let mut p = self.profile.as_ref().unwrap().borrow_mut();
            p.encode_us += time.elapsed().as_micros() as u64;
            p.segments += segments.len() as u64;
        }
        let wait = self.start_sample();
        // Drain every successful submission before returning host access,
        // including when a later encode or a completion fails.
        for cb in self.pending.drain(..) {
            result = result.and(Self::complete(&cb));
            if let Some(profile) = &self.profile {
                profile.borrow_mut().gpu_us +=
                    cb.gpu_end_time().saturating_sub(cb.gpu_start_time()) / 1000;
            }
        }
        if let Some(time) = wait {
            self.profile.as_ref().unwrap().borrow_mut().wait_us +=
                time.elapsed().as_micros() as u64;
        }
        result
    }

    /// Place every encoder in one recording, preserving its pass actions.
    /// Dropping a failed recording submits no part of it to the queue.
    pub fn record(&self, segments: &[Segment]) -> Result<Recording> {
        self.record_inner(segments, None, &[])
    }

    /// Choose the color image for each pass and overlap one large upload
    /// with recording. The group passed guest wait, residency and alias checks.
    pub(crate) fn record_group(&self, segments: &[Segment], min_pixels: u64) -> Result<Recording> {
        use crate::abi::render::Cmd;
        // Two passes on the same target often use different render areas.
        // Splitting this pair costs CPU for little overlap. The linear
        // experiment can select a different image.
        let color = |s: &Segment| match s.ops.first() {
            Some(Op::Render(Cmd::Color { slot: 0, id, .. })) => Some(*id),
            _ => None,
        };
        if cfg!(pvg_linear)
            || !(2..=GROUP_LIMIT).contains(&segments.len())
            || matches!(segments, [a, b] if color(a) == color(b))
        {
            return self.record(segments);
        }
        // Decide once, including variants that are still compiling. A pass
        // chosen for an early restore must keep using the ordinary image.
        let mut targets = [None; GROUP_LIMIT];
        let mut first = None;
        for (i, segment) in segments.iter().enumerate() {
            targets[i] = self.ordered_target(&segment.ops, true);
            if targets[i].is_some() {
                continue;
            }
            let Some(id) = ordered::preserved_color(&segment.ops) else {
                continue;
            };
            let Some(t) = self.textures.get(&id) else {
                continue;
            };
            if !matches!(t.backing, Backing::Adaptive(_)) {
                continue;
            }
            if first.is_none() && u64::from(t.desc.width) * u64::from(t.desc.height) >= min_pixels {
                first = Some((i, id, &t.image));
            }

            // Two ordinary passes can share their image. A direct write
            // between them would force a store and another full restore.
            // Other targets can be interleaved by WindowServer.
            if i >= 2
                && self.ordered.is_some()
                && let Some(prev) = (0..i)
                    .rev()
                    .find(|&j| targets[j].is_none() && color(&segments[j]) == Some(id))
                && matches!(
                    segments[prev].ops.first(),
                    Some(Op::Render(Cmd::Color { store: true, .. }))
                )
            {
                for j in prev + 1..i {
                    if color(&segments[j]) == Some(id) {
                        targets[j] = None;
                    }
                }
            }
        }
        let restore = first.and_then(|(i, id, image)| {
            // An earlier clear or direct write to this color would
            // immediately invalidate a speculative upload of the old rows.
            (!segments[..i].iter().any(|s| color(s) == Some(id))).then_some(image)
        });
        self.record_inner(segments, restore, &targets[..segments.len()])
    }

    fn record_inner(
        &self,
        segments: &[Segment],
        restore: Option<&rt::Texture>,
        targets: &[Option<&rt::Texture>],
    ) -> Result<Recording> {
        ensure!(!segments.is_empty(), "empty batch");
        let start = self.start_sample();
        let pair = restore
            .map(|image| self.queue.command_buffer_restoring(image))
            .transpose()?
            .flatten();
        let (upload, buffer) = match pair {
            Some((upload, buffer)) => (Some(upload), buffer),
            None => (None, self.queue.command_buffer()?),
        };
        let restore = Restore(upload);
        for (i, segment) in segments.iter().enumerate() {
            let target = targets
                .get(i)
                .copied()
                .unwrap_or_else(|| self.ordered_target(&segment.ops, true));
            self.encode(&buffer, segment, target)
                .with_context(|| format!("encode segment {i}"))?;
        }
        Ok(Recording {
            buffer,
            restore,
            start,
            count: segments.len() as u64,
        })
    }

    pub fn enqueue(
        &self,
        recording: Recording,
        tag: u64,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Completion> {
        let Recording {
            buffer,
            restore,
            start,
            count,
        } = recording;
        buffer.set_tag(tag);
        buffer.add_completed_handler(move |_| wake())?;
        // Reuse the active recording thread when the runtime is idle.
        // A preceding upload can still be submitted in parallel.
        buffer.commit_inline()?;
        if let Some(time) = start {
            let mut p = self.profile.as_ref().unwrap().borrow_mut();
            p.encode_us += time.elapsed().as_micros() as u64;
            p.segments += count;
            p.grouped += count - 1;
        }
        Ok(Completion { buffer, restore })
    }

    pub fn retire(&self, mut job: Completion) -> Result<()> {
        let start = self.start_sample();
        Self::complete(&job.buffer)?;
        let upload = job.restore.0.take();
        if let Some(buffer) = &upload {
            Self::complete(buffer)?;
        }
        if let Some(time) = start {
            let mut p = self.profile.as_ref().unwrap().borrow_mut();
            p.wait_us += time.elapsed().as_micros() as u64;
            for cb in upload.iter().chain([&job.buffer]) {
                p.gpu_us += cb.gpu_end_time().saturating_sub(cb.gpu_start_time()) / 1000;
            }
        }
        Ok(())
    }

    pub fn recent_commands(&self) -> Vec<rt::RecentCommandBuffer> {
        self.device.recent_command_buffers()
    }

    pub fn device_lost(&self) -> bool {
        self.device.loss().is_some()
    }

    pub fn log_device_loss(&self) {
        let Some(loss) = self.device.loss() else {
            return;
        };
        eprintln!("PVG device loss in {}: {:?}", loss.call, loss.result);
        if let Some(timing) = self.device.loss_timing() {
            eprintln!("PVG {timing}");
        }
        let mut recent = Vec::new();
        if let Some(fault) = loss.fault {
            eprintln!(
                "PVG device fault: {} ({} accesses, {} instructions)",
                fault.description,
                fault.accesses.len(),
                fault.instructions.len()
            );
            // Prefer the snapshot from the driver error, before the runtime
            // marks the outstanding submissions as ended due to device loss.
            recent = fault.recent;
        }
        if recent.is_empty() {
            recent = self.recent_commands();
        }
        for command in recent {
            eprintln!("PVG {command}");
        }
    }

    pub fn start_sample(&self) -> Option<std::time::Instant> {
        self.profile.as_ref().map(|_| std::time::Instant::now())
    }
    pub fn record_command(&self, op: u16, time: std::time::Instant) {
        let mut p = self.profile.as_ref().unwrap().borrow_mut();
        let us = time.elapsed().as_micros() as u64;
        if op == 67 {
            p.exec_us += us;
        } else if op == 8 {
            p.scan_us += us;
        }
    }
    pub fn report_profile(&self, sequence: u64) {
        if let Some(p) = &self.profile {
            let p = p.borrow();
            let m = self.device.counters().metrics();
            eprintln!(
                "profile frame={sequence} exec={} encode={} wait={} gpu={} scan={} segments={} submits={} imports={} import_mb={} copies={} over_mb={} linear_mb={} features_mb={} reach_mb={} pitch_mb={} alloc_us={} blocks={} block_mb={} fetch_mb={} grouped={}",
                p.exec_us,
                p.encode_us,
                p.wait_us,
                p.gpu_us,
                p.scan_us,
                p.segments,
                m.submissions,
                p.imports,
                p.import_bytes >> 20,
                m.over_copies,
                m.over_copy_bytes >> 20,
                m.over(rt::OverCause::Linear).bytes >> 20,
                m.over(rt::OverCause::LinearFeatures).bytes >> 20,
                m.over(rt::OverCause::RenderReach).bytes >> 20,
                m.over(rt::OverCause::Pitch).bytes >> 20,
                m.consumer_allocation_nanos / 1000,
                m.blocks_made,
                m.block_bytes_made >> 20,
                m.attachment_read_copy_bytes >> 20,
                p.grouped
            );
        }
    }

    /// Only for offline workloads with no possible CPU access, event or
    /// completion between passes. Keep each encoder and its actions intact.
    pub fn run_batch(&self, segments: &[Segment]) -> Result<()> {
        let cb = self.record(segments)?.buffer;
        cb.commit()?;
        Self::complete(&cb)
    }

    /// A real render pass for the placement check, with no shader or draw.
    pub fn clear(&self, ids: &[u32], rgba: [f64; 4]) -> Result<()> {
        let [red, green, blue, alpha] = rgba;
        let mut pass = rt::RenderPassDescriptor::default();
        ensure!(
            (1..=pass.color_attachments.len()).contains(&ids.len()),
            "invalid attachment count"
        );
        for (target, &id) in pass.color_attachments.iter_mut().zip(ids) {
            target.texture = Some(self.image(id)?.clone());
            target.load_action = rt::LoadAction::Clear;
            target.store_action = rt::StoreAction::Store;
            target.clear_color = rt::ClearColor {
                red,
                green,
                blue,
                alpha,
            };
        }
        let cb = self.queue.command_buffer()?;
        cb.render_command_encoder(&pass)?.end_encoding();
        cb.commit()?;
        Self::complete(&cb)
    }

    // Keep allocation timing in the ordinary progress log so that a
    // driver stall can be diagnosed after the guest recovers. The pool
    // sizes are snapshots, independent of the cumulative copy volume.
    pub(crate) fn report_present(&self, sequence: u64, width: u64, height: u64) {
        let counters = self.device.counters();
        let m = counters.metrics();
        let g = counters.gauges();
        eprintln!(
            "present {sequence} {width}x{height} GPU submissions {} runtime texture copies {} \
             backing_bytes={} fetch_bytes={} private_bytes={} private_idle_bytes={} \
             shared_bytes={} alloc_calls={} alloc_us={} alloc_max_us={} maker_alloc_us={} \
             pool_frees={} submits_during_frees={} submit_us_during_frees={} \
             pipeline_us={} pipeline_max_us={} pipeline_hits={} pipeline_misses={}",
            m.submissions,
            m.over_copies + m.plane_copies_in + m.plane_copies_out,
            m.over_copy_bytes,
            m.attachment_read_copy_bytes,
            g.private_allocation_bytes,
            g.private_idle_bytes,
            g.shared_allocation_bytes,
            m.consumer_allocations,
            m.consumer_allocation_nanos / 1000,
            m.consumer_allocation_max_nanos / 1000,
            m.maker_allocation_nanos / 1000,
            m.allocations_freed,
            m.submissions_during_frees,
            m.submit_call_nanos_during_frees / 1000,
            m.pipeline_creation_nanos / 1000,
            m.pipeline_creation_max_nanos / 1000,
            m.pipeline_cache_hits,
            m.pipeline_cache_misses,
        );
    }

    pub fn texture_copies(&self) -> u64 {
        let m = self.device.counters().metrics();
        m.over_copies + m.plane_copies_in + m.plane_copies_out
    }

    /// Buffer/image transfers and the separate shadow images used for
    /// shader reads of attachments. The latter are outside over_copies.
    pub fn copy_bytes(&self) -> (u64, u64) {
        let m = self.device.counters().metrics();
        (m.over_copy_bytes, m.attachment_read_copy_bytes)
    }

    pub fn submissions(&self) -> u64 {
        self.device.counters().metrics().submissions
    }
}

fn resource_usage(usage: u32) -> Result<rt::ResourceUsage> {
    use rt::ResourceUsage as U;
    Ok(match usage {
        1 => U::READ,
        2 => U::WRITE,
        3 => U::READ | U::WRITE,
        4 => U::SAMPLE,
        5 => U::READ | U::SAMPLE,
        6 => U::WRITE | U::SAMPLE,
        7 => U::READ | U::WRITE | U::SAMPLE,
        _ => bail!("invalid resource usage"),
    })
}

#[cfg(test)]
#[test]
#[ignore = "requires Vulkan"]
fn foreground_and_background_submissions_keep_queue_order() -> Result<()> {
    use std::{sync::mpsc, time::Duration};
    let _lock = TEST_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    let gpu = Gpu::new()?;
    let (scheduled, starts) = mpsc::channel();
    let (completed, ends) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    for round in 0..8 {
        let mut foreground = Vec::new();
        let mut background = Vec::new();
        for n in 0..12 {
            let seq = round * 12 + n;
            let cb = gpu.queue.command_buffer()?;
            let start = scheduled.clone();
            let end = completed.clone();
            cb.add_scheduled_handler(move |_| {
                let _ = start.send(seq);
            })?;
            cb.add_completed_handler(move |_| {
                let _ = end.send(seq);
            })?;
            cb.enqueue()?;
            if n % 2 == 0 {
                foreground.push(cb);
            } else {
                background.push(cb);
            }
        }
        // Alternate which end commits first. An unscheduled queue head
        // must still hold the already committed command buffers behind it.
        if round % 2 == 0 {
            foreground.reverse();
        } else {
            background.reverse();
        }
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(move || -> Result<()> {
                for cb in background {
                    cb.commit()?;
                }
                Ok(())
            });
            for cb in foreground {
                cb.commit_inline()?;
            }
            other.join().unwrap()
        })?;
        for n in 0..12 {
            let seq = round * 12 + n;
            assert_eq!(starts.recv_timeout(timeout)?, seq);
            assert_eq!(ends.recv_timeout(timeout)?, seq);
        }
    }
    assert!(gpu.quiesce(timeout));
    Ok(())
}
