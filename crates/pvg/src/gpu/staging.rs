//! Only images the runtime cannot bind to a guest buffer need explicit
//! paging. A view retains its parent, including its index and validity,
//! even after the guest reuses the parent's object number.
use super::{AttachmentUse, Gpu, ImageLayout, Texture, Texture2D, rt};
use anyhow::{Context, Result, ensure};
use std::{
    cell::{Cell, OnceCell},
    rc::Rc,
};

/// Each PVG plane has its own array of slices, each slice its own mips.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Shape {
    Flat,
    Array(u32),
    Cube(u32),
    Volume(u32),
    DepthStencil,
}
impl Shape {
    pub(crate) fn slices(self) -> u32 {
        match self {
            Self::Array(n) => n,
            Self::Cube(n) => 6 * n,
            _ => 1,
        }
    }
    pub(crate) fn planes(self) -> u32 {
        if self == Self::DepthStencil { 2 } else { 1 }
    }
}

pub(super) enum Backing {
    Direct,
    SampledSurface,
    Heap {
        heap: u32,
        block: rt::BlockId,
        offset: u64,
    },
    DiscardedColor,
    Adaptive(Box<super::direct::Alternate>),
    View(Rc<Texture>),
    Staged(Staged),
}

pub(super) struct Staged {
    source: Source,
    host: Cell<bool>,
    guest: Cell<bool>,
}

struct Subresource {
    buffer: Rc<rt::Buffer>,
    layout: ImageLayout,
    place: rt::TexturePlace,
    option: rt::BlitOption,
}
/// A newly declared private color may start with a full clear. Keep
/// the validated translation with the texture (and any surviving views).
/// Only allocate a Vulkan buffer for an actual exchange with guest RAM.
struct PagedColor {
    pages: crate::memory::Pages,
    size: u64,
    layout: ImageLayout,
    level: OnceCell<Subresource>,
}

impl PagedColor {
    fn resolve(&self, gpu: &Gpu) -> Result<&Subresource> {
        if let Some(level) = self.level.get() {
            return Ok(level);
        }
        let buffer = gpu.staging_buffer(&self.pages, self.size)?;
        Ok(self.level.get_or_init(|| Subresource {
            buffer,
            layout: self.layout,
            place: rt::TexturePlace {
                slice: 0,
                level: 0,
                origin: [0; 3],
            },
            option: rt::BlitOption::None,
        }))
    }
}

enum Source {
    Paged(Box<PagedColor>),
    Levels(Vec<Subresource>),
    Codes(u32),
}

impl Staged {
    fn mark_written(&self) {
        self.host.set(true);
        self.guest.set(false);
    }
    fn new(source: Source) -> Self {
        Self {
            source,
            host: Cell::new(true),
            guest: Cell::new(true),
        }
    }
}

impl Gpu {
    fn staged(&self, id: u32) -> Option<(&Texture, &Staged)> {
        let mut texture = self.textures.get(&id)?;
        loop {
            match &texture.backing {
                Backing::Direct
                | Backing::SampledSurface
                | Backing::Heap { .. }
                | Backing::DiscardedColor
                | Backing::Adaptive(_) => return None,
                Backing::View(parent) => texture = parent,
                Backing::Staged(state) => return Some((texture, state)),
            }
        }
    }

    pub(crate) fn paged_color(
        &mut self,
        id: u32,
        spec: Texture2D,
        pages: crate::memory::Pages,
        size: u64,
        layout: ImageLayout,
    ) -> Result<()> {
        self.texture(id, spec, None, AttachmentUse::General)?;
        let texture = self
            .textures
            .get_mut(&id)
            .and_then(Rc::get_mut)
            .context("missing new private texture")?;
        let source = Source::Paged(Box::new(PagedColor {
            pages,
            size,
            layout,
            level: OnceCell::new(),
        }));
        let staged = Staged::new(source);
        // A rejected submission must not mark an unexecuted clear valid.
        // finish_resource marks it written only after successful submission.
        staged.host.set(false);
        texture.backing = Backing::Staged(staged);
        Ok(())
    }

    fn paged(&self, id: u32) -> Option<&PagedColor> {
        match &self.textures.get(&id)?.backing {
            Backing::Staged(Staged {
                source: Source::Paged(pages),
                ..
            }) => Some(pages),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn waiting_for_backing(&self, id: u32) -> bool {
        self.paged(id)
            .is_some_and(|source| source.level.get().is_none())
    }

    pub(super) fn paged_buffer(&self, id: u32) -> Result<&Rc<rt::Buffer>> {
        let source = self
            .paged(id)
            .with_context(|| format!("missing buffer {id}"))?;
        Ok(&source.resolve(self)?.buffer)
    }

    pub fn rgb_codes(
        &mut self,
        id: u32,
        mut spec: Texture2D,
        mapping: u32,
        pixels: &[u8],
    ) -> Result<()> {
        spec.format = rt::PixelFormat::RGB10A2Unorm as u32;
        spec.storage = 0;
        self.texture(id, spec, None, AttachmentUse::General)?;
        let texture = self
            .textures
            .get_mut(&id)
            .and_then(Rc::get_mut)
            .context("missing new texture")?;
        Self::replace_codes(texture, pixels)?;
        texture.backing = Backing::Staged(Staged::new(Source::Codes(mapping)));
        Ok(())
    }

    fn replace_codes(texture: &Texture, pixels: &[u8]) -> Result<()> {
        let spec = texture.desc;
        let region = rt::Region {
            origin: [0; 3],
            size: [spec.width, spec.height, 1],
        };
        texture.image.replace_region(
            region,
            0,
            0,
            rt::HostBytes::from(pixels),
            u64::from(spec.width) * 4,
            0,
        )?;
        Ok(())
    }

    pub(crate) fn block_size(format: u32) -> Result<Option<[u32; 2]>> {
        let format = rt::PixelFormat::try_from(format)
            .map_err(|_| anyhow::anyhow!("unknown pixel format {format}"))?;
        Ok(metal2vulkan::metal::format::block_extent(format))
    }

    pub fn upload_levels(
        &mut self,
        id: u32,
        spec: Texture2D,
        shape: Shape,
        levels: &[ImageLayout],
    ) -> Result<()> {
        self.upload_batch([(id, spec, shape, levels)])
    }

    /// Each image keeps its own level layouts, buffer ranges and validity.
    /// Publish the images only once the whole upload has completed.
    pub(crate) fn upload_batch<'a>(
        &mut self,
        images: impl IntoIterator<Item = (u32, Texture2D, Shape, &'a [ImageLayout])>,
    ) -> Result<()> {
        let cb = self.queue.command_buffer()?;
        let mut ready = Vec::new();
        for (id, spec, shape, levels) in images {
            let image = self.record_upload(&cb, id, spec, shape, levels)?;
            ready.push((id, Rc::new(image)));
        }
        cb.commit_inline()?;
        Self::complete(&cb)?;
        self.textures.extend(ready);
        Ok(())
    }

    fn record_upload(
        &self,
        cb: &rt::CommandBuffer,
        id: u32,
        spec: Texture2D,
        shape: Shape,
        levels: &[ImageLayout],
    ) -> Result<Texture> {
        let mut desc = Self::descriptor(spec, AttachmentUse::General)?;
        match shape {
            Shape::Flat | Shape::DepthStencil => {}
            Shape::Volume(depth) => {
                ensure!((1..=2048).contains(&depth), "bad depth");
                desc.texture_type = rt::TextureType::Type3D;
                desc.depth = depth;
            }
            Shape::Array(n) => {
                desc.texture_type = rt::TextureType::Type2DArray;
                desc.array_length = n;
            }
            Shape::Cube(n) => {
                desc.texture_type = if n == 1 {
                    rt::TextureType::Cube
                } else {
                    rt::TextureType::CubeArray
                };
                desc.array_length = n;
            }
        }
        let n = shape.slices() * shape.planes();
        ensure!(
            n > 0 && levels.len().is_multiple_of(n as usize),
            "incomplete texture planes"
        );
        let count = levels.len() / n as usize;
        ensure!((1..=15).contains(&count), "bad mip count");
        desc.mipmap_level_count = count as u32;
        let lease = self.register_texture(id, spec, desc.pixel_format)?;
        let image = self
            .device
            .new_texture(&desc, lease.as_ref().map(|l| l.0))?;
        let levels = levels
            .iter()
            .enumerate()
            .map(|(i, &layout)| {
                let slice = (i / count) as u32;
                let place = rt::TexturePlace {
                    slice: slice % shape.slices(),
                    level: (i % count) as u32,
                    origin: [0; 3],
                };
                let option = match shape {
                    Shape::DepthStencil if slice == 0 => rt::BlitOption::DepthFromDepthStencil,
                    Shape::DepthStencil => rt::BlitOption::StencilFromDepthStencil,
                    _ => rt::BlitOption::None,
                };
                Ok(Subresource {
                    buffer: self.shared_buffer(layout.buffer)?.clone(),
                    layout,
                    place,
                    option,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Self::encode_levels(cb, &image, &levels, true)?;
        let staged = Staged::new(Source::Levels(levels));
        Ok(Texture {
            image,
            _index: lease,
            desc: spec,
            rows: None,
            backing: Backing::Staged(staged),
        })
    }

    fn transfer_levels(
        &self,
        image: &rt::Texture,
        levels: &[Subresource],
        upload: bool,
    ) -> Result<()> {
        let cb = self.queue.command_buffer()?;
        Self::encode_levels(&cb, image, levels, upload)?;
        cb.commit()?;
        Self::complete(&cb)
    }

    fn encode_levels(
        cb: &rt::CommandBuffer,
        image: &rt::Texture,
        levels: &[Subresource],
        upload: bool,
    ) -> Result<()> {
        let spec = image.descriptor();
        let mut blit = cb.blit_command_encoder()?;
        for &Subresource {
            ref buffer,
            layout,
            place,
            option,
        } in levels
        {
            let i = place.level;
            let block_height =
                metal2vulkan::metal::format::block_extent(spec.pixel_format).map_or(1, |n| n[1]);
            let size = [spec.width, spec.height, spec.depth].map(|n| (n >> i).max(1));
            let layout = rt::BufferLayout {
                offset: layout.offset,
                bytes_per_row: layout.row_bytes,
                bytes_per_image: layout
                    .row_bytes
                    .checked_mul(size[1].div_ceil(block_height).into())
                    .context("bad mip pitch")?,
            };
            if upload {
                blit.copy_from_buffer_with_options(buffer, layout, size, image, place, option)?;
            } else {
                blit.copy_from_texture_to_buffer_with_options(
                    image, place, size, buffer, layout, option,
                )?;
            }
        }
        blit.end_encoding();
        Ok(())
    }

    /// Record the producer and its shared texture readbacks together. The
    /// caller has checked physical page aliases. Multiple views can still
    /// name the same staging state, so fall back before encoding in that case.
    pub(crate) fn run_with_readbacks(
        &self,
        segment: &crate::abi::Segment,
        tag: u64,
        outputs: &[u32],
    ) -> Result<bool> {
        let mut targets: Vec<(&Texture, &Staged, &[Subresource])> = Vec::new();
        for &id in outputs {
            let Some((texture, state)) = self.staged(id) else {
                return Ok(false);
            };
            let Source::Levels(levels) = &state.source else {
                return Ok(false);
            };
            if texture.desc.storage == 2 || targets.iter().any(|(_, s, _)| std::ptr::eq(*s, state))
            {
                return Ok(false);
            }
            targets.push((texture, state, levels));
        }
        let recording = self.record(std::slice::from_ref(segment))?;
        for (texture, _, levels) in &targets {
            Self::encode_levels(&recording.buffer, &texture.image, levels, false)?;
        }
        self.retire(self.enqueue(recording, tag, || {})?)?;
        // No validity change until all copies have reached guest memory.
        for (_, state, _) in targets {
            state.host.set(true);
            state.guest.set(true);
        }
        Ok(true)
    }

    // The four invalidation fields are bytes, not packed bits. A set
    // wins over a simultaneous clear. Ignore resources never paged in.
    pub fn validity(&self, id: u32, [clear_host, set_host, clear_guest, set_guest]: [u8; 4]) {
        if let Some((_, state)) = self.staged(id) {
            state
                .host
                .set(set_host != 0 || (clear_host == 0 && state.host.get()));
            state
                .guest
                .set(set_guest != 0 || (clear_guest == 0 && state.guest.get()));
        }
    }

    /// A first clear may leave narrow strips on the right and bottom.
    /// Preserve just those bytes without mapping and pinning the whole
    /// allocation. The caller supplies a RAM reader only on an idle queue.
    pub(crate) fn prepare_clear(
        &self,
        id: u32,
        [w, h]: [u32; 2],
        read: Option<impl Fn(u64, &mut [u8]) -> Result<()>>,
    ) -> Result<bool> {
        const CAPACITY: usize = 1 << 20;
        let Some((texture, state)) = self.staged(id) else {
            return Ok(false);
        };
        let Source::Paged(src) = &state.source else {
            return Ok(false);
        };
        let spec = texture.desc;
        let (width, height) = (spec.width, spec.height);
        if (w, h) == (width, height) {
            return Ok(true);
        }
        let Some(read) = read else { return Ok(false) };
        if w == 0
            || h == 0
            || w > width
            || h > height
            || state.host.get()
            || !state.guest.get()
            || src.level.get().is_some()
            || !self.pending.is_empty()
            || src.size < CAPACITY as u64
        {
            return Ok(false);
        }
        // paged_color_layout checked the complete level and row pitch.
        let texel = match spec.format {
            80 => 4,
            115 => 8,
            _ => return Ok(false),
        };
        let cut = (width - w) as usize * texel * h as usize;
        let total = cut + width as usize * texel * (height - h) as usize;
        if total > CAPACITY
            || total as u64 > src.size / 4
            || self.cached_import(src.pages.guest(), src.size)
        {
            return Ok(false);
        }
        if self.clear_upload.get().is_none() {
            let Ok((buffer, _)) = super::scanout::host(&self.device, CAPACITY) else {
                return Ok(false);
            };
            self.clear_upload.set(buffer).ok();
        }
        let buffer = self.clear_upload.get().unwrap();
        let cb = self.queue.command_buffer()?;
        let mut enc = cb.blit_command_encoder()?;
        for (offset, x, y, cols, rows) in [(0, w, 0, width - w, h), (cut, 0, h, width, height - h)]
        {
            if cols == 0 || rows == 0 {
                continue;
            }
            let pitch = cols as usize * texel;
            let len = pitch * rows as usize;
            // SAFETY: a single device thread uses this coherent, private
            // upload buffer. Both disjoint strips fit, and every committed
            // upload completes before another command can reuse it.
            let data = unsafe {
                std::slice::from_raw_parts_mut(
                    buffer.contents().unwrap().as_ptr().cast::<u8>().add(offset),
                    len,
                )
            };
            for (j, row) in data.chunks_exact_mut(pitch).enumerate() {
                let pos = (y as usize + j) * src.layout.row_bytes as usize + x as usize * texel;
                src.pages.read(pos, row, &read)?;
            }
            enc.copy_from_buffer_with_options(
                buffer,
                rt::BufferLayout {
                    offset: offset as u64,
                    bytes_per_row: pitch as u64,
                    bytes_per_image: len as u64,
                },
                [cols, rows, 1],
                &texture.image,
                rt::TexturePlace {
                    slice: 0,
                    level: 0,
                    origin: [x, y, 0],
                },
                rt::BlitOption::None,
            )?;
        }
        enc.end_encoding();
        cb.commit()?;
        Self::complete(&cb)?;
        // Only finish_resource after the real clear may set host valid.
        Ok(true)
    }

    pub fn prepare(
        &self,
        id: u32,
        codes: impl FnOnce(u32, u32, u32) -> Result<Vec<u8>>,
    ) -> Result<()> {
        if let Some((texture, state)) = self.staged(id)
            && !state.host.get()
            && state.guest.get()
        {
            match &state.source {
                Source::Paged(source) => self.transfer_levels(
                    &texture.image,
                    std::slice::from_ref(source.resolve(self)?),
                    true,
                )?,
                Source::Levels(levels) => self.transfer_levels(&texture.image, levels, true)?,
                Source::Codes(mapping) => {
                    let spec = texture.desc;
                    Self::replace_codes(texture, &codes(*mapping, spec.width, spec.height)?)?;
                }
            }
            state.host.set(true);
        }
        Ok(())
    }

    /// A private staged image can stay on the GPU after a write. Shared
    /// staged images require a synchronous copy back before publication.
    pub fn resident(&self, id: u32, flags: u8) -> bool {
        self.contains(id)
            && self.staged(id).is_none_or(|(texture, state)| {
                state.host.get() && (flags & 2 == 0 || texture.desc.storage == 2)
            })
    }

    pub fn needs_writeback(&self, id: u32, flags: u8) -> bool {
        flags & 6 != 0
            && self
                .staged(id)
                .is_some_and(|(t, _)| flags & 4 != 0 || t.desc.storage != 2)
    }

    pub fn mark_written(&self, id: u32) {
        if let Some((_, state)) = self.staged(id) {
            state.mark_written();
        }
    }

    pub fn finish_resource(&self, id: u32, written: bool, sync: bool) -> Result<()> {
        if (written || sync)
            && let Some((texture, state)) = self.staged(id)
        {
            if written {
                state.mark_written();
            }
            if sync || texture.desc.storage != 2 {
                self.synchronize(id)?;
            }
        }
        Ok(())
    }

    pub fn synchronize(&self, id: u32) -> Result<()> {
        if let Some((texture, state)) = self.staged(id)
            && state.host.get()
            && !state.guest.get()
        {
            let levels = match &state.source {
                Source::Paged(source) => std::slice::from_ref(source.resolve(self)?),
                Source::Levels(levels) => &levels[..],
                Source::Codes(_) => return Ok(()),
            };
            self.transfer_levels(&texture.image, levels, false)?;
            state.guest.set(true);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::MAX_SPARE_COLORS;
    use crate::memory::{self, BufferRange, PAGE, View};
    use std::os::unix::fs::FileExt;

    #[test]
    #[ignore = "requires Vulkan and 4K color attachments"]
    fn retired_4k_float_target_can_be_cleared_again() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicU64, Ordering::Relaxed},
        };
        use std::time::{Duration, Instant};

        // Unified-memory devices also charge ordinary private allocations
        // to host_bytes. Only the import callback identifies external backing.
        #[derive(Default)]
        struct Pages(AtomicU64);
        impl rt::TexturePages for Pages {
            fn requested(&self) -> bool {
                true
            }
            fn imported(&self, bytes: u64) {
                self.0.fetch_max(bytes, Relaxed);
            }
        }

        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let pages = Arc::new(Pages::default());
        let mut gpu = Gpu::create(false, || Some(pages.clone()))?;
        let spec = Texture2D {
            samples: 1,
            width: 3840,
            height: 2160,
            format: rt::PixelFormat::RGBA16Float as u32,
            usage: 5,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        };
        let mut pooled = 0;
        let mut retained = None;
        let before = gpu.device.counters().metrics().private_long_reuses;
        for (color, expected) in [
            ([0.5, 0.25, 1.0, 0.0], [0x3800u16, 0x3400, 0x3c00, 0]),
            ([0.0, 1.0, 0.25, 0.5], [0, 0x3c00, 0x3400, 0x3800]),
        ] {
            gpu.texture(42, spec, None, AttachmentUse::General)?;
            pooled = gpu.device.counters().gauges().texture_block_held_bytes;
            if pooled > 16 << 20 {
                let bytes = rt::renderer_bytes::snapshot().unwrap();
                assert!(bytes >= pooled);
                if let Some(previous) = retained {
                    assert_eq!(bytes, previous, "reusing retained backing charged it twice");
                }
            }
            gpu.clear(&[42], color)?;
            for origin in [[0, 0, 0], [spec.width - 1, spec.height - 1, 0]] {
                let region = rt::Region {
                    origin,
                    size: [1, 1, 1],
                };
                let mut pixel = [0; 8];
                gpu.image(42)?.get_bytes(&mut pixel, 8, 8, region, 0, 0)?;
                assert_eq!(pixel, expected.map(u16::to_le_bytes).as_flattened());
            }
            gpu.delete(42);
            // Completion can precede the release of the command's last references.
            let deadline = Instant::now() + Duration::from_secs(2);
            while gpu.device.counters().gauges().texture_block_bytes != 0 {
                ensure!(Instant::now() < deadline, "texture did not retire");
                std::thread::sleep(Duration::from_millis(1));
            }
            retained = rt::renderer_bytes::snapshot();
            assert!(retained.is_some_and(|n| n >= pooled));
        }
        if pooled > 16 << 20 {
            let counters = gpu.device.counters();
            let reuses = counters.metrics().private_long_reuses;
            assert!(reuses > before);
            if pages.0.load(Relaxed) >= pooled {
                // A private texture backed by system pages must not become
                // a heap for images created without the external handle.
                let heap = gpu.device.take_block(rt::MemoryClass::Private, pooled)?;
                assert_eq!(counters.metrics().private_long_reuses, reuses);
                gpu.device.release_block(heap)?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan"]
    fn only_matching_idle_memoryless_colors_can_be_reused() -> Result<()> {
        use AttachmentUse::{DiscardedColor, General};
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let spec = Texture2D {
            samples: 1,
            width: 32,
            height: 32,
            format: 115,
            usage: 5,
            storage: 3,
            swizzle: [2, 3, 4, 5],
        };
        gpu.texture(1, spec, None, DiscardedColor)?;
        let original = Rc::downgrade(&gpu.textures[&1]);
        gpu.texture(2, spec, None, DiscardedColor)?;
        assert!(!Rc::ptr_eq(&gpu.textures[&1], &gpu.textures[&2]));
        // A view can keep the parent alive after deletion of its guest id.
        gpu.texture(7, spec, None, DiscardedColor)?;
        let held = gpu.textures[&7].clone();
        gpu.delete(7);
        assert!(gpu.spare_colors.is_empty());
        drop(held);
        gpu.delete(1);
        gpu.texture(3, spec, None, General)?;
        gpu.texture(4, Texture2D { storage: 2, ..spec }, None, DiscardedColor)?;
        gpu.texture(5, Texture2D { width: 31, ..spec }, None, DiscardedColor)?;
        assert!(gpu.texture(2, spec, None, DiscardedColor).is_err());
        gpu.texture(6, spec, None, DiscardedColor)?;
        assert!(Rc::ptr_eq(&original.upgrade().unwrap(), &gpu.textures[&6]));
        for id in 2..=6 {
            gpu.delete(id);
        }
        assert_eq!(gpu.spare_colors.len(), 3);
        for width in 64..64 + MAX_SPARE_COLORS as u32 {
            gpu.texture(1, Texture2D { width, ..spec }, None, DiscardedColor)?;
            gpu.delete(1);
        }
        assert_eq!(gpu.spare_colors.len(), MAX_SPARE_COLORS);
        assert!(original.upgrade().is_none());
        assert!(gpu.task().spare_colors.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan heap placement and host pointer import"]
    fn retired_placements_follow_the_block_and_observe_aliases() -> Result<()> {
        use crate::abi::{Encoder, Op, Segment, Side};
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let spec = Texture2D {
            samples: 1,
            width: 64,
            height: 64,
            format: 115,
            usage: 7,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        let (bytes, align) = gpu.heap_size(spec, 1)?;
        let stride = bytes.next_multiple_of(align);
        gpu.private_heap(1, 2 * stride)?;
        gpu.heap_texture(2, spec, 1, 1, 0)?;
        gpu.clear(&[2], [1., 0., 0., 1.])?;
        let first = Rc::downgrade(&gpu.textures[&2]);
        gpu.delete(2);
        // Neither a different offset nor different usage can take it.
        gpu.heap_texture(3, spec, 1, 1, stride)?;
        gpu.heap_texture(4, Texture2D { usage: 5, ..spec }, 1, 1, 0)?;
        assert_eq!(gpu.spare_placements.len(), 1);
        assert!(gpu.heap_texture(4, spec, 1, 1, 0).is_err());
        gpu.clear(&[4], [0., 0., 1., 1.])?;
        gpu.heap_texture(5, spec, 1, 1, 0)?;
        assert!(Rc::ptr_eq(&first.upgrade().unwrap(), &gpu.textures[&5]));
        assert!(gpu.spare_placements.is_empty());
        // A write to the other placement required a fresh layout transition.
        gpu.clear(&[5], [0., 1., 0., 1.])?;
        let ram = memory::ram(PAGE)?;
        gpu.import(
            View::map(&ram, &[0])?,
            &[BufferRange {
                id: 6,
                offset: 0,
                size: PAGE as u64,
            }],
        )?;
        gpu.run(&[Segment {
            encoder: Encoder::Blit,
            ops: vec![Op::Transfer {
                from: Side::Texture {
                    id: 5,
                    origin: [63, 63, 0],
                    level: 0,
                    slice: 0,
                },
                to: Side::Buffer {
                    id: 6,
                    offset: 0,
                    row_bytes: 8,
                    image_bytes: 8,
                },
                size: [1, 1, 1],
            }],
        }])?;
        let mut pixel = [0; 8];
        ram.read_exact_at(&mut pixel, 0)?;
        assert_eq!(pixel, [0, 0, 0, 60, 0, 0, 0, 60]);
        // An outstanding view excludes its parent even after ID deletion.
        gpu.texture_view(7, 5, spec.format, 2, (0..1, 0..1), None)?;
        gpu.delete(5);
        assert!(gpu.spare_placements.is_empty());
        assert!(first.upgrade().is_some());
        gpu.delete(7);
        assert!(first.upgrade().is_none());
        gpu.delete(3);
        assert_eq!(gpu.spare_placements.len(), 1);
        assert!(gpu.task().spare_placements.is_empty());
        gpu.delete(1);
        assert!(gpu.spare_placements.is_empty());
        gpu.private_heap(1, 2 * stride)?;
        gpu.delete(4);
        assert!(gpu.spare_placements.is_empty());
        Ok(())
    }

    fn check_guest_linear_alignment(mut gpu: Gpu) -> Result<()> {
        use crate::abi::{Encoder, Op, Segment, Side};
        let ram = memory::ram(2 * PAGE)?;
        for (id, page) in [(1, 0), (2, 1)] {
            gpu.import(
                View::map(&ram, &[page])?,
                &[BufferRange {
                    id,
                    offset: 0,
                    size: PAGE as u64,
                }],
            )?;
        }
        for pitch in [16, 64, 256] {
            let id = 3 + pitch as u32;
            ram.write_all_at(&[0x35; 8], 16)?;
            ram.write_all_at(&[0x72; 8], 16 + pitch)?;
            ram.write_all_at(&[0x5a; 32], PAGE as u64)?;
            gpu.texture(
                id,
                Texture2D {
                    samples: 1,
                    width: 2,
                    height: 2,
                    format: 80,
                    usage: 1,
                    storage: 0,
                    swizzle: [2, 3, 4, 5],
                },
                Some(ImageLayout {
                    buffer: 1,
                    offset: 16,
                    row_bytes: pitch,
                }),
                AttachmentUse::General,
            )?;
            gpu.run(&[Segment {
                encoder: Encoder::Blit,
                ops: vec![Op::Transfer {
                    from: Side::Texture {
                        id,
                        origin: [0; 3],
                        level: 0,
                        slice: 0,
                    },
                    to: Side::Buffer {
                        id: 2,
                        offset: 0,
                        row_bytes: 16,
                        image_bytes: 32,
                    },
                    size: [2, 2, 1],
                }],
            }])?;
            let mut actual = [0; 32];
            ram.read_exact_at(&mut actual, PAGE as u64)?;
            assert_eq!(
                actual.as_slice(),
                [[0x35; 8], [0x5a; 8], [0x72; 8], [0x5a; 8]].concat()
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn row_copies_keep_the_texture_import_after_buffer_id_reuse() -> Result<()> {
        use crate::abi::{Encoder, Op, Segment, Side};
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        check_guest_linear_alignment(gpu.task())?;
        let ram = memory::ram(3 * PAGE)?;
        let size = PAGE as u64;
        ram.write_all_at(&vec![0x11; PAGE], 0)?;
        ram.write_all_at(&vec![0x22; PAGE], size)?;
        let import = |gpu: &mut Gpu, id, page| {
            gpu.import(
                View::map(&ram, &[page])?,
                &[BufferRange {
                    id,
                    offset: 0,
                    size,
                }],
            )
        };
        import(&mut gpu, 1, 0)?;
        import(&mut gpu, 3, 2)?;
        gpu.texture(
            2,
            Texture2D {
                samples: 1,
                width: 64,
                height: 64,
                format: 80,
                usage: 1,
                storage: 0,
                swizzle: [2, 3, 4, 5],
            },
            Some(ImageLayout {
                buffer: 1,
                offset: 0,
                row_bytes: 256,
            }),
            AttachmentUse::General,
        )?;
        let texture = Side::Texture {
            id: 2,
            origin: [0; 3],
            level: 0,
            slice: 0,
        };
        let buffer = |id| Side::Buffer {
            id,
            offset: 0,
            row_bytes: 256,
            image_bytes: size,
        };
        let copy = |gpu: &mut Gpu, from, to| {
            gpu.run(&[Segment {
                encoder: Encoder::Blit,
                ops: vec![Op::Transfer {
                    from,
                    to,
                    size: [64, 64, 1],
                }],
            }])
        };
        let check = |page, byte| -> Result<()> {
            let mut data = vec![0; PAGE];
            ram.read_exact_at(&mut data, page * size)?;
            assert!(
                data.iter().all(|&b| b == byte),
                "page {page} starts with {:#x}",
                data[0]
            );
            Ok(())
        };

        gpu.delete(1);
        copy(&mut gpu, texture, buffer(3))?;
        check(2u64, 0x11)?;
        ram.write_all_at(&vec![0; PAGE], 2 * size)?;
        import(&mut gpu, 1, 1)?;
        copy(&mut gpu, texture, buffer(3))?;
        check(2u64, 0x11)?;
        // Both endpoints name guest buffer 1, now in different allocations.
        copy(&mut gpu, buffer(1), texture)?;
        check(0u64, 0x22)?;
        ram.write_all_at(&vec![0x33; PAGE], 0)?;
        copy(&mut gpu, texture, buffer(1))?;
        check(1u64, 0x33)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn array_faces_and_depth_stencil_planes_round_trip() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        for (id, shape, format) in [
            (1, Shape::Array(6), 80),
            (2, Shape::Cube(1), 80),
            (3, Shape::DepthStencil, 260),
        ] {
            let file = memory::ram(PAGE)?;
            let mut expected = vec![0xa5; PAGE];
            let mut layouts = vec![];
            for i in 0..shape.planes() * shape.slices() {
                let offset = i as usize * 2048;
                layouts.push(ImageLayout {
                    buffer: id,
                    offset: offset as u64,
                    row_bytes: 256,
                });
                for row in 0..4 {
                    let start = offset + 256 * row;
                    let width = if id == 3 && i == 1 { 4 } else { 16 };
                    expected[start..start + width].fill((1 + i + row as u32) as u8);
                }
            }
            file.write_all_at(&expected, 0)?;
            gpu.import(
                View::map(&file, &[0])?,
                &[BufferRange {
                    id,
                    offset: 0,
                    size: PAGE as u64,
                }],
            )?;
            let spec = Texture2D {
                samples: 1,
                width: 4,
                height: 4,
                format,
                usage: if id == 3 { 4 } else { 5 },
                storage: 2,
                swizzle: [2, 3, 4, 5],
            };
            gpu.upload_levels(id, spec, shape, &layouts)?;
            if id == 1 {
                gpu.texture_view(4, 1, 80, 5, (0..1, 0..6), None)?;
            }
            file.write_all_at(&vec![0xa5; PAGE], 0)?;
            gpu.validity(id, [0, 1, 1, 0]);
            gpu.synchronize(id)?;
            let mut actual = vec![0; PAGE];
            file.read_exact_at(&mut actual, 0)?;
            ensure!(actual == expected, "round trip failed for {shape:?}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import and BC compression"]
    fn bc1_copies_block_rows_and_preserves_mip_padding() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE)?;
        let mut expected = vec![0xa5; PAGE];
        // Two block rows at level zero, one block at level one.
        expected[..16].fill(1);
        expected[256..272].fill(2);
        expected[512..520].fill(3);
        file.write_all_at(&expected, 0)?;
        gpu.import(
            View::map(&file, &[0])?,
            &[BufferRange {
                id: 1,
                offset: 0,
                size: PAGE as u64,
            }],
        )?;
        let spec = Texture2D {
            width: 8,
            height: 8,
            samples: 1,
            format: rt::PixelFormat::BC1RGBA as u32,
            usage: 1,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        assert_eq!(Gpu::block_size(spec.format)?, Some([4, 4]));
        let layouts = [0, 512].map(|offset| ImageLayout {
            buffer: 1,
            offset,
            row_bytes: 256,
        });
        gpu.upload_levels(2, spec, Shape::Flat, &layouts)?;
        file.write_all_at(&vec![0xa5; PAGE], 0)?;
        gpu.validity(2, [0, 1, 1, 0]);
        gpu.synchronize(2)?;
        let mut actual = vec![0; PAGE];
        file.read_exact_at(&mut actual, 0)?;
        ensure!(
            actual == expected,
            "BC1 mip changed padding or missed a block"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn volume_blits_preserve_z_offsets_image_stride_and_row_padding() -> Result<()> {
        use crate::abi::{Encoder, Op, Segment, Side};
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE)?;
        let mut expected = vec![0xa5; PAGE];
        for z in 0..2 {
            for y in 0..4 {
                let at = 1536 * z + 256 * y;
                expected[at..at + 16].fill((4 * z + y) as u8);
            }
        }
        file.write_all_at(&expected, 0)?;
        gpu.import(
            View::map(&file, &[0])?,
            &[BufferRange {
                id: 1,
                offset: 0,
                size: PAGE as u64,
            }],
        )?;
        let spec = Texture2D {
            width: 4,
            height: 4,
            samples: 1,
            format: 70,
            usage: 1,
            storage: 2,
            swizzle: [2, 3, 4, 5],
        };
        gpu.upload_levels(
            2,
            spec,
            Shape::Volume(3),
            &[ImageLayout {
                buffer: 1,
                offset: 4096,
                row_bytes: 256,
            }],
        )?;
        let buffer = |offset| Side::Buffer {
            id: 1,
            offset,
            row_bytes: 256,
            image_bytes: 1536,
        };
        let image = Side::Texture {
            id: 2,
            slice: 0,
            level: 0,
            origin: [0, 0, 1],
        };
        let size = [4, 4, 2];
        gpu.run(&[Segment {
            encoder: Encoder::Blit,
            ops: vec![
                Op::Transfer {
                    from: buffer(0),
                    to: image,
                    size,
                },
                Op::Transfer {
                    from: image,
                    to: buffer(8192),
                    size,
                },
            ],
        }])?;
        expected.copy_within(0..3072, 8192);
        let mut actual = vec![0; PAGE];
        file.read_exact_at(&mut actual, 0)?;
        ensure!(
            actual == expected,
            "3D copy changed padding or misaddressed a slice"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn shared_depth_preserves_guest_texels_and_row_padding() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE)?;
        let mut expected = vec![0xa5; PAGE];
        for row in 0..4 {
            for x in 0..8 {
                let at = row * 256 + x * 4;
                expected[at..at + 4].copy_from_slice(&(((row * 8 + x) as f32) / 32.).to_le_bytes());
            }
        }
        file.write_all_at(&expected, 0)?;
        gpu.import(
            View::map(&file, &[0])?,
            &[BufferRange {
                id: 1,
                offset: 0,
                size: PAGE as u64,
            }],
        )?;
        let spec = Texture2D {
            samples: 1,
            width: 8,
            height: 4,
            format: rt::PixelFormat::Depth32Float as u32,
            usage: 4,
            storage: 0,
            swizzle: [2, 3, 4, 5],
        };
        assert!(spec.needs_staging()?);
        gpu.upload_levels(
            1,
            spec,
            Shape::Flat,
            &[ImageLayout {
                buffer: 1,
                offset: 0,
                row_bytes: 256,
            }],
        )?;
        for row in 0..4 {
            file.write_all_at(&[0; 32], row * 256)?;
        }
        gpu.validity(1, [0, 1, 1, 0]);
        gpu.synchronize(1)?;
        let mut actual = vec![0; PAGE];
        file.read_exact_at(&mut actual, 0)?;
        assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn staged_mips_follow_cpu_edits_and_views_without_touching_padding() -> Result<()> {
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        for depth in [None, Some(2)] {
            let file = memory::ram(2 * PAGE)?;
            let mut expected = vec![0xa5; 2 * PAGE];
            file.write_all_at(&expected, 0)?;
            gpu.import(
                View::map(&file, &[1, 0])?,
                &[BufferRange {
                    id: 1,
                    offset: 0,
                    size: (2 * PAGE) as u64,
                }],
            )?;
            let layouts = [0, PAGE as u64].map(|offset| ImageLayout {
                buffer: 1,
                offset,
                row_bytes: 256,
            });
            let spec = Texture2D {
                samples: 1,
                width: 8,
                height: 4,
                format: 80,
                usage: 1,
                storage: 0,
                swizzle: [2, 3, 4, 5],
            };
            gpu.upload_levels(1, spec, depth.map_or(Shape::Flat, Shape::Volume), &layouts)?;
            let [resource, index] = gpu.texture_host_info(1)?;
            assert_ne!(index, 0);
            assert_eq!(resource & u64::from(u32::MAX), index);
            assert_ne!(gpu.buffer_gpu_address(1)?, 0);
            assert!(gpu.texture_host_info(2).is_err());
            assert!(gpu.buffer_gpu_address(2).is_err());
            let id = if depth.is_none() {
                gpu.texture_view(2, 1, 80, 2, (1..2, 0..1), None)?;
                gpu.delete(1);
                2
            } else {
                1
            };
            // Change mip one and the last slice of mip zero after import.
            expected[256..272].fill(0x6b);
            let last = PAGE + (depth.unwrap_or(1) as usize - 1) * 1024 + 768;
            expected[last..last + 32].fill(0x4e);
            file.write_all_at(&expected, 0)?;
            gpu.validity(id, [1, 0, 1, 2]);
            gpu.prepare(id, |_, _, _| unreachable!())?;
            // Destroy the guest pixels, then force a GPU readback through
            // the existing view. Only the active bytes may be overwritten.
            file.write_all_at(&[0; 16], 256)?;
            file.write_all_at(&[0; 32], last as u64)?;
            gpu.validity(id, [1, 2, 1, 0]);
            gpu.synchronize(id)?;
            let mut actual = vec![0; expected.len()];
            file.read_exact_at(&mut actual, 0)?;
            assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
            gpu.delete(id);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn whole_level_blit_writes_both_mips_to_guest_ram() -> Result<()> {
        use crate::abi;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let mut gpu = Gpu::new()?;
        let file = memory::ram(PAGE * 2)?;
        let mut expected = vec![0x5c; PAGE * 2];
        for (base, height, width) in [(0, 8, 64), (4096, 4, 32)] {
            for y in 0..height {
                let start = base + y * 256;
                expected[start..start + width].fill((base / 256 + y) as u8);
            }
        }
        file.write_all_at(&expected, 0)?;
        gpu.import(
            View::map(&file, &[0, 1])?,
            &[1, 2].map(|id| BufferRange {
                id,
                offset: u64::from(id - 1) * PAGE as u64,
                size: PAGE as u64,
            }),
        )?;
        for id in [1, 2] {
            let spec = Texture2D {
                samples: 1,
                width: 16,
                height: 8,
                format: 80,
                usage: 5,
                storage: if id == 2 { 2 } else { 0 },
                swizzle: [2, 3, 4, 5],
            };
            let levels = [0, 4096].map(|offset| ImageLayout {
                buffer: id,
                offset,
                row_bytes: 256,
            });
            gpu.upload_levels(id, spec, Shape::Flat, &levels)?;
        }
        let command = [36u32, 2, 318, 28, 1, 2, 0, 0, 0x20001]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let segment = abi::decode(&command)?;
        let (notify, done) = std::sync::mpsc::channel();
        let mut jobs = Vec::new();
        for i in 0..3 {
            let notify = notify.clone();
            jobs.push(gpu.enqueue(
                gpu.record(std::slice::from_ref(&segment))?,
                0x1000 + i as u64,
                move || notify.send(i).unwrap(),
            )?);
        }
        for (i, job) in jobs.into_iter().enumerate() {
            assert_eq!(done.recv_timeout(std::time::Duration::from_secs(10))?, i);
            assert!(job.ready());
            gpu.retire(job)?;
        }
        let recent = gpu.device.recent_command_buffers();
        let tags: Vec<_> = recent.iter().rev().take(3).map(|cb| cb.tag).collect();
        assert_eq!(tags, [0x1002, 0x1001, 0x1000]);
        assert!(gpu.resident(1, 0));
        assert!(!gpu.resident(1, 2));
        assert!(gpu.resident(2, 2));
        assert!(gpu.needs_writeback(1, 2));
        assert!(!gpu.needs_writeback(2, 2));
        assert!(gpu.needs_writeback(2, 4));
        gpu.finish_resource(2, true, false)?;
        // Private bytes belong to the image until a synchronization.
        let mut check = vec![0; PAGE];
        file.read_exact_at(&mut check, PAGE as u64)?;
        assert!(check.iter().all(|&b| b == 0x5c));
        gpu.finish_resource(2, false, true)?;
        expected.copy_within(0..PAGE, PAGE);
        let mut actual = vec![0; expected.len()];
        file.read_exact_at(&mut actual, 0)?;
        assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        Ok(())
    }
}
