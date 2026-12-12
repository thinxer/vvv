//! Per-context Venus state, resource table, and full `VenusDispatch` wiring.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use venus_backend::{BlobFdType, RetiredFence, VIRGL_RENDERER_FENCE_FLAG_MERGEABLE};

use crate::cs::{CsDecoder, CsEncoder, HandleLookup};
use crate::device;
use crate::device_pool::HostDevicePool;
use crate::generated::passthrough::{self, PassthroughHost};
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::instance::{self, VenusInstance};
use crate::memory::{self, export_device_memory_blob};
use crate::object::{ObjectPayload, ObjectTable};
use crate::physical_device;
use crate::queue::{self, FenceChannel, VenusQueue};
use crate::resources::{
    align_up_u64, clone_fd, create_memfd_sealed, page_size, ContextResource, MappedMemory,
    VIRGL_RENDERER_BLOB_FLAG_USE_MAPPABLE, VIRGL_RENDERER_MAP_CACHE_CACHED,
};
use crate::ring::{seqno_ge, RingMonitor, VenusRing};
use crate::transport;
use crate::vram_budget::VramBudget;
use crate::vulkan::VulkanLibrary;

struct WaitRingState {
    id: u64,
    seqno: u32,
}

pub struct VenusContext {
    pub ctx_id: u32,
    pub name: String,
    pub vulkan: Arc<VulkanLibrary>,
    pub pool: Arc<HostDevicePool>,
    pub fences: Arc<FenceChannel>,
    pub vram_budget: Option<Arc<VramBudget>>,
    pub fatal: Arc<AtomicBool>,
    pub instance: Mutex<Option<Arc<VenusInstance>>>,
    pub objects: ObjectTable,
    pub resources: RwLock<HashMap<u32, Arc<ContextResource>>>,
    pub rings: Mutex<Vec<Arc<VenusRing>>>,
    pub sync_queues: Mutex<[Option<Arc<VenusQueue>>; 64]>,
    wait_ring: (Mutex<WaitRingState>, Condvar),
    pub ring_monitor: Mutex<Option<RingMonitor>>,
    decoder: Mutex<CsDecoder>,
    encoder: CsEncoder,
}

unsafe impl Send for VenusContext {}
unsafe impl Sync for VenusContext {}

impl VenusContext {
    #[cfg(test)]
    pub fn new(
        ctx_id: u32,
        name: &[u8],
        vulkan: Arc<VulkanLibrary>,
        fences: Arc<FenceChannel>,
    ) -> Arc<Self> {
        Self::with_pool(ctx_id, name, vulkan, Arc::new(HostDevicePool::new()), fences)
    }

    #[cfg(test)]
    pub fn with_pool(
        ctx_id: u32,
        name: &[u8],
        vulkan: Arc<VulkanLibrary>,
        pool: Arc<HostDevicePool>,
        fences: Arc<FenceChannel>,
    ) -> Arc<Self> {
        Self::with_pool_and_budget(ctx_id, name, vulkan, pool, fences, None)
    }

    pub fn with_pool_and_budget(
        ctx_id: u32,
        name: &[u8],
        vulkan: Arc<VulkanLibrary>,
        pool: Arc<HostDevicePool>,
        fences: Arc<FenceChannel>,
        vram_budget: Option<Arc<VramBudget>>,
    ) -> Arc<Self> {
        let fatal = Arc::new(AtomicBool::new(false));
        let ctx_name = String::from_utf8_lossy(name).trim_end_matches('\0').to_owned();
        if crate::stall_threshold_ms() > 0 {
            eprintln!(
                "vvv-stall: [{:.3}s] ctx_create ctx={} name={:?}",
                crate::monotonic_secs(),
                ctx_id,
                ctx_name,
            );
        }
        Arc::new(Self {
            ctx_id,
            name: ctx_name,
            vulkan,
            pool,
            fences,
            vram_budget,
            fatal: fatal.clone(),
            instance: Mutex::new(None),
            objects: ObjectTable::new(),
            resources: RwLock::new(HashMap::new()),
            rings: Mutex::new(Vec::new()),
            sync_queues: Mutex::new([const { None }; 64]),
            wait_ring: (
                Mutex::new(WaitRingState { id: 0, seqno: 0 }),
                Condvar::new(),
            ),
            ring_monitor: Mutex::new(None),
            decoder: Mutex::new(CsDecoder::new(fatal.clone())),
            encoder: CsEncoder::new(fatal),
        })
    }

    #[inline]
    pub fn set_fatal(&self) {
        self.fatal.store(true, Ordering::Relaxed);
    }

    #[inline]
    pub fn get_fatal(&self) -> bool {
        self.fatal.load(Ordering::Relaxed)
    }

    pub fn get_resource(&self, res_id: u32) -> Option<Arc<ContextResource>> {
        self.resources.read().unwrap().get(&res_id).cloned()
    }

    #[cfg(test)]
    pub fn attach_mapped_resource(&self, res_id: u32, mem: Arc<MappedMemory>) {
        self.resources
            .write()
            .unwrap()
            .insert(res_id, Arc::new(ContextResource::Mapped { mem }));
    }

    pub fn lookup_ring(&self, ring_id: u64) -> Option<Arc<VenusRing>> {
        self.rings
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.id == ring_id)
            .cloned()
    }

    pub fn remove_ring(&self, ring_id: u64) {
        self.rings.lock().unwrap().retain(|r| r.id != ring_id);
    }

    pub fn mark_monitored_rings_alive(&self) {
        let rings = self.rings.lock().unwrap();
        for r in rings.iter() {
            if r.monitor.load(Ordering::Relaxed) {
                r.set_status_bits(VK_RING_STATUS_ALIVE_BIT_MESA as u32);
            }
        }
    }

    pub fn on_ring_seqno_update(&self, ring_id: u64, ring_seqno: u32) {
        let (mtx, cv) = &self.wait_ring;
        let g = mtx.lock().unwrap();
        if g.id == ring_id && seqno_ge(ring_seqno, g.seqno) {
            cv.notify_all();
        }
    }

    pub fn get_wait_ring_seqno(&self, ring_id: u64) -> Option<u32> {
        let (mtx, _) = &self.wait_ring;
        let g = mtx.lock().unwrap();
        if g.id == ring_id {
            Some(g.seqno)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn set_wait_ring_seqno_for_test(&self, ring_id: u64, seqno: u32) {
        let mut g = self.wait_ring.0.lock().unwrap();
        g.id = ring_id;
        g.seqno = seqno;
    }

    pub fn on_ring_fatal(&self) {
        self.set_fatal();
        let (mtx, cv) = &self.wait_ring;
        let _g = mtx.lock().unwrap();
        cv.notify_all();
    }

    pub fn wait_ring_seqno(&self, ring: &VenusRing, seqno: u32) -> bool {
        let thresh = crate::stall_threshold_ms();
        let trace = (thresh > 0).then(|| {
            (
                std::time::Instant::now(),
                ring.active_cmd.load(Ordering::Relaxed),
            )
        });
        let (mtx, cv) = &self.wait_ring;
        let mut g = mtx.lock().unwrap();
        g.id = ring.id;
        g.seqno = seqno;
        while !self.get_fatal() && !seqno_ge(ring.load_head(), seqno) {
            g = cv.wait(g).unwrap();
        }
        g.id = 0;
        if let Some((t0, start_cmd)) = trace {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                let end_cmd = ring.active_cmd.load(Ordering::Relaxed);
                let cmd_name = |c: i32| {
                    if c < 0 {
                        "idle"
                    } else {
                        vn_dispatch_command_name(c)
                    }
                };
                eprintln!(
                    "vvv-stall: [{:.3}s] wait_ring_seqno ctx={}({}) ring={} seqno={} active_cmd={}->{} elapsed={:.1}ms",
                    crate::monotonic_secs(),
                    self.ctx_id,
                    self.name,
                    ring.id,
                    seqno,
                    cmd_name(start_cmd),
                    cmd_name(end_cmd),
                    elapsed_ms,
                );
            }
        }
        !self.get_fatal()
    }

    pub fn submit_cmd(self: &Arc<Self>, cmd_words: &[u32]) -> Result<(), i32> {
        let thresh = crate::stall_threshold_ms();
        let t0 = (thresh > 0).then(std::time::Instant::now);
        let res = self.submit_cmd_inner(cmd_words);
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                let first_cmd = cmd_words
                    .first()
                    .map(|&w| vn_dispatch_command_name(w as i32))
                    .unwrap_or("empty");
                eprintln!(
                    "vvv-stall: [{:.3}s] submit_cmd ctx={}({}) first={} ndw={} elapsed={:.1}ms",
                    crate::monotonic_secs(),
                    self.ctx_id,
                    self.name,
                    first_cmd,
                    cmd_words.len(),
                    elapsed_ms,
                );
            }
        }
        res
    }

    fn submit_cmd_inner(self: &Arc<Self>, cmd_words: &[u32]) -> Result<(), i32> {
        if self.get_fatal() {
            return Err(-libc::EINVAL);
        }
        let mut dec = self.decoder.lock().unwrap();
        if dec.get_fatal() {
            return Err(-libc::EINVAL);
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(cmd_words.as_ptr().cast::<u8>(), cmd_words.len() * 4)
        };
        unsafe { dec.set_stream(bytes.as_ptr(), bytes.len()) };

        let mut disp = ContextDispatcher {
            ctx: self.clone(),
            ring: None,
        };
        while dec.has_command() {
            unsafe { vn_dispatch_command(&mut disp, &mut dec, &self.encoder) };
            if self.get_fatal() {
                dec.reset();
                return Err(-libc::EINVAL);
            }
        }
        dec.reset();
        Ok(())
    }

    pub fn submit_fence(&self, flags: u32, ring_idx: u32, fence_id: u64) -> Result<(), i32> {
        if ring_idx == 0 {
            self.fences.push(RetiredFence {
                ctx_id: self.ctx_id,
                ring_idx,
                fence_id,
            });
            return Ok(());
        }
        if (ring_idx as usize) >= 64 {
            return Err(-libc::EINVAL);
        }
        let _ = flags & VIRGL_RENDERER_FENCE_FLAG_MERGEABLE;
        let q = self.sync_queues.lock().unwrap()[ring_idx as usize].clone();
        let Some(queue) = q else {
            return Err(-libc::EINVAL);
        };
        if queue.submit_sync(ring_idx, fence_id) {
            Ok(())
        } else {
            Err(-libc::EINVAL)
        }
    }

    pub fn create_resource(
        &self,
        res_id: u32,
        blob_id: u64,
        blob_size: u64,
        blob_flags: u32,
    ) -> Result<
        (
            BlobFdType,
            std::os::fd::OwnedFd,
            u32,
            Option<u64>,
            Option<std::sync::Weak<device::VenusDevice>>,
        ),
        i32,
    > {
        let thresh = crate::stall_threshold_ms();
        let t0 = (thresh > 0).then(std::time::Instant::now);
        let res = self.create_resource_inner(res_id, blob_id, blob_size, blob_flags);
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] create_resource ctx={}({}) res={} blob_id={} size={} elapsed={:.1}ms",
                    crate::monotonic_secs(),
                    self.ctx_id,
                    self.name,
                    res_id,
                    blob_id,
                    blob_size,
                    elapsed_ms,
                );
            }
        }
        res
    }

    fn create_resource_inner(
        &self,
        res_id: u32,
        blob_id: u64,
        blob_size: u64,
        blob_flags: u32,
    ) -> Result<
        (
            BlobFdType,
            std::os::fd::OwnedFd,
            u32,
            Option<u64>,
            Option<std::sync::Weak<device::VenusDevice>>,
        ),
        i32,
    > {
        if blob_id == 0 && blob_flags == VIRGL_RENDERER_BLOB_FLAG_USE_MAPPABLE {
            let ps = page_size() as u64;
            let alloc_size = align_up_u64(blob_size, ps) as usize;
            let fd = create_memfd_sealed(c"vkr-shmem", alloc_size)?;
            let mem = Arc::new(MappedMemory::map_fd(fd.as_raw_fd(), alloc_size)?);
            let prev = self
                .resources
                .write()
                .unwrap()
                .insert(res_id, Arc::new(ContextResource::Mapped { mem }));
            if prev.is_some() {
                return Err(-libc::EINVAL);
            }
            return Ok((
                BlobFdType::Shm,
                fd,
                VIRGL_RENDERER_MAP_CACHE_CACHED,
                None,
                None,
            ));
        }

        let Some(mem) = self.objects.get_device_memory(blob_id) else {
            return Err(-libc::EINVAL);
        };
        let (fd_type, blob_fd, map_info) = export_device_memory_blob(&mem, blob_size, blob_flags)?;
        let ctx_res = if mem.might_export_to_share {
            let dup = clone_fd(&blob_fd)?;
            Arc::new(ContextResource::Fd {
                fd: dup,
                fd_type,
                size: mem.alloc_size.max(blob_size),
            })
        } else {
            Arc::new(ContextResource::Empty { size: blob_size })
        };
        self.resources.write().unwrap().insert(res_id, ctx_res);
        let sync_dev = (fd_type == BlobFdType::Opaque).then(|| Arc::downgrade(&mem.dev));
        Ok((fd_type, blob_fd, map_info, Some(mem.alloc_size), sync_dev))
    }

    pub fn import_resource_if_absent(
        &self,
        res_id: u32,
        fd_type: BlobFdType,
        fd: std::os::fd::OwnedFd,
        size: u64,
    ) -> Result<(), i32> {
        if self.resources.read().unwrap().contains_key(&res_id) {
            return Ok(());
        }
        let ctx_res = if fd_type == BlobFdType::Shm {
            let mem = Arc::new(MappedMemory::map_fd(fd.as_raw_fd(), size as usize)?);
            Arc::new(ContextResource::Mapped { mem })
        } else {
            Arc::new(ContextResource::Fd { fd, fd_type, size })
        };
        self.resources.write().unwrap().insert(res_id, ctx_res);
        Ok(())
    }

    pub fn destroy_resource(&self, res_id: u32) {
        if !self.resources.read().unwrap().contains_key(&res_id) {
            return;
        }
        if !self.encoder.check_stream(res_id) {
            self.set_fatal();
        }
        loop {
            let victim = {
                let rings = self.rings.lock().unwrap();
                rings
                    .iter()
                    .find(|r| {
                        r.resource_id == res_id
                            || r.decoder_res_id.load(Ordering::Acquire) == res_id
                            || !r.encoder.check_stream(res_id)
                    })
                    .cloned()
            };
            let Some(ring) = victim else {
                break;
            };
            self.set_fatal();
            ring.stop();
            self.remove_ring(ring.id);
        }
        self.resources.write().unwrap().remove(&res_id);
    }

    pub fn destroy(&self) {
        let thresh = crate::stall_threshold_ms();
        let t_total = (thresh > 0).then(std::time::Instant::now);

        let t_rings = (thresh > 0).then(std::time::Instant::now);
        let rings: Vec<Arc<VenusRing>> = self.rings.lock().unwrap().drain(..).collect();
        let ring_count = rings.len();
        for ring in rings {
            ring.stop();
        }
        let rings_ms = t_rings.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        let t_mon = (thresh > 0).then(std::time::Instant::now);
        if let Some(rm) = self.ring_monitor.lock().unwrap().take() {
            rm.stop();
        }
        let mon_ms = t_mon.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        let t_inst = (thresh > 0).then(std::time::Instant::now);
        let inst = self.instance.lock().unwrap().take();
        if let Some(inst) = inst {
            inst.destroy(&self.objects, &self.sync_queues);
        }
        let inst_ms = t_inst.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        for slot in self.sync_queues.lock().unwrap().iter_mut() {
            *slot = None;
        }
        let _ = self.encoder.check_stream(0);
        self.resources.write().unwrap().clear();
        self.objects.clear();

        if let Some(t_total) = t_total {
            let total_ms = t_total.elapsed().as_secs_f64() * 1e3;
            eprintln!(
                "vvv-stall: [{:.3}s] ctx_destroy ctx={}({}) rings={} total={:.1}ms (rings={:.1}ms mon={:.1}ms inst={:.1}ms)",
                crate::monotonic_secs(),
                self.ctx_id,
                self.name,
                ring_count,
                total_ms,
                rings_ms,
                mon_ms,
                inst_ms,
            );
        }
    }
}

pub struct ContextDispatcher {
    pub ctx: Arc<VenusContext>,
    pub ring: Option<Arc<VenusRing>>,
}

impl PassthroughHost for ContextDispatcher {
    fn object_table(&self) -> &ObjectTable {
        &self.ctx.objects
    }

    fn phys_procs_for_id(&self, phys_id: u64) -> Option<PhysicalDeviceProcTable> {
        self.ctx
            .objects
            .get_physical_device(phys_id)
            .map(|pd| pd.proc_table)
    }

    fn dev_procs_for_device_id(&self, dev_id: u64) -> Option<(u64, DeviceProcTable)> {
        self.ctx
            .objects
            .get_device(dev_id)
            .map(|d| (d.physical_device.api_version as u64, d.proc_table))
    }

    fn dev_procs_for_queue_id(&self, queue_id: u64) -> Option<DeviceProcTable> {
        self.ctx
            .objects
            .get_queue(queue_id)
            .map(|q| q.dev.proc_table)
    }

    fn dev_procs_for_cmdbuf_id(&self, cb_id: u64) -> Option<DeviceProcTable> {
        let (dev_id, _) = self.ctx.objects.get_command_buffer_info(cb_id)?;
        self.ctx.objects.get_device(dev_id).map(|d| d.proc_table)
    }

    fn alloc_simple_object(&self, obj_type: VkObjectType, id: u64, handle: u64, dev_id: u64) -> bool {
        let Some(dev) = self.ctx.objects.get_device(dev_id) else {
            return false;
        };
        if !self
            .ctx
            .objects
            .insert(id, obj_type, handle, ObjectPayload::Simple { dev_id })
        {
            return false;
        }
        dev.track_object(id);
        true
    }

    fn destroy_simple_object(&self, obj_type: VkObjectType, id: u64) -> Option<(u64, u64)> {
        let entry = self.ctx.objects.remove_typed(obj_type, id)?;
        let dev_id = match entry.payload {
            ObjectPayload::Simple { dev_id } => {
                if let Some(dev) = self.ctx.objects.get_device(dev_id) {
                    dev.untrack_object(id);
                }
                dev_id
            }
            _ => 0,
        };
        Some((entry.handle, dev_id))
    }

    fn set_fatal(&self) {
        self.ctx.set_fatal();
    }
}

macro_rules! wire_passthrough {
    ($( $disp:ident => $pass:ident ( $cmd:ident ); )*) => {
        $(
            fn $disp(&mut self, args: &mut $cmd) {
                passthrough::$pass(self, &self.ctx.objects, args);
            }
        )*
    };
}

macro_rules! fatal_dispatch {
    ($($method:ident($args:ty);)*) => {
        $(
            fn $method(&mut self, _args: &mut $args) {
                self.ctx.set_fatal();
            }
        )*
    };
}

impl VenusDispatch for ContextDispatcher {
    fn handle_lookup(&self) -> &dyn HandleLookup {
        &self.ctx.objects
    }

    fn set_fatal(&self) {
        self.ctx.set_fatal();
    }

    // Instance
    fn dispatch_vkEnumerateInstanceVersion(&mut self, args: &mut Cmd_vkEnumerateInstanceVersion) {
        instance::dispatch_enumerate_instance_version(&self.ctx.vulkan, args);
    }
    fn dispatch_vkEnumerateInstanceExtensionProperties(
        &mut self,
        args: &mut Cmd_vkEnumerateInstanceExtensionProperties,
    ) {
        instance::dispatch_enumerate_instance_extension_properties(args);
    }
    fn dispatch_vkCreateInstance(&mut self, args: &mut Cmd_vkCreateInstance) {
        if instance::dispatch_create_instance(
            &self.ctx.vulkan,
            &self.ctx.pool,
            &self.ctx.objects,
            &self.ctx.sync_queues,
            &self.ctx.instance,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyInstance(&mut self, args: &mut Cmd_vkDestroyInstance) {
        instance::dispatch_destroy_instance(
            &self.ctx.objects,
            &self.ctx.sync_queues,
            &self.ctx.instance,
            args,
        );
    }

    // PhysicalDevice
    fn dispatch_vkEnumeratePhysicalDevices(&mut self, args: &mut Cmd_vkEnumeratePhysicalDevices) {
        if physical_device::dispatch_enumerate_physical_devices(
            &self.ctx.objects,
            &self.ctx.instance,
            &self.ctx.vram_budget,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkEnumeratePhysicalDeviceGroups(
        &mut self,
        args: &mut Cmd_vkEnumeratePhysicalDeviceGroups,
    ) {
        if physical_device::dispatch_enumerate_physical_device_groups(
            &self.ctx.objects,
            &self.ctx.instance,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkEnumerateDeviceExtensionProperties(
        &mut self,
        args: &mut Cmd_vkEnumerateDeviceExtensionProperties,
    ) {
        if physical_device::dispatch_enumerate_device_extension_properties(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceProperties(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceProperties,
    ) {
        if physical_device::dispatch_get_physical_device_properties(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceProperties2(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceProperties2,
    ) {
        if physical_device::dispatch_get_physical_device_properties2(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceMemoryProperties(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceMemoryProperties,
    ) {
        if physical_device::dispatch_get_physical_device_memory_properties(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceMemoryProperties2(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceMemoryProperties2,
    ) {
        if physical_device::dispatch_get_physical_device_memory_properties2(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceFormatProperties(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceFormatProperties,
    ) {
        if physical_device::dispatch_get_physical_device_format_properties(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceFormatProperties2(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceFormatProperties2,
    ) {
        if physical_device::dispatch_get_physical_device_format_properties2(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceImageFormatProperties(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceImageFormatProperties,
    ) {
        if physical_device::dispatch_get_physical_device_image_format_properties(
            &self.ctx.objects,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetPhysicalDeviceImageFormatProperties2(
        &mut self,
        args: &mut Cmd_vkGetPhysicalDeviceImageFormatProperties2,
    ) {
        if physical_device::dispatch_get_physical_device_image_format_properties2(
            &self.ctx.objects,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }

    // Device & Queue
    fn dispatch_vkCreateDevice(&mut self, args: &mut Cmd_vkCreateDevice) {
        if device::dispatch_create_device(
            self.ctx.ctx_id,
            &self.ctx.pool,
            &self.ctx.objects,
            &self.ctx.sync_queues,
            &self.ctx.fences,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyDevice(&mut self, args: &mut Cmd_vkDestroyDevice) {
        device::dispatch_destroy_device(&self.ctx.objects, &self.ctx.sync_queues, args);
    }
    fn dispatch_vkCreateGraphicsPipelines(&mut self, args: &mut Cmd_vkCreateGraphicsPipelines) {
        if device::dispatch_create_graphics_pipelines(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCreateComputePipelines(&mut self, args: &mut Cmd_vkCreateComputePipelines) {
        if device::dispatch_create_compute_pipelines(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyPipeline(&mut self, args: &mut Cmd_vkDestroyPipeline) {
        if device::dispatch_destroy_pipeline(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCmdBindPipeline(&mut self, args: &mut Cmd_vkCmdBindPipeline) {
        if device::dispatch_cmd_bind_pipeline(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetDeviceQueue2(&mut self, args: &mut Cmd_vkGetDeviceQueue2) {
        if queue::dispatch_get_device_queue2(&self.ctx.objects, &self.ctx.sync_queues, args).is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkQueueSubmit(&mut self, args: &mut Cmd_vkQueueSubmit) {
        if queue::dispatch_queue_submit(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkQueueSubmit2(&mut self, args: &mut Cmd_vkQueueSubmit2) {
        if queue::dispatch_queue_submit2(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkQueueBindSparse(&mut self, args: &mut Cmd_vkQueueBindSparse) {
        if queue::dispatch_queue_bind_sparse(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkResetFenceResourceMESA(&mut self, args: &mut Cmd_vkResetFenceResourceMESA) {
        if queue::dispatch_reset_fence_resource_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkWaitSemaphoreResourceMESA(
        &mut self,
        args: &mut Cmd_vkWaitSemaphoreResourceMESA,
    ) {
        if queue::dispatch_wait_semaphore_resource_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkImportSemaphoreResourceMESA(
        &mut self,
        args: &mut Cmd_vkImportSemaphoreResourceMESA,
    ) {
        if queue::dispatch_import_semaphore_resource_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }

    // Memory
    fn dispatch_vkAllocateMemory(&mut self, args: &mut Cmd_vkAllocateMemory) {
        if memory::dispatch_allocate_memory(&self.ctx.objects, &self.ctx.resources, args).is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkFreeMemory(&mut self, args: &mut Cmd_vkFreeMemory) {
        if memory::dispatch_free_memory(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetMemoryResourcePropertiesMESA(
        &mut self,
        args: &mut Cmd_vkGetMemoryResourcePropertiesMESA,
    ) {
        if memory::dispatch_get_memory_resource_properties_mesa(
            &self.ctx.objects,
            &self.ctx.resources,
            args,
        )
        .is_err()
        {
            self.ctx.set_fatal();
        }
    }

    // Buffer/Image memory requirements, Image, ImageView, ShaderModule
    fn dispatch_vkGetBufferMemoryRequirements(
        &mut self,
        args: &mut Cmd_vkGetBufferMemoryRequirements,
    ) {
        if device::dispatch_get_buffer_memory_requirements(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetBufferMemoryRequirements2(
        &mut self,
        args: &mut Cmd_vkGetBufferMemoryRequirements2,
    ) {
        if device::dispatch_get_buffer_memory_requirements2(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetDeviceBufferMemoryRequirements(
        &mut self,
        args: &mut Cmd_vkGetDeviceBufferMemoryRequirements,
    ) {
        if device::dispatch_get_device_buffer_memory_requirements(&self.ctx.objects, args).is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkBindImageMemory(&mut self, args: &mut Cmd_vkBindImageMemory) {
        if device::dispatch_bind_image_memory(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkBindImageMemory2(&mut self, args: &mut Cmd_vkBindImageMemory2) {
        if device::dispatch_bind_image_memory2(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetImageMemoryRequirements(
        &mut self,
        args: &mut Cmd_vkGetImageMemoryRequirements,
    ) {
        if device::dispatch_get_image_memory_requirements(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetImageMemoryRequirements2(
        &mut self,
        args: &mut Cmd_vkGetImageMemoryRequirements2,
    ) {
        if device::dispatch_get_image_memory_requirements2(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetDeviceImageMemoryRequirements(
        &mut self,
        args: &mut Cmd_vkGetDeviceImageMemoryRequirements,
    ) {
        if device::dispatch_get_device_image_memory_requirements(&self.ctx.objects, args).is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetVideoSessionMemoryRequirementsKHR(
        &mut self,
        args: &mut Cmd_vkGetVideoSessionMemoryRequirementsKHR,
    ) {
        if device::dispatch_get_video_session_memory_requirements_khr(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCreateImage(&mut self, args: &mut Cmd_vkCreateImage) {
        if device::dispatch_create_image(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyImage(&mut self, args: &mut Cmd_vkDestroyImage) {
        if device::dispatch_destroy_image(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCreateImageView(&mut self, args: &mut Cmd_vkCreateImageView) {
        if device::dispatch_create_image_view(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyImageView(&mut self, args: &mut Cmd_vkDestroyImageView) {
        if device::dispatch_destroy_image_view(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCreateShaderModule(&mut self, args: &mut Cmd_vkCreateShaderModule) {
        if device::dispatch_create_shader_module(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyShaderModule(&mut self, args: &mut Cmd_vkDestroyShaderModule) {
        if device::dispatch_destroy_shader_module(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }

    // Pools & children
    fn dispatch_vkCreateDescriptorPool(&mut self, args: &mut Cmd_vkCreateDescriptorPool) {
        if device::dispatch_create_descriptor_pool(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyDescriptorPool(&mut self, args: &mut Cmd_vkDestroyDescriptorPool) {
        if device::dispatch_destroy_descriptor_pool(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkResetDescriptorPool(&mut self, args: &mut Cmd_vkResetDescriptorPool) {
        if device::dispatch_reset_descriptor_pool(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkAllocateDescriptorSets(&mut self, args: &mut Cmd_vkAllocateDescriptorSets) {
        if device::dispatch_allocate_descriptor_sets(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkFreeDescriptorSets(&mut self, args: &mut Cmd_vkFreeDescriptorSets) {
        if device::dispatch_free_descriptor_sets(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCreateCommandPool(&mut self, args: &mut Cmd_vkCreateCommandPool) {
        if device::dispatch_create_command_pool(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkDestroyCommandPool(&mut self, args: &mut Cmd_vkDestroyCommandPool) {
        if device::dispatch_destroy_command_pool(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkAllocateCommandBuffers(&mut self, args: &mut Cmd_vkAllocateCommandBuffers) {
        if device::dispatch_allocate_command_buffers(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkFreeCommandBuffers(&mut self, args: &mut Cmd_vkFreeCommandBuffers) {
        if device::dispatch_free_command_buffers(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }

    // Remaining non-generated passthrough & MESA host copy / descriptor heap helpers
    fn dispatch_vkGetDescriptorSetLayoutSupport(
        &mut self,
        args: &mut Cmd_vkGetDescriptorSetLayoutSupport,
    ) {
        if device::dispatch_get_descriptor_set_layout_support(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCopyImageToImage(&mut self, args: &mut Cmd_vkCopyImageToImage) {
        if device::dispatch_copy_image_to_image(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkTransitionImageLayout(&mut self, args: &mut Cmd_vkTransitionImageLayout) {
        if device::dispatch_transition_image_layout(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCopyImageToMemoryMESA(&mut self, args: &mut Cmd_vkCopyImageToMemoryMESA) {
        if device::dispatch_copy_image_to_memory_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkCopyMemoryToImageMESA(&mut self, args: &mut Cmd_vkCopyMemoryToImageMESA) {
        if device::dispatch_copy_memory_to_image_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkWriteSamplerDescriptorMESA(
        &mut self,
        args: &mut Cmd_vkWriteSamplerDescriptorMESA,
    ) {
        if device::dispatch_write_sampler_descriptor_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkWriteResourceDescriptorMESA(
        &mut self,
        args: &mut Cmd_vkWriteResourceDescriptorMESA,
    ) {
        if device::dispatch_write_resource_descriptor_mesa(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }

    // MESA transport
    fn dispatch_vkSetReplyCommandStreamMESA(
        &mut self,
        _dec: &mut CsDecoder,
        enc: &CsEncoder,
        args: &mut Cmd_vkSetReplyCommandStreamMESA,
    ) {
        transport::dispatch_set_reply_command_stream_mesa(&self.ctx, enc, args);
    }
    fn dispatch_vkSeekReplyCommandStreamMESA(
        &mut self,
        _dec: &mut CsDecoder,
        enc: &CsEncoder,
        args: &mut Cmd_vkSeekReplyCommandStreamMESA,
    ) {
        transport::dispatch_seek_reply_command_stream_mesa(enc, args);
    }
    fn dispatch_vkExecuteCommandStreamsMESA(
        &mut self,
        dec: &mut CsDecoder,
        enc: &CsEncoder,
        args: &mut Cmd_vkExecuteCommandStreamsMESA,
    ) {
        transport::dispatch_execute_command_streams_mesa(self, dec, enc, args);
    }
    fn dispatch_vkCreateRingMESA(&mut self, args: &mut Cmd_vkCreateRingMESA) {
        transport::dispatch_create_ring_mesa(self, args);
    }
    fn dispatch_vkDestroyRingMESA(&mut self, args: &mut Cmd_vkDestroyRingMESA) {
        transport::dispatch_destroy_ring_mesa(self, args);
    }
    fn dispatch_vkNotifyRingMESA(&mut self, args: &mut Cmd_vkNotifyRingMESA) {
        transport::dispatch_notify_ring_mesa(self, args);
    }
    fn dispatch_vkWriteRingExtraMESA(&mut self, args: &mut Cmd_vkWriteRingExtraMESA) {
        transport::dispatch_write_ring_extra_mesa(self, args);
    }
    fn dispatch_vkSubmitVirtqueueSeqnoMESA(
        &mut self,
        args: &mut Cmd_vkSubmitVirtqueueSeqnoMESA,
    ) {
        transport::dispatch_submit_virtqueue_seqno_mesa(self, args);
    }
    fn dispatch_vkWaitVirtqueueSeqnoMESA(
        &mut self,
        args: &mut Cmd_vkWaitVirtqueueSeqnoMESA,
    ) {
        transport::dispatch_wait_virtqueue_seqno_mesa(self, args);
    }
    fn dispatch_vkWaitRingSeqnoMESA(&mut self, args: &mut Cmd_vkWaitRingSeqnoMESA) {
        transport::dispatch_wait_ring_seqno_mesa(self, args);
    }

    wire_passthrough!(
        dispatch_vkBindBufferMemory => pass_vkBindBufferMemory(Cmd_vkBindBufferMemory);
        dispatch_vkBindBufferMemory2 => pass_vkBindBufferMemory2(Cmd_vkBindBufferMemory2);
        dispatch_vkCmdBeginConditionalRenderingEXT => pass_vkCmdBeginConditionalRenderingEXT(Cmd_vkCmdBeginConditionalRenderingEXT);
        dispatch_vkCmdBeginQuery => pass_vkCmdBeginQuery(Cmd_vkCmdBeginQuery);
        dispatch_vkCmdBeginQueryIndexedEXT => pass_vkCmdBeginQueryIndexedEXT(Cmd_vkCmdBeginQueryIndexedEXT);
        dispatch_vkCmdBeginRenderPass => pass_vkCmdBeginRenderPass(Cmd_vkCmdBeginRenderPass);
        dispatch_vkCmdBeginRenderPass2 => pass_vkCmdBeginRenderPass2(Cmd_vkCmdBeginRenderPass2);
        dispatch_vkCmdBeginTransformFeedbackEXT => pass_vkCmdBeginTransformFeedbackEXT(Cmd_vkCmdBeginTransformFeedbackEXT);
        dispatch_vkCmdBindDescriptorSets => pass_vkCmdBindDescriptorSets(Cmd_vkCmdBindDescriptorSets);
        dispatch_vkCmdBindDescriptorSets2 => pass_vkCmdBindDescriptorSets2(Cmd_vkCmdBindDescriptorSets2);
        dispatch_vkCmdBindIndexBuffer => pass_vkCmdBindIndexBuffer(Cmd_vkCmdBindIndexBuffer);
        dispatch_vkCmdBindIndexBuffer2 => pass_vkCmdBindIndexBuffer2(Cmd_vkCmdBindIndexBuffer2);
        dispatch_vkCmdBindResourceHeapEXT => pass_vkCmdBindResourceHeapEXT(Cmd_vkCmdBindResourceHeapEXT);
        dispatch_vkCmdBindSamplerHeapEXT => pass_vkCmdBindSamplerHeapEXT(Cmd_vkCmdBindSamplerHeapEXT);
        dispatch_vkCmdBindTransformFeedbackBuffersEXT => pass_vkCmdBindTransformFeedbackBuffersEXT(Cmd_vkCmdBindTransformFeedbackBuffersEXT);
        dispatch_vkCmdBindVertexBuffers => pass_vkCmdBindVertexBuffers(Cmd_vkCmdBindVertexBuffers);
        dispatch_vkCmdBindVertexBuffers2 => pass_vkCmdBindVertexBuffers2(Cmd_vkCmdBindVertexBuffers2);
        dispatch_vkCmdBlitImage => pass_vkCmdBlitImage(Cmd_vkCmdBlitImage);
        dispatch_vkCmdBlitImage2 => pass_vkCmdBlitImage2(Cmd_vkCmdBlitImage2);
        dispatch_vkCmdBuildAccelerationStructuresIndirectKHR => pass_vkCmdBuildAccelerationStructuresIndirectKHR(Cmd_vkCmdBuildAccelerationStructuresIndirectKHR);
        dispatch_vkCmdBuildAccelerationStructuresKHR => pass_vkCmdBuildAccelerationStructuresKHR(Cmd_vkCmdBuildAccelerationStructuresKHR);
        dispatch_vkCmdClearAttachments => pass_vkCmdClearAttachments(Cmd_vkCmdClearAttachments);
        dispatch_vkCmdClearColorImage => pass_vkCmdClearColorImage(Cmd_vkCmdClearColorImage);
        dispatch_vkCmdClearDepthStencilImage => pass_vkCmdClearDepthStencilImage(Cmd_vkCmdClearDepthStencilImage);
        dispatch_vkCmdCopyAccelerationStructureKHR => pass_vkCmdCopyAccelerationStructureKHR(Cmd_vkCmdCopyAccelerationStructureKHR);
        dispatch_vkCmdCopyAccelerationStructureToMemoryKHR => pass_vkCmdCopyAccelerationStructureToMemoryKHR(Cmd_vkCmdCopyAccelerationStructureToMemoryKHR);
        dispatch_vkCmdCopyBuffer => pass_vkCmdCopyBuffer(Cmd_vkCmdCopyBuffer);
        dispatch_vkCmdCopyBuffer2 => pass_vkCmdCopyBuffer2(Cmd_vkCmdCopyBuffer2);
        dispatch_vkCmdCopyBufferToImage => pass_vkCmdCopyBufferToImage(Cmd_vkCmdCopyBufferToImage);
        dispatch_vkCmdCopyBufferToImage2 => pass_vkCmdCopyBufferToImage2(Cmd_vkCmdCopyBufferToImage2);
        dispatch_vkCmdCopyImage => pass_vkCmdCopyImage(Cmd_vkCmdCopyImage);
        dispatch_vkCmdCopyImage2 => pass_vkCmdCopyImage2(Cmd_vkCmdCopyImage2);
        dispatch_vkCmdCopyImageToBuffer => pass_vkCmdCopyImageToBuffer(Cmd_vkCmdCopyImageToBuffer);
        dispatch_vkCmdCopyImageToBuffer2 => pass_vkCmdCopyImageToBuffer2(Cmd_vkCmdCopyImageToBuffer2);
        dispatch_vkCmdCopyMemoryToAccelerationStructureKHR => pass_vkCmdCopyMemoryToAccelerationStructureKHR(Cmd_vkCmdCopyMemoryToAccelerationStructureKHR);
        dispatch_vkCmdCopyQueryPoolResults => pass_vkCmdCopyQueryPoolResults(Cmd_vkCmdCopyQueryPoolResults);
        dispatch_vkCmdDispatch => pass_vkCmdDispatch(Cmd_vkCmdDispatch);
        dispatch_vkCmdDispatchBase => pass_vkCmdDispatchBase(Cmd_vkCmdDispatchBase);
        dispatch_vkCmdDispatchIndirect => pass_vkCmdDispatchIndirect(Cmd_vkCmdDispatchIndirect);
        dispatch_vkCmdDraw => pass_vkCmdDraw(Cmd_vkCmdDraw);
        dispatch_vkCmdDrawIndexed => pass_vkCmdDrawIndexed(Cmd_vkCmdDrawIndexed);
        dispatch_vkCmdDrawIndexedIndirect => pass_vkCmdDrawIndexedIndirect(Cmd_vkCmdDrawIndexedIndirect);
        dispatch_vkCmdDrawIndexedIndirectCount => pass_vkCmdDrawIndexedIndirectCount(Cmd_vkCmdDrawIndexedIndirectCount);
        dispatch_vkCmdDrawIndirect => pass_vkCmdDrawIndirect(Cmd_vkCmdDrawIndirect);
        dispatch_vkCmdDrawIndirectByteCountEXT => pass_vkCmdDrawIndirectByteCountEXT(Cmd_vkCmdDrawIndirectByteCountEXT);
        dispatch_vkCmdDrawIndirectCount => pass_vkCmdDrawIndirectCount(Cmd_vkCmdDrawIndirectCount);
        dispatch_vkCmdDrawMeshTasksEXT => pass_vkCmdDrawMeshTasksEXT(Cmd_vkCmdDrawMeshTasksEXT);
        dispatch_vkCmdDrawMeshTasksIndirectCountEXT => pass_vkCmdDrawMeshTasksIndirectCountEXT(Cmd_vkCmdDrawMeshTasksIndirectCountEXT);
        dispatch_vkCmdDrawMeshTasksIndirectEXT => pass_vkCmdDrawMeshTasksIndirectEXT(Cmd_vkCmdDrawMeshTasksIndirectEXT);
        dispatch_vkCmdDrawMultiEXT => pass_vkCmdDrawMultiEXT(Cmd_vkCmdDrawMultiEXT);
        dispatch_vkCmdDrawMultiIndexedEXT => pass_vkCmdDrawMultiIndexedEXT(Cmd_vkCmdDrawMultiIndexedEXT);
        dispatch_vkCmdEndConditionalRenderingEXT => pass_vkCmdEndConditionalRenderingEXT(Cmd_vkCmdEndConditionalRenderingEXT);
        dispatch_vkCmdEndQuery => pass_vkCmdEndQuery(Cmd_vkCmdEndQuery);
        dispatch_vkCmdEndQueryIndexedEXT => pass_vkCmdEndQueryIndexedEXT(Cmd_vkCmdEndQueryIndexedEXT);
        dispatch_vkCmdEndRenderPass => pass_vkCmdEndRenderPass(Cmd_vkCmdEndRenderPass);
        dispatch_vkCmdEndRenderPass2 => pass_vkCmdEndRenderPass2(Cmd_vkCmdEndRenderPass2);
        dispatch_vkCmdEndTransformFeedbackEXT => pass_vkCmdEndTransformFeedbackEXT(Cmd_vkCmdEndTransformFeedbackEXT);
        dispatch_vkCmdExecuteCommands => pass_vkCmdExecuteCommands(Cmd_vkCmdExecuteCommands);
        dispatch_vkCmdFillBuffer => pass_vkCmdFillBuffer(Cmd_vkCmdFillBuffer);
        dispatch_vkCmdNextSubpass => pass_vkCmdNextSubpass(Cmd_vkCmdNextSubpass);
        dispatch_vkCmdNextSubpass2 => pass_vkCmdNextSubpass2(Cmd_vkCmdNextSubpass2);
        dispatch_vkCmdPipelineBarrier => pass_vkCmdPipelineBarrier(Cmd_vkCmdPipelineBarrier);
        dispatch_vkCmdPipelineBarrier2 => pass_vkCmdPipelineBarrier2(Cmd_vkCmdPipelineBarrier2);
        dispatch_vkCmdPushConstants => pass_vkCmdPushConstants(Cmd_vkCmdPushConstants);
        dispatch_vkCmdPushConstants2 => pass_vkCmdPushConstants2(Cmd_vkCmdPushConstants2);
        dispatch_vkCmdPushDataEXT => pass_vkCmdPushDataEXT(Cmd_vkCmdPushDataEXT);
        dispatch_vkCmdPushDescriptorSet => pass_vkCmdPushDescriptorSet(Cmd_vkCmdPushDescriptorSet);
        dispatch_vkCmdPushDescriptorSet2 => pass_vkCmdPushDescriptorSet2(Cmd_vkCmdPushDescriptorSet2);
        dispatch_vkCmdResetEvent => pass_vkCmdResetEvent(Cmd_vkCmdResetEvent);
        dispatch_vkCmdResetEvent2 => pass_vkCmdResetEvent2(Cmd_vkCmdResetEvent2);
        dispatch_vkCmdResetQueryPool => pass_vkCmdResetQueryPool(Cmd_vkCmdResetQueryPool);
        dispatch_vkCmdResolveImage => pass_vkCmdResolveImage(Cmd_vkCmdResolveImage);
        dispatch_vkCmdResolveImage2 => pass_vkCmdResolveImage2(Cmd_vkCmdResolveImage2);
        dispatch_vkCmdSetAlphaToCoverageEnableEXT => pass_vkCmdSetAlphaToCoverageEnableEXT(Cmd_vkCmdSetAlphaToCoverageEnableEXT);
        dispatch_vkCmdSetAlphaToOneEnableEXT => pass_vkCmdSetAlphaToOneEnableEXT(Cmd_vkCmdSetAlphaToOneEnableEXT);
        dispatch_vkCmdSetAttachmentFeedbackLoopEnableEXT => pass_vkCmdSetAttachmentFeedbackLoopEnableEXT(Cmd_vkCmdSetAttachmentFeedbackLoopEnableEXT);
        dispatch_vkCmdSetBlendConstants => pass_vkCmdSetBlendConstants(Cmd_vkCmdSetBlendConstants);
        dispatch_vkCmdSetColorBlendAdvancedEXT => pass_vkCmdSetColorBlendAdvancedEXT(Cmd_vkCmdSetColorBlendAdvancedEXT);
        dispatch_vkCmdSetColorBlendEnableEXT => pass_vkCmdSetColorBlendEnableEXT(Cmd_vkCmdSetColorBlendEnableEXT);
        dispatch_vkCmdSetColorBlendEquationEXT => pass_vkCmdSetColorBlendEquationEXT(Cmd_vkCmdSetColorBlendEquationEXT);
        dispatch_vkCmdSetColorWriteEnableEXT => pass_vkCmdSetColorWriteEnableEXT(Cmd_vkCmdSetColorWriteEnableEXT);
        dispatch_vkCmdSetColorWriteMaskEXT => pass_vkCmdSetColorWriteMaskEXT(Cmd_vkCmdSetColorWriteMaskEXT);
        dispatch_vkCmdSetConservativeRasterizationModeEXT => pass_vkCmdSetConservativeRasterizationModeEXT(Cmd_vkCmdSetConservativeRasterizationModeEXT);
        dispatch_vkCmdSetCullMode => pass_vkCmdSetCullMode(Cmd_vkCmdSetCullMode);
        dispatch_vkCmdSetDepthBias => pass_vkCmdSetDepthBias(Cmd_vkCmdSetDepthBias);
        dispatch_vkCmdSetDepthBias2EXT => pass_vkCmdSetDepthBias2EXT(Cmd_vkCmdSetDepthBias2EXT);
        dispatch_vkCmdSetDepthBiasEnable => pass_vkCmdSetDepthBiasEnable(Cmd_vkCmdSetDepthBiasEnable);
        dispatch_vkCmdSetDepthBounds => pass_vkCmdSetDepthBounds(Cmd_vkCmdSetDepthBounds);
        dispatch_vkCmdSetDepthBoundsTestEnable => pass_vkCmdSetDepthBoundsTestEnable(Cmd_vkCmdSetDepthBoundsTestEnable);
        dispatch_vkCmdSetDepthClampEnableEXT => pass_vkCmdSetDepthClampEnableEXT(Cmd_vkCmdSetDepthClampEnableEXT);
        dispatch_vkCmdSetDepthClampRangeEXT => pass_vkCmdSetDepthClampRangeEXT(Cmd_vkCmdSetDepthClampRangeEXT);
        dispatch_vkCmdSetDepthClipEnableEXT => pass_vkCmdSetDepthClipEnableEXT(Cmd_vkCmdSetDepthClipEnableEXT);
        dispatch_vkCmdSetDepthClipNegativeOneToOneEXT => pass_vkCmdSetDepthClipNegativeOneToOneEXT(Cmd_vkCmdSetDepthClipNegativeOneToOneEXT);
        dispatch_vkCmdSetDepthCompareOp => pass_vkCmdSetDepthCompareOp(Cmd_vkCmdSetDepthCompareOp);
        dispatch_vkCmdSetDepthTestEnable => pass_vkCmdSetDepthTestEnable(Cmd_vkCmdSetDepthTestEnable);
        dispatch_vkCmdSetDepthWriteEnable => pass_vkCmdSetDepthWriteEnable(Cmd_vkCmdSetDepthWriteEnable);
        dispatch_vkCmdSetDeviceMask => pass_vkCmdSetDeviceMask(Cmd_vkCmdSetDeviceMask);
        dispatch_vkCmdSetEvent => pass_vkCmdSetEvent(Cmd_vkCmdSetEvent);
        dispatch_vkCmdSetEvent2 => pass_vkCmdSetEvent2(Cmd_vkCmdSetEvent2);
        dispatch_vkCmdSetExtraPrimitiveOverestimationSizeEXT => pass_vkCmdSetExtraPrimitiveOverestimationSizeEXT(Cmd_vkCmdSetExtraPrimitiveOverestimationSizeEXT);
        dispatch_vkCmdSetFragmentShadingRateKHR => pass_vkCmdSetFragmentShadingRateKHR(Cmd_vkCmdSetFragmentShadingRateKHR);
        dispatch_vkCmdSetFrontFace => pass_vkCmdSetFrontFace(Cmd_vkCmdSetFrontFace);
        dispatch_vkCmdSetLineRasterizationModeEXT => pass_vkCmdSetLineRasterizationModeEXT(Cmd_vkCmdSetLineRasterizationModeEXT);
        dispatch_vkCmdSetLineStipple => pass_vkCmdSetLineStipple(Cmd_vkCmdSetLineStipple);
        dispatch_vkCmdSetLineStippleEnableEXT => pass_vkCmdSetLineStippleEnableEXT(Cmd_vkCmdSetLineStippleEnableEXT);
        dispatch_vkCmdSetLineWidth => pass_vkCmdSetLineWidth(Cmd_vkCmdSetLineWidth);
        dispatch_vkCmdSetLogicOpEXT => pass_vkCmdSetLogicOpEXT(Cmd_vkCmdSetLogicOpEXT);
        dispatch_vkCmdSetLogicOpEnableEXT => pass_vkCmdSetLogicOpEnableEXT(Cmd_vkCmdSetLogicOpEnableEXT);
        dispatch_vkCmdSetPatchControlPointsEXT => pass_vkCmdSetPatchControlPointsEXT(Cmd_vkCmdSetPatchControlPointsEXT);
        dispatch_vkCmdSetPolygonModeEXT => pass_vkCmdSetPolygonModeEXT(Cmd_vkCmdSetPolygonModeEXT);
        dispatch_vkCmdSetPrimitiveRestartEnable => pass_vkCmdSetPrimitiveRestartEnable(Cmd_vkCmdSetPrimitiveRestartEnable);
        dispatch_vkCmdSetPrimitiveRestartIndexEXT => pass_vkCmdSetPrimitiveRestartIndexEXT(Cmd_vkCmdSetPrimitiveRestartIndexEXT);
        dispatch_vkCmdSetPrimitiveTopology => pass_vkCmdSetPrimitiveTopology(Cmd_vkCmdSetPrimitiveTopology);
        dispatch_vkCmdSetProvokingVertexModeEXT => pass_vkCmdSetProvokingVertexModeEXT(Cmd_vkCmdSetProvokingVertexModeEXT);
        dispatch_vkCmdSetRasterizationSamplesEXT => pass_vkCmdSetRasterizationSamplesEXT(Cmd_vkCmdSetRasterizationSamplesEXT);
        dispatch_vkCmdSetRasterizationStreamEXT => pass_vkCmdSetRasterizationStreamEXT(Cmd_vkCmdSetRasterizationStreamEXT);
        dispatch_vkCmdSetRasterizerDiscardEnable => pass_vkCmdSetRasterizerDiscardEnable(Cmd_vkCmdSetRasterizerDiscardEnable);
        dispatch_vkCmdSetRayTracingPipelineStackSizeKHR => pass_vkCmdSetRayTracingPipelineStackSizeKHR(Cmd_vkCmdSetRayTracingPipelineStackSizeKHR);
        dispatch_vkCmdSetRenderingAttachmentLocations => pass_vkCmdSetRenderingAttachmentLocations(Cmd_vkCmdSetRenderingAttachmentLocations);
        dispatch_vkCmdSetRenderingInputAttachmentIndices => pass_vkCmdSetRenderingInputAttachmentIndices(Cmd_vkCmdSetRenderingInputAttachmentIndices);
        dispatch_vkCmdSetSampleLocationsEXT => pass_vkCmdSetSampleLocationsEXT(Cmd_vkCmdSetSampleLocationsEXT);
        dispatch_vkCmdSetSampleLocationsEnableEXT => pass_vkCmdSetSampleLocationsEnableEXT(Cmd_vkCmdSetSampleLocationsEnableEXT);
        dispatch_vkCmdSetSampleMaskEXT => pass_vkCmdSetSampleMaskEXT(Cmd_vkCmdSetSampleMaskEXT);
        dispatch_vkCmdSetScissor => pass_vkCmdSetScissor(Cmd_vkCmdSetScissor);
        dispatch_vkCmdSetScissorWithCount => pass_vkCmdSetScissorWithCount(Cmd_vkCmdSetScissorWithCount);
        dispatch_vkCmdSetStencilCompareMask => pass_vkCmdSetStencilCompareMask(Cmd_vkCmdSetStencilCompareMask);
        dispatch_vkCmdSetStencilOp => pass_vkCmdSetStencilOp(Cmd_vkCmdSetStencilOp);
        dispatch_vkCmdSetStencilReference => pass_vkCmdSetStencilReference(Cmd_vkCmdSetStencilReference);
        dispatch_vkCmdSetStencilTestEnable => pass_vkCmdSetStencilTestEnable(Cmd_vkCmdSetStencilTestEnable);
        dispatch_vkCmdSetStencilWriteMask => pass_vkCmdSetStencilWriteMask(Cmd_vkCmdSetStencilWriteMask);
        dispatch_vkCmdSetTessellationDomainOriginEXT => pass_vkCmdSetTessellationDomainOriginEXT(Cmd_vkCmdSetTessellationDomainOriginEXT);
        dispatch_vkCmdSetVertexInputEXT => pass_vkCmdSetVertexInputEXT(Cmd_vkCmdSetVertexInputEXT);
        dispatch_vkCmdSetViewport => pass_vkCmdSetViewport(Cmd_vkCmdSetViewport);
        dispatch_vkCmdSetViewportWithCount => pass_vkCmdSetViewportWithCount(Cmd_vkCmdSetViewportWithCount);
        dispatch_vkCmdTraceRaysIndirect2KHR => pass_vkCmdTraceRaysIndirect2KHR(Cmd_vkCmdTraceRaysIndirect2KHR);
        dispatch_vkCmdTraceRaysIndirectKHR => pass_vkCmdTraceRaysIndirectKHR(Cmd_vkCmdTraceRaysIndirectKHR);
        dispatch_vkCmdTraceRaysKHR => pass_vkCmdTraceRaysKHR(Cmd_vkCmdTraceRaysKHR);
        dispatch_vkCmdUpdateBuffer => pass_vkCmdUpdateBuffer(Cmd_vkCmdUpdateBuffer);
        dispatch_vkCmdWaitEvents => pass_vkCmdWaitEvents(Cmd_vkCmdWaitEvents);
        dispatch_vkCmdWaitEvents2 => pass_vkCmdWaitEvents2(Cmd_vkCmdWaitEvents2);
        dispatch_vkCmdWriteAccelerationStructuresPropertiesKHR => pass_vkCmdWriteAccelerationStructuresPropertiesKHR(Cmd_vkCmdWriteAccelerationStructuresPropertiesKHR);
        dispatch_vkCmdWriteTimestamp => pass_vkCmdWriteTimestamp(Cmd_vkCmdWriteTimestamp);
        dispatch_vkCmdWriteTimestamp2 => pass_vkCmdWriteTimestamp2(Cmd_vkCmdWriteTimestamp2);
        dispatch_vkCreateAccelerationStructureKHR => pass_vkCreateAccelerationStructureKHR(Cmd_vkCreateAccelerationStructureKHR);
        dispatch_vkCreateBuffer => pass_vkCreateBuffer(Cmd_vkCreateBuffer);
        dispatch_vkCreateBufferView => pass_vkCreateBufferView(Cmd_vkCreateBufferView);
        dispatch_vkCreateDescriptorSetLayout => pass_vkCreateDescriptorSetLayout(Cmd_vkCreateDescriptorSetLayout);
        dispatch_vkCreateDescriptorUpdateTemplate => pass_vkCreateDescriptorUpdateTemplate(Cmd_vkCreateDescriptorUpdateTemplate);
        dispatch_vkCreateEvent => pass_vkCreateEvent(Cmd_vkCreateEvent);
        dispatch_vkCreateFence => pass_vkCreateFence(Cmd_vkCreateFence);
        dispatch_vkCreateFramebuffer => pass_vkCreateFramebuffer(Cmd_vkCreateFramebuffer);
        dispatch_vkCreatePipelineCache => pass_vkCreatePipelineCache(Cmd_vkCreatePipelineCache);
        dispatch_vkCreatePipelineLayout => pass_vkCreatePipelineLayout(Cmd_vkCreatePipelineLayout);
        dispatch_vkCreateQueryPool => pass_vkCreateQueryPool(Cmd_vkCreateQueryPool);
        dispatch_vkCreateRayTracingPipelinesKHR => pass_vkCreateRayTracingPipelinesKHR(Cmd_vkCreateRayTracingPipelinesKHR);
        dispatch_vkCreateRenderPass => pass_vkCreateRenderPass(Cmd_vkCreateRenderPass);
        dispatch_vkCreateRenderPass2 => pass_vkCreateRenderPass2(Cmd_vkCreateRenderPass2);
        dispatch_vkCreateSampler => pass_vkCreateSampler(Cmd_vkCreateSampler);
        dispatch_vkCreateSamplerYcbcrConversion => pass_vkCreateSamplerYcbcrConversion(Cmd_vkCreateSamplerYcbcrConversion);
        dispatch_vkCreateSemaphore => pass_vkCreateSemaphore(Cmd_vkCreateSemaphore);
        dispatch_vkDestroyAccelerationStructureKHR => pass_vkDestroyAccelerationStructureKHR(Cmd_vkDestroyAccelerationStructureKHR);
        dispatch_vkDestroyBuffer => pass_vkDestroyBuffer(Cmd_vkDestroyBuffer);
        dispatch_vkDestroyBufferView => pass_vkDestroyBufferView(Cmd_vkDestroyBufferView);
        dispatch_vkDestroyDescriptorSetLayout => pass_vkDestroyDescriptorSetLayout(Cmd_vkDestroyDescriptorSetLayout);
        dispatch_vkDestroyDescriptorUpdateTemplate => pass_vkDestroyDescriptorUpdateTemplate(Cmd_vkDestroyDescriptorUpdateTemplate);
        dispatch_vkDestroyEvent => pass_vkDestroyEvent(Cmd_vkDestroyEvent);
        dispatch_vkDestroyFence => pass_vkDestroyFence(Cmd_vkDestroyFence);
        dispatch_vkDestroyFramebuffer => pass_vkDestroyFramebuffer(Cmd_vkDestroyFramebuffer);
        dispatch_vkDestroyPipelineCache => pass_vkDestroyPipelineCache(Cmd_vkDestroyPipelineCache);
        dispatch_vkDestroyPipelineLayout => pass_vkDestroyPipelineLayout(Cmd_vkDestroyPipelineLayout);
        dispatch_vkDestroyQueryPool => pass_vkDestroyQueryPool(Cmd_vkDestroyQueryPool);
        dispatch_vkDestroyRenderPass => pass_vkDestroyRenderPass(Cmd_vkDestroyRenderPass);
        dispatch_vkDestroySampler => pass_vkDestroySampler(Cmd_vkDestroySampler);
        dispatch_vkDestroySamplerYcbcrConversion => pass_vkDestroySamplerYcbcrConversion(Cmd_vkDestroySamplerYcbcrConversion);
        dispatch_vkDestroySemaphore => pass_vkDestroySemaphore(Cmd_vkDestroySemaphore);
        dispatch_vkEndCommandBuffer => pass_vkEndCommandBuffer(Cmd_vkEndCommandBuffer);
        dispatch_vkGetAccelerationStructureBuildSizesKHR => pass_vkGetAccelerationStructureBuildSizesKHR(Cmd_vkGetAccelerationStructureBuildSizesKHR);
        dispatch_vkGetAccelerationStructureDeviceAddressKHR => pass_vkGetAccelerationStructureDeviceAddressKHR(Cmd_vkGetAccelerationStructureDeviceAddressKHR);
        dispatch_vkGetBufferDeviceAddress => pass_vkGetBufferDeviceAddress(Cmd_vkGetBufferDeviceAddress);
        dispatch_vkGetBufferOpaqueCaptureAddress => pass_vkGetBufferOpaqueCaptureAddress(Cmd_vkGetBufferOpaqueCaptureAddress);
        dispatch_vkGetCalibratedTimestampsKHR => pass_vkGetCalibratedTimestampsKHR(Cmd_vkGetCalibratedTimestampsKHR);
        dispatch_vkGetDeviceAccelerationStructureCompatibilityKHR => pass_vkGetDeviceAccelerationStructureCompatibilityKHR(Cmd_vkGetDeviceAccelerationStructureCompatibilityKHR);
        dispatch_vkGetDeviceGroupPeerMemoryFeatures => pass_vkGetDeviceGroupPeerMemoryFeatures(Cmd_vkGetDeviceGroupPeerMemoryFeatures);
        dispatch_vkGetDeviceImageSparseMemoryRequirements => pass_vkGetDeviceImageSparseMemoryRequirements(Cmd_vkGetDeviceImageSparseMemoryRequirements);
        dispatch_vkGetDeviceMemoryCommitment => pass_vkGetDeviceMemoryCommitment(Cmd_vkGetDeviceMemoryCommitment);
        dispatch_vkGetDeviceMemoryOpaqueCaptureAddress => pass_vkGetDeviceMemoryOpaqueCaptureAddress(Cmd_vkGetDeviceMemoryOpaqueCaptureAddress);
        dispatch_vkGetEventStatus => pass_vkGetEventStatus(Cmd_vkGetEventStatus);
        dispatch_vkGetFenceStatus => pass_vkGetFenceStatus(Cmd_vkGetFenceStatus);
        dispatch_vkGetImageOpaqueCaptureDataEXT => pass_vkGetImageOpaqueCaptureDataEXT(Cmd_vkGetImageOpaqueCaptureDataEXT);
        dispatch_vkGetImageSparseMemoryRequirements => pass_vkGetImageSparseMemoryRequirements(Cmd_vkGetImageSparseMemoryRequirements);
        dispatch_vkGetImageSparseMemoryRequirements2 => pass_vkGetImageSparseMemoryRequirements2(Cmd_vkGetImageSparseMemoryRequirements2);
        dispatch_vkCmdBeginRendering => pass_vkCmdBeginRendering(Cmd_vkCmdBeginRendering);
        dispatch_vkCmdEndRendering => pass_vkCmdEndRendering(Cmd_vkCmdEndRendering);
        dispatch_vkCmdEndRendering2KHR => pass_vkCmdEndRendering2KHR(Cmd_vkCmdEndRendering2KHR);
        dispatch_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR => pass_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR(Cmd_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR);
        dispatch_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR => pass_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR(Cmd_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR);
        dispatch_vkGetPhysicalDeviceDescriptorSizeEXT => pass_vkGetPhysicalDeviceDescriptorSizeEXT(Cmd_vkGetPhysicalDeviceDescriptorSizeEXT);
        dispatch_vkGetPhysicalDeviceExternalBufferProperties => pass_vkGetPhysicalDeviceExternalBufferProperties(Cmd_vkGetPhysicalDeviceExternalBufferProperties);
        dispatch_vkGetPhysicalDeviceExternalFenceProperties => pass_vkGetPhysicalDeviceExternalFenceProperties(Cmd_vkGetPhysicalDeviceExternalFenceProperties);
        dispatch_vkGetPhysicalDeviceExternalSemaphoreProperties => pass_vkGetPhysicalDeviceExternalSemaphoreProperties(Cmd_vkGetPhysicalDeviceExternalSemaphoreProperties);
        dispatch_vkGetPhysicalDeviceFeatures => pass_vkGetPhysicalDeviceFeatures(Cmd_vkGetPhysicalDeviceFeatures);
        dispatch_vkGetPhysicalDeviceFeatures2 => pass_vkGetPhysicalDeviceFeatures2(Cmd_vkGetPhysicalDeviceFeatures2);
        dispatch_vkGetPhysicalDeviceFragmentShadingRatesKHR => pass_vkGetPhysicalDeviceFragmentShadingRatesKHR(Cmd_vkGetPhysicalDeviceFragmentShadingRatesKHR);
        dispatch_vkGetPhysicalDeviceMultisamplePropertiesEXT => pass_vkGetPhysicalDeviceMultisamplePropertiesEXT(Cmd_vkGetPhysicalDeviceMultisamplePropertiesEXT);
        dispatch_vkGetPhysicalDeviceQueueFamilyProperties => pass_vkGetPhysicalDeviceQueueFamilyProperties(Cmd_vkGetPhysicalDeviceQueueFamilyProperties);
        dispatch_vkGetPhysicalDeviceQueueFamilyProperties2 => pass_vkGetPhysicalDeviceQueueFamilyProperties2(Cmd_vkGetPhysicalDeviceQueueFamilyProperties2);
        dispatch_vkGetPhysicalDeviceSparseImageFormatProperties => pass_vkGetPhysicalDeviceSparseImageFormatProperties(Cmd_vkGetPhysicalDeviceSparseImageFormatProperties);
        dispatch_vkGetPhysicalDeviceSparseImageFormatProperties2 => pass_vkGetPhysicalDeviceSparseImageFormatProperties2(Cmd_vkGetPhysicalDeviceSparseImageFormatProperties2);
        dispatch_vkGetPipelineCacheData => pass_vkGetPipelineCacheData(Cmd_vkGetPipelineCacheData);
        dispatch_vkGetQueryPoolResults => pass_vkGetQueryPoolResults(Cmd_vkGetQueryPoolResults);
        dispatch_vkGetRayTracingCaptureReplayShaderGroupHandlesKHR => pass_vkGetRayTracingCaptureReplayShaderGroupHandlesKHR(Cmd_vkGetRayTracingCaptureReplayShaderGroupHandlesKHR);
        dispatch_vkGetRayTracingShaderGroupHandlesKHR => pass_vkGetRayTracingShaderGroupHandlesKHR(Cmd_vkGetRayTracingShaderGroupHandlesKHR);
        dispatch_vkGetRayTracingShaderGroupStackSizeKHR => pass_vkGetRayTracingShaderGroupStackSizeKHR(Cmd_vkGetRayTracingShaderGroupStackSizeKHR);
        dispatch_vkGetRenderAreaGranularity => pass_vkGetRenderAreaGranularity(Cmd_vkGetRenderAreaGranularity);
        dispatch_vkGetRenderingAreaGranularity => pass_vkGetRenderingAreaGranularity(Cmd_vkGetRenderingAreaGranularity);
        dispatch_vkGetSemaphoreCounterValue => pass_vkGetSemaphoreCounterValue(Cmd_vkGetSemaphoreCounterValue);
        dispatch_vkMergePipelineCaches => pass_vkMergePipelineCaches(Cmd_vkMergePipelineCaches);
        dispatch_vkRegisterCustomBorderColorEXT => pass_vkRegisterCustomBorderColorEXT(Cmd_vkRegisterCustomBorderColorEXT);
        dispatch_vkResetEvent => pass_vkResetEvent(Cmd_vkResetEvent);
        dispatch_vkResetFences => pass_vkResetFences(Cmd_vkResetFences);
        dispatch_vkResetQueryPool => pass_vkResetQueryPool(Cmd_vkResetQueryPool);
        dispatch_vkSetEvent => pass_vkSetEvent(Cmd_vkSetEvent);
        dispatch_vkSignalSemaphore => pass_vkSignalSemaphore(Cmd_vkSignalSemaphore);
        dispatch_vkTrimCommandPool => pass_vkTrimCommandPool(Cmd_vkTrimCommandPool);
        dispatch_vkUnregisterCustomBorderColorEXT => pass_vkUnregisterCustomBorderColorEXT(Cmd_vkUnregisterCustomBorderColorEXT);
        dispatch_vkUpdateDescriptorSets => pass_vkUpdateDescriptorSets(Cmd_vkUpdateDescriptorSets);
        dispatch_vkWaitForFences => pass_vkWaitForFences(Cmd_vkWaitForFences);
        dispatch_vkWaitSemaphores => pass_vkWaitSemaphores(Cmd_vkWaitSemaphores);
        // VVV Vulkan Video decode (opt-in via VK_VVV_venus_video_decode)
        dispatch_vkGetPhysicalDeviceVideoCapabilitiesKHR => pass_vkGetPhysicalDeviceVideoCapabilitiesKHR(Cmd_vkGetPhysicalDeviceVideoCapabilitiesKHR);
        dispatch_vkGetPhysicalDeviceVideoFormatPropertiesKHR => pass_vkGetPhysicalDeviceVideoFormatPropertiesKHR(Cmd_vkGetPhysicalDeviceVideoFormatPropertiesKHR);
        dispatch_vkDestroyVideoSessionKHR => pass_vkDestroyVideoSessionKHR(Cmd_vkDestroyVideoSessionKHR);
        dispatch_vkBindVideoSessionMemoryKHR => pass_vkBindVideoSessionMemoryKHR(Cmd_vkBindVideoSessionMemoryKHR);
        dispatch_vkDestroyVideoSessionParametersKHR => pass_vkDestroyVideoSessionParametersKHR(Cmd_vkDestroyVideoSessionParametersKHR);
    );

    fn dispatch_vkCreateVideoSessionKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCreateVideoSessionKHR,
    ) {
        let dev_id = args.device as usize as u64;
        let guest_id = unsafe { *args.pVideoSession };
        crate::generated::passthrough::pass_vkCreateVideoSessionKHR(self, &self.ctx.objects, args);
        if args.ret == VK_SUCCESS {
            if let Some(dev) = self.ctx.objects.get_device(dev_id) {
                dev.retain_video_obj_slabs(guest_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkCreateVideoSessionParametersKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCreateVideoSessionParametersKHR,
    ) {
        let dev_id = args.device as usize as u64;
        let guest_id = unsafe { *args.pVideoSessionParameters };
        crate::generated::passthrough::pass_vkCreateVideoSessionParametersKHR(
            self,
            &self.ctx.objects,
            args,
        );
        if args.ret == VK_SUCCESS {
            if let Some(dev) = self.ctx.objects.get_device(dev_id) {
                dev.retain_video_obj_slabs(guest_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkUpdateVideoSessionParametersKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkUpdateVideoSessionParametersKHR,
    ) {
        let dev_id = args.device as usize as u64;
        let params_id = args.videoSessionParameters;
        crate::generated::passthrough::pass_vkUpdateVideoSessionParametersKHR(
            self,
            &self.ctx.objects,
            args,
        );
        if args.ret == VK_SUCCESS {
            if let Some(dev) = self.ctx.objects.get_device(dev_id) {
                dev.retain_video_obj_slabs(params_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkBeginCommandBuffer(&mut self, args: &mut Cmd_vkBeginCommandBuffer) {
        let cb_id = args.commandBuffer as usize as u64;
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.clear_cmdbuf_slabs(cb_id);
            }
        }
        crate::generated::passthrough::pass_vkBeginCommandBuffer(self, &self.ctx.objects, args);
    }

    fn dispatch_vkResetCommandBuffer(&mut self, args: &mut Cmd_vkResetCommandBuffer) {
        let cb_id = args.commandBuffer as usize as u64;
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.clear_cmdbuf_slabs(cb_id);
            }
        }
        crate::generated::passthrough::pass_vkResetCommandBuffer(self, &self.ctx.objects, args);
    }

    fn dispatch_vkResetCommandPool(&mut self, args: &mut Cmd_vkResetCommandPool) {
        let pool_id = args.commandPool;
        if let Some(pool) = self.ctx.objects.get_command_pool(pool_id) {
            pool.clear_all_slabs();
        }
        crate::generated::passthrough::pass_vkResetCommandPool(self, &self.ctx.objects, args);
    }

    fn dispatch_vkGetImageSubresourceLayout(&mut self, args: &mut Cmd_vkGetImageSubresourceLayout) {
        if device::dispatch_get_image_subresource_layout(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetImageSubresourceLayout2(
        &mut self,
        args: &mut Cmd_vkGetImageSubresourceLayout2,
    ) {
        if device::dispatch_get_image_subresource_layout2(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetDeviceImageSubresourceLayout(
        &mut self,
        args: &mut Cmd_vkGetDeviceImageSubresourceLayout,
    ) {
        if device::dispatch_get_device_image_subresource_layout(&self.ctx.objects, args).is_err() {
            self.ctx.set_fatal();
        }
    }
    fn dispatch_vkGetImageDrmFormatModifierPropertiesEXT(
        &mut self,
        args: &mut Cmd_vkGetImageDrmFormatModifierPropertiesEXT,
    ) {
        if device::dispatch_get_image_drm_format_modifier_properties_ext(&self.ctx.objects, args)
            .is_err()
        {
            self.ctx.set_fatal();
        }
    }

    fn dispatch_vkCmdBeginVideoCodingKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCmdBeginVideoCodingKHR,
    ) {
        let cb_id = args.commandBuffer as usize as u64;
        crate::generated::passthrough::pass_vkCmdBeginVideoCodingKHR(self, &self.ctx.objects, args);
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.retain_cmdbuf_slabs(cb_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkCmdControlVideoCodingKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCmdControlVideoCodingKHR,
    ) {
        let cb_id = args.commandBuffer as usize as u64;
        crate::generated::passthrough::pass_vkCmdControlVideoCodingKHR(self, &self.ctx.objects, args);
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.retain_cmdbuf_slabs(cb_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkCmdDecodeVideoKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCmdDecodeVideoKHR,
    ) {
        let cb_id = args.commandBuffer as usize as u64;
        crate::generated::passthrough::pass_vkCmdDecodeVideoKHR(self, &self.ctx.objects, args);
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.retain_cmdbuf_slabs(cb_id, dec.retain_active_slabs());
            }
        }
    }

    fn dispatch_vkCmdEndVideoCodingKHR(
        &mut self,
        dec: &mut CsDecoder,
        args: &mut Cmd_vkCmdEndVideoCodingKHR,
    ) {
        let cb_id = args.commandBuffer as usize as u64;
        crate::generated::passthrough::pass_vkCmdEndVideoCodingKHR(self, &self.ctx.objects, args);
        if let Some((_, pid)) = self.ctx.objects.get_command_buffer_info(cb_id) {
            if let Some(pool) = self.ctx.objects.get_command_pool(pid) {
                pool.retain_cmdbuf_slabs(cb_id, dec.retain_active_slabs());
            }
        }
    }

    fatal_dispatch!(
        // Forbidden blocking / legacy calls (`virglrenderer` calls `vkr_context_set_fatal`):
        dispatch_vkDeviceWaitIdle(Cmd_vkDeviceWaitIdle);
        dispatch_vkQueueWaitIdle(Cmd_vkQueueWaitIdle);
        dispatch_vkGetDeviceQueue(Cmd_vkGetDeviceQueue);

        // Client-side layer enumeration (`virglrenderer` leaves `NULL`):
        dispatch_vkEnumerateInstanceLayerProperties(Cmd_vkEnumerateInstanceLayerProperties);
        dispatch_vkEnumerateDeviceLayerProperties(Cmd_vkEnumerateDeviceLayerProperties);

        // Guest-side memory mapping / flushing (`virglrenderer` leaves `NULL`):
        dispatch_vkFlushMappedMemoryRanges(Cmd_vkFlushMappedMemoryRanges);
        dispatch_vkInvalidateMappedMemoryRanges(Cmd_vkInvalidateMappedMemoryRanges);
        dispatch_vkUnmapMemory(Cmd_vkUnmapMemory);
        dispatch_vkUnmapMemory2(Cmd_vkUnmapMemory2);

        // Client-side private data (`virglrenderer` leaves `NULL`):
        dispatch_vkCreatePrivateDataSlot(Cmd_vkCreatePrivateDataSlot);
        dispatch_vkDestroyPrivateDataSlot(Cmd_vkDestroyPrivateDataSlot);
        dispatch_vkGetPrivateData(Cmd_vkGetPrivateData);
        dispatch_vkSetPrivateData(Cmd_vkSetPrivateData);

        // Disabled extensions (`VK_KHR_deferred_host_operations`, `VK_EXT_tooling_info`,
        // `VK_KHR_copy_memory_indirect`) & host-side RT commands (`virglrenderer` leaves `NULL`):
        dispatch_vkCreateDeferredOperationKHR(Cmd_vkCreateDeferredOperationKHR);
        dispatch_vkDestroyDeferredOperationKHR(Cmd_vkDestroyDeferredOperationKHR);
        dispatch_vkGetDeferredOperationMaxConcurrencyKHR(Cmd_vkGetDeferredOperationMaxConcurrencyKHR);
        dispatch_vkGetDeferredOperationResultKHR(Cmd_vkGetDeferredOperationResultKHR);
        dispatch_vkDeferredOperationJoinKHR(Cmd_vkDeferredOperationJoinKHR);
        dispatch_vkGetPhysicalDeviceToolProperties(Cmd_vkGetPhysicalDeviceToolProperties);
        dispatch_vkCopyAccelerationStructureKHR(Cmd_vkCopyAccelerationStructureKHR);
        dispatch_vkWriteAccelerationStructuresPropertiesKHR(Cmd_vkWriteAccelerationStructuresPropertiesKHR);
        dispatch_vkCmdCopyMemoryIndirectKHR(Cmd_vkCmdCopyMemoryIndirectKHR);
        dispatch_vkCmdCopyMemoryToImageIndirectKHR(Cmd_vkCmdCopyMemoryToImageIndirectKHR);
    );
}

#[cfg(test)]
pub(crate) mod test_icd {
    use core::ffi::{c_char, c_void, CStr};
    use std::ptr;
    use std::sync::Arc;

    use crate::generated::vk_sys::*;
    use crate::vulkan::VulkanLibrary;

    const MOCK_INSTANCE: usize = 0x1001;
    const MOCK_PHYS: usize = 0x2001;

    unsafe extern "C" fn enum_instance_version(p_api_version: *mut u32) -> VkResult {
        unsafe { *p_api_version = VK_API_VERSION_1_3 };
        VK_SUCCESS
    }

    unsafe extern "C" fn create_instance(
        _p_create_info: *const VkInstanceCreateInfo,
        _p_allocator: *const VkAllocationCallbacks,
        p_instance: *mut VkInstance,
    ) -> VkResult {
        unsafe { *p_instance = MOCK_INSTANCE as VkInstance };
        VK_SUCCESS
    }

    unsafe extern "C" fn destroy_instance(
        _instance: VkInstance,
        _p_allocator: *const VkAllocationCallbacks,
    ) {
    }

    unsafe extern "C" fn enum_physical_devices(
        _instance: VkInstance,
        p_count: *mut u32,
        p_devices: *mut VkPhysicalDevice,
    ) -> VkResult {
        if p_devices.is_null() {
            unsafe { *p_count = 1 };
            return VK_SUCCESS;
        }
        unsafe {
            let cap = *p_count;
            if cap == 0 {
                return VK_INCOMPLETE;
            }
            *p_count = 1;
            *p_devices = MOCK_PHYS as VkPhysicalDevice;
        }
        VK_SUCCESS
    }

    unsafe extern "C" fn get_phys_props(
        _phys: VkPhysicalDevice,
        p_props: *mut VkPhysicalDeviceProperties,
    ) {
        let mut props = VkPhysicalDeviceProperties::default();
        props.apiVersion = VK_API_VERSION_1_3;
        props.vendorID = 0x1af4;
        props.deviceID = 0x1050;
        for (i, &b) in b"mock-venus\0".iter().enumerate() {
            props.deviceName[i] = b as c_char;
        }
        unsafe { *p_props = props };
    }

    pub unsafe extern "C" fn mock_get_instance_proc_addr(
        instance: VkInstance,
        p_name: *const c_char,
    ) -> *const c_void {
        if p_name.is_null() {
            return ptr::null();
        }
        let name = unsafe { CStr::from_ptr(p_name) }.to_bytes();
        if instance.is_null() {
            match name {
                b"vkEnumerateInstanceVersion" => {
                    return enum_instance_version as *const () as *const c_void;
                }
                b"vkCreateInstance" => {
                    return create_instance as *const () as *const c_void;
                }
                _ => return ptr::null(),
            }
        }
        match name {
            b"vkDestroyInstance" => destroy_instance as *const () as *const c_void,
            b"vkEnumeratePhysicalDevices" => enum_physical_devices as *const () as *const c_void,
            b"vkGetPhysicalDeviceProperties" => get_phys_props as *const () as *const c_void,
            _ => ptr::null(),
        }
    }

    pub fn mock_vulkan() -> Arc<VulkanLibrary> {
        Arc::new(unsafe {
            VulkanLibrary::from_get_instance_proc_addr(Some(mock_get_instance_proc_addr))
                .expect("build mock VulkanLibrary")
        })
    }
}

#[cfg(test)]
mod tests {
    use core::ffi::CStr;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use venus_backend::VenusBackend as _;

    use super::test_icd::mock_vulkan;
    use super::*;
    use crate::backend::RustVenusBackend;
    use crate::generated::info::{VN_VK_XML_VERSION, VN_WIRE_FORMAT_VERSION};
    use crate::generated::wire_commands::VK_COMMAND_GENERATE_REPLY_BIT_EXT;
    use crate::generated::wire_structs::{
        vn_encode_VkCommandStreamDescriptionMESA, vn_encode_VkInstanceCreateInfo,
    };

    fn write_set_reply(enc: &CsEncoder, res_id: u32, offset: usize, size: usize) {
        let stream = VkCommandStreamDescriptionMESA {
            resourceId: res_id,
            offset,
            size,
        };
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_COMMAND_TYPE_vkSetReplyCommandStreamMESA_EXT);
        g.write_i32(0);
        g.write_simple_pointer(true);
        unsafe { vn_encode_VkCommandStreamDescriptionMESA(&mut g, &stream) };
    }

    fn write_seek_reply(enc: &CsEncoder, position: usize) {
        let mut g = enc.acquire().unwrap();
        g.write_i32(VK_COMMAND_TYPE_vkSeekReplyCommandStreamMESA_EXT);
        g.write_i32(0);
        g.write_u64(position as u64);
    }

    #[test]
    fn backend_with_mock_vulkan_reports_venus_capset_and_zeroes_unknown() {
        let mut backend = RustVenusBackend::with_vulkan_in_memory(mock_vulkan());
        assert!(backend.fence_fd().is_none());
        assert_eq!(backend.get_capset_info(4), (0, 160));
        assert_eq!(backend.get_capset_info(99), (0, 0));

        let mut cap = vec![0xffu8; 160];
        backend.fill_caps(4, 0, &mut cap);
        let wire_ver = u32::from_le_bytes(cap[0..4].try_into().unwrap());
        let xml_ver = u32::from_le_bytes(cap[4..8].try_into().unwrap());
        assert_eq!(wire_ver, VN_WIRE_FORMAT_VERSION);
        assert_eq!(xml_ver, VN_VK_XML_VERSION);

        let mut unknown = vec![0xaa; 64];
        backend.fill_caps(99, 0, &mut unknown);
        assert!(unknown.iter().all(|&b| b == 0));

        assert!(backend.ctx_create(1, 4, b"mock").is_ok());
        assert!(backend.ctx_create(1, 4, b"dup").is_err());
        backend.ctx_destroy(1);
    }

    #[test]
    fn context_submit_cmd_runs_instance_enum_and_execute_streams_with_mock_icd() {
        let ctx = VenusContext::new(1, b"mock-ctx", mock_vulkan(), FenceChannel::in_memory());
        let reply_mem = Arc::new(MappedMemory::from_zeroed_vec(4096).unwrap());
        ctx.attach_mapped_resource(1, reply_mem.clone());

        let fatal = Arc::new(AtomicBool::new(false));
        let cmd_enc = CsEncoder::new(fatal);
        let mut cmd_buf = vec![0u32; 512];
        unsafe {
            cmd_enc.set_stream(
                0,
                cmd_buf.as_mut_ptr().cast::<u8>(),
                cmd_buf.len() * 4,
                0,
                cmd_buf.len() * 4,
            );
        }

        write_set_reply(&cmd_enc, 1, 0, 4096);
        // vkCreateInstance(guest_id = 10)
        {
            let ci = VkInstanceCreateInfo {
                sType: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
                ..Default::default()
            };
            let mut g = cmd_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkCreateInstance_EXT);
            g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
            g.write_simple_pointer(true);
            unsafe { vn_encode_VkInstanceCreateInfo(&mut g, &ci) };
            g.write_simple_pointer(false); // pAllocator
            g.write_simple_pointer(true); // pInstance
            g.write_u64(10);
        }
        // vkEnumeratePhysicalDevices count query + array query ([101])
        for (count, ptr_val) in [(0u32, None), (1u32, Some(101u64))] {
            let mut g = cmd_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkEnumeratePhysicalDevices_EXT);
            g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
            g.write_u64(10);
            g.write_simple_pointer(true);
            g.write_u32(count);
            if let Some(pd_id) = ptr_val {
                g.write_array_size(1);
                g.write_u64(pd_id);
            } else {
                g.write_array_size(0);
            }
        }
        let words_written = cmd_enc.position() / 4;
        assert!(ctx.submit_cmd(&cmd_buf[..words_written]).is_ok());

        // Inspect decoded reply buffer (4-byte alignment per scalar/array).
        let rep = unsafe { std::slice::from_raw_parts(reply_mem.as_mut_ptr(), 256) };
        // Reply 1: vkCreateInstance -> cmd(4), ret(4), ptr(8)=1, handle(8)=10.
        assert_eq!(i32::from_le_bytes(rep[0..4].try_into().unwrap()), VK_COMMAND_TYPE_vkCreateInstance_EXT);
        assert_eq!(i32::from_le_bytes(rep[4..8].try_into().unwrap()), VK_SUCCESS);
        assert_eq!(u64::from_le_bytes(rep[16..24].try_into().unwrap()), 10);
        // Reply 2: count-only EnumeratePhysicalDevices -> cmd(4), ret(4), ptr(8), count(4)=1, arr(8)=0 (offset 24..52).
        assert_eq!(
            i32::from_le_bytes(rep[24..28].try_into().unwrap()),
            VK_COMMAND_TYPE_vkEnumeratePhysicalDevices_EXT
        );
        assert_eq!(i32::from_le_bytes(rep[28..32].try_into().unwrap()), VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(rep[40..44].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(rep[44..52].try_into().unwrap()), 0);
        // Reply 3: array EnumeratePhysicalDevices -> cmd(4), ret(4), ptr(8), count(4)=1, arr(8)=1, pd(8)=101.
        assert_eq!(u64::from_le_bytes(rep[80..88].try_into().unwrap()), 101);

        let pd = ctx.objects.get_physical_device(101).expect("physical device registered");
        let dev_name = unsafe { CStr::from_ptr(pd.properties.deviceName.as_ptr()) };
        assert_eq!(dev_name, c"mock-venus");

        // Secondary stream via vkExecuteCommandStreamsMESA writing reply at offset 256.
        let sec_mem = Arc::new(MappedMemory::from_zeroed_vec(512).unwrap());
        ctx.attach_mapped_resource(2, sec_mem.clone());
        let sec_enc = CsEncoder::new(Arc::new(AtomicBool::new(false)));
        unsafe { sec_enc.set_stream(2, sec_mem.as_mut_ptr(), 512, 0, 512) };
        {
            let mut g = sec_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkEnumerateInstanceVersion_EXT);
            g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
            g.write_simple_pointer(true);
        }
        let sec_size = sec_enc.position();

        let outer_enc = CsEncoder::new(Arc::new(AtomicBool::new(false)));
        let mut outer_words = vec![0u32; 128];
        unsafe {
            outer_enc.set_stream(
                0,
                outer_words.as_mut_ptr().cast::<u8>(),
                outer_words.len() * 4,
                0,
                outer_words.len() * 4,
            );
        }
        {
            let desc = VkCommandStreamDescriptionMESA {
                resourceId: 2,
                offset: 0,
                size: sec_size,
            };
            let mut g = outer_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkExecuteCommandStreamsMESA_EXT);
            g.write_i32(0);
            g.write_u32(1); // streamCount
            g.write_array_size(1);
            unsafe { vn_encode_VkCommandStreamDescriptionMESA(&mut g, &desc) };
            g.write_array_size(1);
            g.write_u64(256); // pReplyPositions[0]
            g.write_u32(0); // dependencyCount
            g.write_array_size(0);
            g.write_u32(0); // flags
        }
        assert!(ctx.submit_cmd(&outer_words[..outer_enc.position() / 4]).is_ok());
        let ver_rep = unsafe { std::slice::from_raw_parts(reply_mem.as_mut_ptr().add(256), 20) };
        assert_eq!(
            i32::from_le_bytes(ver_rep[0..4].try_into().unwrap()),
            VK_COMMAND_TYPE_vkEnumerateInstanceVersion_EXT
        );
        assert_eq!(i32::from_le_bytes(ver_rep[4..8].try_into().unwrap()), VK_SUCCESS);
        assert_eq!(u32::from_le_bytes(ver_rep[16..20].try_into().unwrap()), VK_API_VERSION_1_3);

        // Nested vkExecuteCommandStreamsMESA is fatal and locks out subsequent submit_cmd.
        let nested_mem = Arc::new(MappedMemory::from_zeroed_vec(512).unwrap());
        ctx.attach_mapped_resource(3, nested_mem.clone());
        let nested_enc = CsEncoder::new(Arc::new(AtomicBool::new(false)));
        unsafe { nested_enc.set_stream(3, nested_mem.as_mut_ptr(), 512, 0, 512) };
        {
            let desc = VkCommandStreamDescriptionMESA {
                resourceId: 2,
                offset: 0,
                size: sec_size,
            };
            let mut g = nested_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkExecuteCommandStreamsMESA_EXT);
            g.write_i32(0);
            g.write_u32(1);
            g.write_array_size(1);
            unsafe { vn_encode_VkCommandStreamDescriptionMESA(&mut g, &desc) };
            g.write_array_size(0);
            g.write_u32(0);
            g.write_array_size(0);
            g.write_u32(0);
        }
        outer_enc.seek_stream(0);
        {
            let desc = VkCommandStreamDescriptionMESA {
                resourceId: 3,
                offset: 0,
                size: nested_enc.position(),
            };
            let mut g = outer_enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkExecuteCommandStreamsMESA_EXT);
            g.write_i32(0);
            g.write_u32(1);
            g.write_array_size(1);
            unsafe { vn_encode_VkCommandStreamDescriptionMESA(&mut g, &desc) };
            g.write_array_size(0);
            g.write_u32(0);
            g.write_array_size(0);
            g.write_u32(0);
        }
        assert_eq!(
            ctx.submit_cmd(&outer_words[..outer_enc.position() / 4]),
            Err(-libc::EINVAL)
        );
        assert!(ctx.get_fatal());
        assert_eq!(ctx.submit_cmd(&[]), Err(-libc::EINVAL));
    }

    #[test]
    fn video_decode_opt_in_gates_video_extensions_from_vanilla_guests() {
        use std::ptr;
        use crate::generated::info::is_vvv_video_extension;
        use crate::instance::VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME;

        // Vanilla guest (enabledExtensionCount = 0) gets video_decode_enabled = false.
        let ctx_vanilla = VenusContext::new(10, b"vanilla", mock_vulkan(), FenceChannel::in_memory());
        let mut ci = VkInstanceCreateInfo {
            sType: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            ..Default::default()
        };
        let mut inst_handle: VkInstance = 100usize as VkInstance;
        let mut args = Cmd_vkCreateInstance {
            pCreateInfo: &ci,
            pAllocator: ptr::null(),
            pInstance: &mut inst_handle,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(instance::dispatch_create_instance(
            &ctx_vanilla.vulkan,
            &ctx_vanilla.pool,
            &ctx_vanilla.objects,
            &ctx_vanilla.sync_queues,
            &ctx_vanilla.instance,
            &mut args,
        )
        .is_ok());
        assert_eq!(args.ret, VK_SUCCESS);
        assert!(!ctx_vanilla.instance.lock().unwrap().as_ref().unwrap().video_decode_enabled);
        ctx_vanilla.destroy();

        // Patched guest enabling VK_VVV_venus_video_decode gets video_decode_enabled = true.
        let ctx_video = VenusContext::new(11, b"vvv-video", mock_vulkan(), FenceChannel::in_memory());
        let ext_ptr = VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME.as_ptr();
        ci.enabledExtensionCount = 1;
        ci.ppEnabledExtensionNames = &ext_ptr;
        let mut inst_handle2: VkInstance = 101usize as VkInstance;
        let mut args2 = Cmd_vkCreateInstance {
            pCreateInfo: &ci,
            pAllocator: ptr::null(),
            pInstance: &mut inst_handle2,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(instance::dispatch_create_instance(
            &ctx_video.vulkan,
            &ctx_video.pool,
            &ctx_video.objects,
            &ctx_video.sync_queues,
            &ctx_video.instance,
            &mut args2,
        )
        .is_ok());
        assert_eq!(args2.ret, VK_SUCCESS);
        assert!(ctx_video.instance.lock().unwrap().as_ref().unwrap().video_decode_enabled);
        ctx_video.destroy();

        // Unknown instance extension is still rejected cleanly.
        let ctx_bad = VenusContext::new(12, b"bad-ext", mock_vulkan(), FenceChannel::in_memory());
        let bad_ptr = c"VK_EXT_not_a_real_extension".as_ptr();
        ci.enabledExtensionCount = 1;
        ci.ppEnabledExtensionNames = &bad_ptr;
        let mut inst_handle3: VkInstance = 102usize as VkInstance;
        let mut args3 = Cmd_vkCreateInstance {
            pCreateInfo: &ci,
            pAllocator: ptr::null(),
            pInstance: &mut inst_handle3,
            ret: VK_SUCCESS,
        };
        assert!(instance::dispatch_create_instance(
            &ctx_bad.vulkan,
            &ctx_bad.pool,
            &ctx_bad.objects,
            &ctx_bad.sync_queues,
            &ctx_bad.instance,
            &mut args3,
        )
        .is_ok());
        assert_eq!(args3.ret, VK_ERROR_EXTENSION_NOT_PRESENT);
        ctx_bad.destroy();

        assert!(is_vvv_video_extension("VK_KHR_video_queue"));
        assert!(is_vvv_video_extension("VK_KHR_video_decode_av1"));
        assert!(!is_vvv_video_extension("VK_KHR_timeline_semaphore"));
    }

    #[test]
    fn fatal_dispatch_command_marks_context_fatal() {
        let ctx = VenusContext::new(2, b"fatal-ctx", mock_vulkan(), FenceChannel::in_memory());
        let fatal = Arc::new(AtomicBool::new(false));
        let enc = CsEncoder::new(fatal);
        let mut words = vec![0u32; 32];
        unsafe {
            enc.set_stream(0, words.as_mut_ptr().cast::<u8>(), 128, 0, 128);
        }
        write_seek_reply(&enc, 0);
        // vkDeviceWaitIdle is in fatal_dispatch! and sets ctx.set_fatal().
        {
            let mut g = enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkDeviceWaitIdle_EXT);
            g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
            g.write_u64(0);
        }
        assert_eq!(ctx.submit_cmd(&words[..enc.position() / 4]), Err(-libc::EINVAL));
        assert!(ctx.get_fatal());
    }
}
