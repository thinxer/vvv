//! Vulkan device lifecycle, image/shader/pool objects, memory-requirements spoofing,
//! and host-copy/descriptor-heap helpers.

use core::ffi::{c_char, c_void};
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::cs::TempSlab;
use crate::device_pool::{HostDevicePool, SharedHostDevice};
use crate::generated::info::ExtensionTable;
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::nvidia_quirks;
use crate::object::{ObjectPayload, ObjectTable};
use crate::physical_device::VenusPhysicalDevice;
use crate::pnext;
use crate::queue::{FenceChannel, VenusQueue};

pub struct VenusDescriptorPool {
    pub id: u64,
    pub sets: Mutex<HashSet<u64>>,
}

impl VenusDescriptorPool {
    pub fn release_children(&self, objects: &ObjectTable) {
        let ids: Vec<u64> = self.sets.lock().unwrap().drain().collect();
        objects.remove_ids(&ids);
    }
}

pub struct VenusCommandPool {
    pub id: u64,
    pub cmdbufs: Mutex<HashSet<u64>>,
    /// Decoded `TempPool` slabs pinned per command buffer until CB/pool reset or free.
    /// Works around NVIDIA drivers retaining raw `vkCmdDecodeVideoKHR` `pNext` pointers
    /// until `vkQueueSubmit2`.
    pub video_temp_slabs: Mutex<HashMap<u64, Vec<Arc<TempSlab>>>>,
}

impl VenusCommandPool {
    pub fn release_children(&self, objects: &ObjectTable) {
        self.video_temp_slabs.lock().unwrap().clear();
        let ids: Vec<u64> = self.cmdbufs.lock().unwrap().drain().collect();
        objects.remove_ids(&ids);
    }

    pub fn retain_cmdbuf_slabs(&self, cb_id: u64, slabs: Vec<Arc<TempSlab>>) {
        if slabs.is_empty() {
            return;
        }
        self.video_temp_slabs
            .lock()
            .unwrap()
            .entry(cb_id)
            .or_default()
            .extend(slabs);
    }

    pub fn clear_cmdbuf_slabs(&self, cb_id: u64) {
        let mut map = self.video_temp_slabs.lock().unwrap();
        if !map.is_empty() {
            map.remove(&cb_id);
        }
    }

    pub fn clear_all_slabs(&self) {
        let mut map = self.video_temp_slabs.lock().unwrap();
        if !map.is_empty() {
            map.clear();
        }
    }
}

pub struct VenusDevice {
    pub id: u64,
    pub shared: Arc<SharedHostDevice>,
    pub handle: VkDevice,
    pub physical_device: Arc<VenusPhysicalDevice>,
    pub proc_table: DeviceProcTable,
    pub queues: Mutex<Vec<Arc<VenusQueue>>>,
    pub free_syncs: Mutex<Vec<VkFence>>,
    pub objects: Mutex<HashSet<u64>>,
    /// Decoded `TempPool` slabs pinned per video session / session-parameters ID until destroy.
    pub video_obj_slabs: Mutex<HashMap<u64, Vec<Arc<TempSlab>>>>,
}

unsafe impl Send for VenusDevice {}
unsafe impl Sync for VenusDevice {}

impl VenusDevice {
    #[inline]
    pub fn track_object(&self, id: u64) {
        self.objects.lock().unwrap().insert(id);
    }

    #[inline]
    pub fn untrack_object(&self, id: u64) {
        self.objects.lock().unwrap().remove(&id);
        let mut slabs = self.video_obj_slabs.lock().unwrap();
        if !slabs.is_empty() {
            slabs.remove(&id);
        }
    }

    pub fn retain_video_obj_slabs(&self, id: u64, slabs: Vec<Arc<TempSlab>>) {
        if slabs.is_empty() {
            return;
        }
        self.video_obj_slabs
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .extend(slabs);
    }

    pub fn lookup_queue(
        &self,
        flags: VkDeviceQueueCreateFlags,
        family: u32,
        index: u32,
    ) -> Option<Arc<VenusQueue>> {
        self.queues
            .lock()
            .unwrap()
            .iter()
            .find(|q| q.flags == flags && q.family == family && q.index == index)
            .cloned()
    }

    pub fn alloc_sync_fence(&self) -> Option<VkFence> {
        if let Some(fence) = self.free_syncs.lock().unwrap().pop() {
            let reset = self.proc_table.ResetFences?;
            if unsafe { reset(self.handle, 1, &fence) } == VK_SUCCESS {
                return Some(fence);
            }
            if let Some(destroy) = self.proc_table.DestroyFence {
                unsafe { destroy(self.handle, fence, ptr::null()) };
            }
            return None;
        }
        let Some(create_fn) = self.proc_table.CreateFence else { return None };
        // Internal queue-timeline fences are only waited on via `vkWaitForFences()`
        // and never exported as `sync_fd`. Keep them non-exportable (`pNext = null`),
        // because NVIDIA's Vulkan driver falls back to a 10 ms blind `ppoll` sleep when
        // `vkWaitForFences()` waits on a `SYNC_FD`-exportable fence.
        let ci = VkFenceCreateInfo {
            sType: VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
        };
        let mut fence: VkFence = 0;
        if unsafe { create_fn(self.handle, &ci, ptr::null(), &mut fence) } != VK_SUCCESS {
            return None;
        }
        Some(fence)
    }

    pub fn free_sync_fence(&self, fence: VkFence) {
        self.free_syncs.lock().unwrap().push(fence);
    }

    pub fn sync_scanout(&self) -> Result<(), i32> {
        let thresh = crate::stall_threshold_ms();
        let t0 = (thresh > 0).then(std::time::Instant::now);
        let queues = self.queues.lock().unwrap().clone();
        let n = queues.len();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
        // Submit all uncovered queues before waiting so they can progress in parallel.
        let mut targets = Vec::with_capacity(n);
        for q in queues {
            let generation = q.enqueue_marker(None)?;
            targets.push((q, generation));
        }
        for (q, generation) in targets {
            q.wait_generation(generation, deadline)?;
        }
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] sync_scanout dev={} queues={} elapsed={:.1}ms",
                    crate::monotonic_secs(),
                    self.id,
                    n,
                    elapsed_ms,
                );
            }
        }
        Ok(())
    }

    pub fn wait_all_queues_blocking(&self) {
        let queues: Vec<Arc<VenusQueue>> = self.queues.lock().unwrap().clone();
        for q in queues {
            q.wait_idle_blocking();
        }
    }

    pub fn destroy_child_object(&self, obj_type: VkObjectType, handle: u64, payload: ObjectPayload, objects: &ObjectTable) {
        let vk = &self.proc_table;
        let d = self.handle;
        unsafe {
            match obj_type {
                VK_OBJECT_TYPE_SEMAPHORE => if let Some(f) = vk.DestroySemaphore { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_FENCE => if let Some(f) = vk.DestroyFence { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_DEVICE_MEMORY => {
                    if let Some(f) = vk.FreeMemory { f(d, handle, ptr::null()); }
                    if let ObjectPayload::DeviceMemory(mem) = payload {
                        mem.release_backing();
                    }
                }
                VK_OBJECT_TYPE_BUFFER => if let Some(f) = vk.DestroyBuffer { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_IMAGE => if let Some(f) = vk.DestroyImage { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_EVENT => if let Some(f) = vk.DestroyEvent { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_QUERY_POOL => if let Some(f) = vk.DestroyQueryPool { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_BUFFER_VIEW => if let Some(f) = vk.DestroyBufferView { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_IMAGE_VIEW => if let Some(f) = vk.DestroyImageView { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_SHADER_MODULE => if let Some(f) = vk.DestroyShaderModule { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_PIPELINE_CACHE => if let Some(f) = vk.DestroyPipelineCache { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_PIPELINE_LAYOUT => if let Some(f) = vk.DestroyPipelineLayout { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_RENDER_PASS => if let Some(f) = vk.DestroyRenderPass { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_PIPELINE => {
                    if handle != 0
                        && let Some(f) = vk.DestroyPipeline
                    {
                        f(d, handle, ptr::null());
                    }
                }
                VK_OBJECT_TYPE_DESCRIPTOR_SET_LAYOUT => if let Some(f) = vk.DestroyDescriptorSetLayout { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_SAMPLER => if let Some(f) = vk.DestroySampler { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_DESCRIPTOR_POOL => {
                    if let ObjectPayload::DescriptorPool(p) = &payload {
                        p.release_children(objects);
                    }
                    if let Some(f) = vk.DestroyDescriptorPool { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_FRAMEBUFFER => if let Some(f) = vk.DestroyFramebuffer { f(d, handle, ptr::null()); },
                VK_OBJECT_TYPE_COMMAND_POOL => {
                    if let ObjectPayload::CommandPool(p) = &payload {
                        p.release_children(objects);
                    }
                    if let Some(f) = vk.DestroyCommandPool { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_SAMPLER_YCBCR_CONVERSION => {
                    if let Some(f) = vk.DestroySamplerYcbcrConversion { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_DESCRIPTOR_UPDATE_TEMPLATE => {
                    if let Some(f) = vk.DestroyDescriptorUpdateTemplate { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_ACCELERATION_STRUCTURE_KHR => {
                    if let Some(f) = vk.DestroyAccelerationStructureKHR { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_VIDEO_SESSION_PARAMETERS_KHR => {
                    if let Some(f) = vk.DestroyVideoSessionParametersKHR { f(d, handle, ptr::null()); }
                }
                VK_OBJECT_TYPE_VIDEO_SESSION_KHR => {
                    if let Some(f) = vk.DestroyVideoSessionKHR { f(d, handle, ptr::null()); }
                }
                _ => {}
            }
        }
    }

    pub fn destroy(
        &self,
        objects: &ObjectTable,
        sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    ) {
        let thresh = crate::stall_threshold_ms();
        let t_total = (thresh > 0).then(std::time::Instant::now);
        self.wait_all_queues_blocking();
        let wait_ms = t_total.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        let t_leaked = (thresh > 0).then(std::time::Instant::now);
        let leaked_ids: Vec<u64> = self.objects.lock().unwrap().drain().collect();
        let leaked_count = leaked_ids.len();
        let mut deferred_sessions = Vec::new();
        for id in leaked_ids {
            if let Some(entry) = objects.remove_any(id) {
                if entry.obj_type == VK_OBJECT_TYPE_VIDEO_SESSION_KHR {
                    deferred_sessions.push(entry);
                } else {
                    self.destroy_child_object(entry.obj_type, entry.handle, entry.payload, objects);
                }
            }
        }
        for entry in deferred_sessions {
            self.destroy_child_object(entry.obj_type, entry.handle, entry.payload, objects);
        }
        let leaked_ms = t_leaked.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        let t_queues = (thresh > 0).then(std::time::Instant::now);
        let queues: Vec<Arc<VenusQueue>> = self.queues.lock().unwrap().drain(..).collect();
        let queue_count = queues.len();
        for q in queues {
            q.destroy(objects, sync_queues);
        }
        let queues_ms = t_queues.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);

        let syncs: Vec<VkFence> = self.free_syncs.lock().unwrap().drain(..).collect();
        if let Some(destroy_fence) = self.proc_table.DestroyFence {
            for f in syncs {
                unsafe { destroy_fence(self.handle, f, ptr::null()) };
            }
        }
        let _ = objects.remove_typed(VK_OBJECT_TYPE_DEVICE, self.id);

        if let Some(t_total) = t_total {
            let total_ms = t_total.elapsed().as_secs_f64() * 1e3;
            if total_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] dev_destroy dev={} total={:.1}ms (wait={:.1}ms leaked={}({:.1}ms) queues={}({:.1}ms))",
                    crate::monotonic_secs(),
                    self.id,
                    total_ms,
                    wait_ms,
                    leaked_count,
                    leaked_ms,
                    queue_count,
                    queues_ms,
                );
            }
        }
    }
}

pub fn dispatch_create_device(
    ctx_id: u32,
    pool: &HostDevicePool,
    objects: &ObjectTable,
    sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    fences: &Arc<FenceChannel>,
    args: &mut Cmd_vkCreateDevice,
) -> Result<(), ()> {
    let pd_id = args.physicalDevice as usize as u64;
    let Some(pd) = objects.get_physical_device(pd_id) else {
        return Err(());
    };
    let (queue_create_infos, mut ext_ptrs) = {
        let ci_ref = unsafe { &*args.pCreateInfo };

        // Validate queue counts per family matching vkr_device.c:94-128.
        let mut counts = vec![0u32; pd.queue_family_properties.len()];
        let mut qcis = Vec::with_capacity(ci_ref.queueCreateInfoCount as usize);
        for i in 0..ci_ref.queueCreateInfoCount as usize {
            let qci = unsafe { *ci_ref.pQueueCreateInfos.add(i) };
            let fam = qci.queueFamilyIndex as usize;
            if fam >= pd.queue_family_properties.len() {
                args.ret = VK_ERROR_UNKNOWN;
                return Ok(());
            }
            if pd.queue_family_properties[fam].queueCount - counts[fam] < qci.queueCount {
                args.ret = VK_ERROR_UNKNOWN;
                return Ok(());
            }
            counts[fam] += qci.queueCount;
            qcis.push(qci);
        }

        let mut exts = Vec::with_capacity(ci_ref.enabledExtensionCount as usize + 6);
        for i in 0..ci_ref.enabledExtensionCount as usize {
            exts.push(unsafe { *ci_ref.ppEnabledExtensionNames.add(i) });
        }
        (qcis, exts)
    };

    let guest_id = unsafe { *args.pDevice as usize as u64 };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    let has_ext = |list: &[*const c_char], target: &CStr| -> bool {
        list.iter()
            .any(|&p| !p.is_null() && unsafe { CStr::from_ptr(p) } == target)
    };
    if pd.ext_external_memory_host && !has_ext(&ext_ptrs, c"VK_EXT_external_memory_host") {
        ext_ptrs.push(c"VK_EXT_external_memory_host".as_ptr());
    }
    if pd.khr_portability_subset && !has_ext(&ext_ptrs, c"VK_KHR_portability_subset") {
        ext_ptrs.push(c"VK_KHR_portability_subset".as_ptr());
    }
    if pd.khr_external_memory_fd && !has_ext(&ext_ptrs, c"VK_KHR_external_memory_fd") {
        ext_ptrs.push(c"VK_KHR_external_memory_fd".as_ptr());
    }
    if pd.ext_external_memory_dma_buf && !has_ext(&ext_ptrs, c"VK_EXT_external_memory_dma_buf") {
        ext_ptrs.push(c"VK_EXT_external_memory_dma_buf".as_ptr());
    }
    if pd.khr_external_fence_fd && !has_ext(&ext_ptrs, c"VK_KHR_external_fence_fd") {
        ext_ptrs.push(c"VK_KHR_external_fence_fd".as_ptr());
    }
    if !pd.host_ext_memory_budget {
        ext_ptrs.retain(|&p| {
            p.is_null() || unsafe { CStr::from_ptr(p) } != c"VK_EXT_memory_budget"
        });
    }

    let ci_mut = unsafe { &mut *(args.pCreateInfo as *mut VkDeviceCreateInfo) };
    let orig_ext_count = ci_mut.enabledExtensionCount;
    let orig_ext_names = ci_mut.ppEnabledExtensionNames;
    ci_mut.enabledExtensionCount = ext_ptrs.len() as u32;
    ci_mut.ppEnabledExtensionNames = ext_ptrs.as_ptr();

    if pd.proc_table.CreateDevice.is_none() {
        ci_mut.enabledExtensionCount = orig_ext_count;
        ci_mut.ppEnabledExtensionNames = orig_ext_names;
        return Err(());
    }
    unsafe { vn_replace_vkCreateDevice_args_handle(args, objects) };
    let shared = match pool.get_or_create_device(&pd, ci_mut, &ext_ptrs, &queue_create_infos) {
        Ok(s) => {
            args.ret = VK_SUCCESS;
            s
        }
        Err(ret) => {
            ci_mut.enabledExtensionCount = orig_ext_count;
            ci_mut.ppEnabledExtensionNames = orig_ext_names;
            args.ret = ret;
            return Ok(());
        }
    };
    ci_mut.enabledExtensionCount = orig_ext_count;
    ci_mut.ppEnabledExtensionNames = orig_ext_names;

    let ext_table = ExtensionTable::from_cstrs(&ext_ptrs);
    let proc_table = unsafe {
        init_device_proc_table(
            shared.handle,
            pd.proc_table.GetDeviceProcAddr,
            pd.api_version,
            &ext_table,
        )
    };
    let host_handle = shared.handle;

    let dev = Arc::new(VenusDevice {
        id: guest_id,
        shared,
        handle: host_handle,
        physical_device: pd.clone(),
        proc_table,
        queues: Mutex::new(Vec::new()),
        free_syncs: Mutex::new(Vec::new()),
        objects: Mutex::new(HashSet::new()),
        video_obj_slabs: Mutex::new(HashMap::new()),
    });

    // Bind per-context queues to shared host queues (not inserted into ObjectTable until vkGetDeviceQueue2).
    for qci in &queue_create_infos {
        for j in 0..qci.queueCount {
            let Some(shared_q) = dev.shared.lookup_queue(qci.flags, qci.queueFamilyIndex, j) else {
                dev.destroy(objects, sync_queues);
                args.ret = VK_ERROR_INITIALIZATION_FAILED;
                return Ok(());
            };
            match VenusQueue::create(
                ctx_id,
                dev.clone(),
                qci.flags,
                qci.queueFamilyIndex,
                j,
                shared_q.handle,
                shared_q.vk_mutex.clone(),
                fences.clone(),
            ) {
                Ok(q) => dev.queues.lock().unwrap().push(q),
                Err(vk_err) => {
                    dev.destroy(objects, sync_queues);
                    args.ret = vk_err;
                    return Ok(());
                }
            }
        }
    }

    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_DEVICE,
        host_handle as usize as u64,
        ObjectPayload::Device(dev.clone()),
    ) {
        dev.destroy(objects, sync_queues);
        return Err(());
    }
    pd.add_device(dev);
    Ok(())
}

pub fn dispatch_destroy_device(
    objects: &ObjectTable,
    sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    args: &Cmd_vkDestroyDevice,
) {
    let dev_id = args.device as usize as u64;
    if let Some(dev) = objects.get_device(dev_id) {
        dev.physical_device.remove_device(dev_id);
        dev.destroy(objects, sync_queues);
    }
}

/// RAII guard that temporarily rewrites a guest `LINEAR` / `mod 0` `VkImageCreateInfo`
/// into a host `VK_IMAGE_TILING_OPTIMAL` + `OPAQUE_FD` create info and restores all
/// mutated fields and `pNext` links on drop.
struct OptimalRedirectGuard {
    ci: *mut VkImageCreateInfo,
    orig_tiling: VkImageTiling,
    prev_mod_list: *mut c_void,
    mod_list_node: *const c_void,
    prev_mod_exp: *mut c_void,
    mod_exp_node: *const c_void,
    ext_mem: *mut VkExternalMemoryImageCreateInfo,
    orig_handle_types: VkExternalMemoryHandleTypeFlags,
}

impl OptimalRedirectGuard {
    unsafe fn apply(ci: *mut VkImageCreateInfo) -> Self {
        let orig_tiling = unsafe { (*ci).tiling };
        unsafe { (*ci).tiling = VK_IMAGE_TILING_OPTIMAL };

        let prev_mod_list = unsafe {
            pnext::find_prev_struct(
                ci.cast(),
                VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_LIST_CREATE_INFO_EXT,
            )
        };
        let mod_list_node = if !prev_mod_list.is_null() {
            let node = unsafe { pnext::pnext_get_next(prev_mod_list) };
            let next_after = unsafe { (*(node as *const VkBaseInStructure)).pNext };
            unsafe { pnext::pnext_set_next(prev_mod_list, next_after.cast()) };
            node
        } else {
            ptr::null()
        };

        let prev_mod_exp = unsafe {
            pnext::find_prev_struct(
                ci.cast(),
                VK_STRUCTURE_TYPE_IMAGE_DRM_FORMAT_MODIFIER_EXPLICIT_CREATE_INFO_EXT,
            )
        };
        let mod_exp_node = if !prev_mod_exp.is_null() {
            let node = unsafe { pnext::pnext_get_next(prev_mod_exp) };
            let next_after = unsafe { (*(node as *const VkBaseInStructure)).pNext };
            unsafe { pnext::pnext_set_next(prev_mod_exp, next_after.cast()) };
            node
        } else {
            ptr::null()
        };

        let mut ext_mem = unsafe {
            pnext::find_struct((*ci).pNext, VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO)
                as *mut VkExternalMemoryImageCreateInfo
        };
        let mut orig_handle_types = 0u32;
        if !ext_mem.is_null() {
            let ht = unsafe { (*ext_mem).handleTypes };
            if (ht & VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32) != 0 {
                orig_handle_types = ht;
                unsafe {
                    (*ext_mem).handleTypes =
                        (ht & !(VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32))
                            | (VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT as u32);
                }
            } else {
                ext_mem = ptr::null_mut();
            }
        }

        Self {
            ci,
            orig_tiling,
            prev_mod_list,
            mod_list_node,
            prev_mod_exp,
            mod_exp_node,
            ext_mem,
            orig_handle_types,
        }
    }
}

impl Drop for OptimalRedirectGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.ext_mem.is_null() {
                (*self.ext_mem).handleTypes = self.orig_handle_types;
            }
            if !self.prev_mod_exp.is_null() {
                pnext::pnext_set_next(self.prev_mod_exp, self.mod_exp_node);
            }
            if !self.prev_mod_list.is_null() {
                pnext::pnext_set_next(self.prev_mod_list, self.mod_list_node);
            }
            (*self.ci).tiling = self.orig_tiling;
        }
    }
}

pub fn dispatch_create_image(objects: &ObjectTable, args: &mut Cmd_vkCreateImage) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let guest_id = unsafe { *args.pImage };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    let ci = unsafe { &mut *(args.pCreateInfo as *mut VkImageCreateInfo) };
    let nv_optimal_redirect = unsafe {
        nvidia_quirks::should_redirect_linear_color_image(
            dev.physical_device.nv_optimal_linear_redirect(),
            ci,
        )
    };
    let _redirect_guard = nv_optimal_redirect.map(|_| unsafe { OptimalRedirectGuard::apply(ci) });

    let stripped_yuv_orig_usage = if nv_optimal_redirect.is_none()
        && ci.imageType == VK_IMAGE_TYPE_2D
        && unsafe { nvidia_quirks::image_create_info_is_linear_mod_only(ci) }
    {
        nvidia_quirks::strip_speculative_linear_yuv_color_usage(
            dev.physical_device.nv_optimal_linear_redirect(),
            ci.format,
            ci.usage,
        )
        .map(|stripped| {
            let orig = ci.usage;
            ci.usage = stripped;
            orig
        })
    } else {
        None
    };

    let shifted_plane0_layout = if nv_optimal_redirect.is_none() && dev.physical_device.is_nvidia {
        unsafe { nvidia_quirks::find_explicit_linear_plane0_layout_mut(ci) }
    } else {
        None
    };
    let shifted_plane0_offset = match shifted_plane0_layout {
        Some(layout_ptr) => {
            let off = unsafe { (*layout_ptr).offset };
            unsafe { (*layout_ptr).offset = 0 };
            off
        }
        None => 0,
    };

    let Some(create_fn) = dev.proc_table.CreateImage else {
        if let Some(layout_ptr) = shifted_plane0_layout {
            unsafe { (*layout_ptr).offset = shifted_plane0_offset };
        }
        if let Some(orig) = stripped_yuv_orig_usage {
            ci.usage = orig;
        }
        return Err(());
    };
    unsafe { vn_replace_vkCreateImage_args_handle(args, objects) };
    let mut host_handle: VkImage = 0;
    args.ret = unsafe { create_fn(args.device, args.pCreateInfo, ptr::null(), &mut host_handle) };

    if let Some(layout_ptr) = shifted_plane0_layout {
        unsafe { (*layout_ptr).offset = shifted_plane0_offset };
    }
    if let Some(orig) = stripped_yuv_orig_usage {
        ci.usage = orig;
    }
    drop(_redirect_guard);
    if args.ret != VK_SUCCESS {
        if args.ret < 0 {
            eprintln!(
                "venus: vkCreateImage host error ret={} guest_id={} format={} usage={:#x} tiling={}",
                args.ret, guest_id, ci.format, ci.usage, ci.tiling
            );
        }
        return Ok(());
    }

    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_IMAGE,
        host_handle,
        ObjectPayload::Image {
            dev_id,
            shifted_plane0_offset,
            nv_optimal_redirect,
        },
    ) {
        if let Some(destroy_fn) = dev.proc_table.DestroyImage {
            unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_destroy_image(objects: &ObjectTable, args: &mut Cmd_vkDestroyImage) -> Result<(), ()> {
    let img_id = args.image;
    if img_id == 0 {
        return Ok(());
    }
    if !objects.has_type(img_id, VK_OBJECT_TYPE_IMAGE) {
        return Ok(());
    }
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyImage else {
        return Err(());
    };
    unsafe {
        vn_replace_vkDestroyImage_args_handle(args, objects);
        destroy_fn(args.device, args.image, ptr::null());
    }
    dev.untrack_object(img_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_IMAGE, img_id);
    Ok(())
}

pub fn dispatch_create_image_view(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateImageView,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let guest_id = unsafe { *args.pView };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }
    let Some(create_fn) = dev.proc_table.CreateImageView else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateImageView_args_handle(args, objects) };
    let mut host_handle: VkImageView = 0;
    args.ret = unsafe { create_fn(args.device, args.pCreateInfo, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        if args.ret < 0 {
            let ci = unsafe { &*args.pCreateInfo };
            eprintln!(
                "venus: vkCreateImageView host error ret={} guest_id={} format={} viewType={}",
                args.ret, guest_id, ci.format, ci.viewType
            );
        }
        return Ok(());
    }
    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_IMAGE_VIEW,
        host_handle,
        ObjectPayload::Simple { dev_id },
    ) {
        if let Some(destroy_fn) = dev.proc_table.DestroyImageView {
            unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_destroy_image_view(
    objects: &ObjectTable,
    args: &mut Cmd_vkDestroyImageView,
) -> Result<(), ()> {
    let view_id = args.imageView;
    if view_id == 0 || !objects.has_type(view_id, VK_OBJECT_TYPE_IMAGE_VIEW) {
        return Ok(());
    }
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyImageView else {
        return Err(());
    };
    unsafe {
        vn_replace_vkDestroyImageView_args_handle(args, objects);
        destroy_fn(args.device, args.imageView, ptr::null());
    }
    dev.untrack_object(view_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_IMAGE_VIEW, view_id);
    Ok(())
}

pub fn dispatch_create_shader_module(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateShaderModule,
) -> Result<(), ()> {
    if unsafe { (*args.pCreateInfo).codeSize % 4 != 0 } {
        return Err(());
    }
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let guest_id = unsafe { *args.pShaderModule };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }
    let Some(create_fn) = dev.proc_table.CreateShaderModule else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateShaderModule_args_handle(args, objects) };
    let mut host_handle: VkShaderModule = 0;
    args.ret = unsafe { create_fn(args.device, args.pCreateInfo, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }
    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_SHADER_MODULE,
        host_handle,
        ObjectPayload::Simple { dev_id },
    ) {
        if let Some(destroy_fn) = dev.proc_table.DestroyShaderModule {
            unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_destroy_shader_module(
    objects: &ObjectTable,
    args: &mut Cmd_vkDestroyShaderModule,
) -> Result<(), ()> {
    let mod_id = args.shaderModule;
    if mod_id == 0 || !objects.has_type(mod_id, VK_OBJECT_TYPE_SHADER_MODULE) {
        return Ok(());
    }
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyShaderModule else {
        return Err(());
    };
    unsafe {
        vn_replace_vkDestroyShaderModule_args_handle(args, objects);
        destroy_fn(args.device, args.shaderModule, ptr::null());
    }
    dev.untrack_object(mod_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_SHADER_MODULE, mod_id);
    Ok(())
}

pub fn dispatch_create_descriptor_pool(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateDescriptorPool,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let guest_id = unsafe { *args.pDescriptorPool };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }
    let Some(create_fn) = dev.proc_table.CreateDescriptorPool else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateDescriptorPool_args_handle(args, objects) };
    let mut host_handle: VkDescriptorPool = 0;
    args.ret = unsafe { create_fn(args.device, args.pCreateInfo, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }
    let pool = Arc::new(VenusDescriptorPool {
        id: guest_id,
        sets: Mutex::new(HashSet::new()),
    });
    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_DESCRIPTOR_POOL,
        host_handle,
        ObjectPayload::DescriptorPool(pool),
    ) {
        if let Some(destroy_fn) = dev.proc_table.DestroyDescriptorPool {
            unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_destroy_descriptor_pool(
    objects: &ObjectTable,
    args: &mut Cmd_vkDestroyDescriptorPool,
) -> Result<(), ()> {
    let pool_id = args.descriptorPool;
    if pool_id == 0 {
        return Ok(());
    }
    let Some(pool) = objects.get_descriptor_pool(pool_id) else {
        return Ok(());
    };
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyDescriptorPool else {
        return Err(());
    };
    pool.release_children(objects);
    unsafe {
        vn_replace_vkDestroyDescriptorPool_args_handle(args, objects);
        destroy_fn(args.device, args.descriptorPool, ptr::null());
    }
    dev.untrack_object(pool_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_DESCRIPTOR_POOL, pool_id);
    Ok(())
}

pub fn dispatch_reset_descriptor_pool(
    objects: &ObjectTable,
    args: &mut Cmd_vkResetDescriptorPool,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(pool) = objects.get_descriptor_pool(args.descriptorPool) else {
        return Err(());
    };
    let Some(reset_fn) = dev.proc_table.ResetDescriptorPool else {
        return Err(());
    };
    unsafe {
        vn_replace_vkResetDescriptorPool_args_handle(args, objects);
        args.ret = reset_fn(args.device, args.descriptorPool, args.flags);
    }
    pool.release_children(objects);
    Ok(())
}

pub fn dispatch_allocate_descriptor_sets(
    objects: &ObjectTable,
    args: &mut Cmd_vkAllocateDescriptorSets,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let alloc_info = unsafe { &*args.pAllocateInfo };
    let Some(pool) = objects.get_descriptor_pool(alloc_info.descriptorPool) else {
        return Err(());
    };
    let count = alloc_info.descriptorSetCount as usize;
    let mut guest_ids = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    for i in 0..count {
        let gid = unsafe { *args.pDescriptorSets.add(i) };
        if !seen.insert(gid) || !objects.reserve_check(gid) {
            return Err(());
        }
        guest_ids.push(gid);
    }
    let Some(alloc_fn) = dev.proc_table.AllocateDescriptorSets else {
        return Err(());
    };
    unsafe { vn_replace_vkAllocateDescriptorSets_args_handle(args, objects) };
    let mut host_handles = vec![0u64; count];
    args.ret = unsafe { alloc_fn(args.device, args.pAllocateInfo, host_handles.as_mut_ptr()) };
    if args.ret != VK_SUCCESS {
        for i in 0..count {
            unsafe { *args.pDescriptorSets.add(i) = 0 };
        }
        return Ok(());
    }
    let mut pool_sets = pool.sets.lock().unwrap();
    for i in 0..count {
        if !objects.insert(
            guest_ids[i],
            VK_OBJECT_TYPE_DESCRIPTOR_SET,
            host_handles[i],
            ObjectPayload::DescriptorSet {
                dev_id,
                pool_id: pool.id,
            },
        ) {
            return Err(());
        }
        pool_sets.insert(guest_ids[i]);
    }
    Ok(())
}

pub fn dispatch_free_descriptor_sets(
    objects: &ObjectTable,
    args: &mut Cmd_vkFreeDescriptorSets,
) -> Result<(), ()> {
    if args.descriptorSetCount != 0 && args.pDescriptorSets.is_null() {
        return Err(());
    }
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(free_fn) = dev.proc_table.FreeDescriptorSets else {
        return Err(());
    };
    let count = args.descriptorSetCount as usize;
    let mut to_remove = Vec::with_capacity(count);
    for i in 0..count {
        let sid = unsafe { *args.pDescriptorSets.add(i) };
        if sid != 0 {
            to_remove.push((sid, objects.get_descriptor_set_pool(sid)));
        }
    }
    unsafe {
        vn_replace_vkFreeDescriptorSets_args_handle(args, objects);
        args.ret = free_fn(
            args.device,
            args.descriptorPool,
            args.descriptorSetCount,
            args.pDescriptorSets,
        );
    }
    for (sid, pool_opt) in to_remove {
        if let Some(pid) = pool_opt {
            if let Some(pool) = objects.get_descriptor_pool(pid) {
                pool.sets.lock().unwrap().remove(&sid);
            }
        }
        let _ = objects.remove_typed(VK_OBJECT_TYPE_DESCRIPTOR_SET, sid);
    }
    args.ret = VK_SUCCESS;
    Ok(())
}

pub fn dispatch_create_command_pool(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateCommandPool,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let guest_id = unsafe { *args.pCommandPool };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }
    let Some(create_fn) = dev.proc_table.CreateCommandPool else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateCommandPool_args_handle(args, objects) };
    let mut host_handle: VkCommandPool = 0;
    args.ret = unsafe { create_fn(args.device, args.pCreateInfo, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }
    let pool = Arc::new(VenusCommandPool {
        id: guest_id,
        cmdbufs: Mutex::new(HashSet::new()),
        video_temp_slabs: Mutex::new(HashMap::new()),
    });
    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_COMMAND_POOL,
        host_handle,
        ObjectPayload::CommandPool(pool),
    ) {
        if let Some(destroy_fn) = dev.proc_table.DestroyCommandPool {
            unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
        }
        return Err(());
    }
    dev.track_object(guest_id);
    Ok(())
}

pub fn dispatch_destroy_command_pool(
    objects: &ObjectTable,
    args: &mut Cmd_vkDestroyCommandPool,
) -> Result<(), ()> {
    let pool_id = args.commandPool;
    if pool_id == 0 {
        return Ok(());
    }
    let Some(pool) = objects.get_command_pool(pool_id) else {
        return Ok(());
    };
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyCommandPool else {
        return Err(());
    };
    pool.release_children(objects);
    unsafe {
        vn_replace_vkDestroyCommandPool_args_handle(args, objects);
        destroy_fn(args.device, args.commandPool, ptr::null());
    }
    dev.untrack_object(pool_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_COMMAND_POOL, pool_id);
    Ok(())
}

pub fn dispatch_allocate_command_buffers(
    objects: &ObjectTable,
    args: &mut Cmd_vkAllocateCommandBuffers,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let alloc_info = unsafe { &*args.pAllocateInfo };
    let Some(pool) = objects.get_command_pool(alloc_info.commandPool) else {
        return Err(());
    };
    let count = alloc_info.commandBufferCount as usize;
    let mut guest_ids = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    for i in 0..count {
        let gid = unsafe { *args.pCommandBuffers.add(i) as usize as u64 };
        if !seen.insert(gid) || !objects.reserve_check(gid) {
            return Err(());
        }
        guest_ids.push(gid);
    }
    let Some(alloc_fn) = dev.proc_table.AllocateCommandBuffers else {
        return Err(());
    };
    unsafe { vn_replace_vkAllocateCommandBuffers_args_handle(args, objects) };
    let mut host_handles: Vec<VkCommandBuffer> = vec![ptr::null_mut(); count];
    args.ret = unsafe { alloc_fn(args.device, args.pAllocateInfo, host_handles.as_mut_ptr()) };
    if args.ret != VK_SUCCESS {
        for i in 0..count {
            unsafe { *args.pCommandBuffers.add(i) = ptr::null_mut() };
        }
        return Ok(());
    }
    let mut pool_cbs = pool.cmdbufs.lock().unwrap();
    for i in 0..count {
        if !objects.insert(
            guest_ids[i],
            VK_OBJECT_TYPE_COMMAND_BUFFER,
            host_handles[i] as usize as u64,
            ObjectPayload::CommandBuffer {
                dev_id,
                pool_id: pool.id,
            },
        ) {
            return Err(());
        }
        pool_cbs.insert(guest_ids[i]);
    }
    Ok(())
}

pub fn dispatch_free_command_buffers(
    objects: &ObjectTable,
    args: &mut Cmd_vkFreeCommandBuffers,
) -> Result<(), ()> {
    if args.commandBufferCount != 0 && args.pCommandBuffers.is_null() {
        return Err(());
    }
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(free_fn) = dev.proc_table.FreeCommandBuffers else {
        return Err(());
    };
    let count = args.commandBufferCount as usize;
    let mut to_remove = Vec::with_capacity(count);
    for i in 0..count {
        let cid = unsafe { *args.pCommandBuffers.add(i) as usize as u64 };
        if cid != 0 {
            to_remove.push((cid, objects.get_command_buffer_info(cid)));
        }
    }
    unsafe {
        vn_replace_vkFreeCommandBuffers_args_handle(args, objects);
        free_fn(
            args.device,
            args.commandPool,
            args.commandBufferCount,
            args.pCommandBuffers,
        );
    }
    for (cid, info_opt) in to_remove {
        if let Some((_, pid)) = info_opt {
            if let Some(pool) = objects.get_command_pool(pid) {
                pool.clear_cmdbuf_slabs(cid);
                pool.cmdbufs.lock().unwrap().remove(&cid);
            }
        }
        let _ = objects.remove_typed(VK_OBJECT_TYPE_COMMAND_BUFFER, cid);
    }
    Ok(())
}

pub fn dispatch_get_buffer_memory_requirements(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetBufferMemoryRequirements,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetBufferMemoryRequirements else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetBufferMemoryRequirements_args_handle(args, objects);
        f(args.device, args.buffer, args.pMemoryRequirements);
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryTypeBits);
    }
    Ok(())
}

pub fn dispatch_get_buffer_memory_requirements2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetBufferMemoryRequirements2,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetBufferMemoryRequirements2 else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetBufferMemoryRequirements2_args_handle(args, objects);
        f(args.device, args.pInfo, args.pMemoryRequirements);
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryRequirements.memoryTypeBits);
    }
    Ok(())
}

pub fn dispatch_get_device_buffer_memory_requirements(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetDeviceBufferMemoryRequirements,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetDeviceBufferMemoryRequirements else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetDeviceBufferMemoryRequirements_args_handle(args, objects);
        f(args.device, args.pInfo, args.pMemoryRequirements);
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryRequirements.memoryTypeBits);
    }
    Ok(())
}

pub fn dispatch_bind_image_memory(
    objects: &ObjectTable,
    args: &mut Cmd_vkBindImageMemory,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.BindImageMemory else {
        return Err(());
    };
    let shifted = objects.get_image_shifted_plane0_offset(args.image);
    unsafe {
        vn_replace_vkBindImageMemory_args_handle(args, objects);
        args.ret = f(
            args.device,
            args.image,
            args.memory,
            args.memoryOffset.saturating_add(shifted),
        );
    }
    Ok(())
}

pub fn dispatch_bind_image_memory2(
    objects: &ObjectTable,
    args: &mut Cmd_vkBindImageMemory2,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.BindImageMemory2 else {
        return Err(());
    };
    let count = args.bindInfoCount as usize;
    let shifts: Vec<u64> = if count > 0 && !args.pBindInfos.is_null() {
        (0..count)
            .map(|i| {
                let guest_img = unsafe { (*args.pBindInfos.add(i)).image };
                objects.get_image_shifted_plane0_offset(guest_img)
            })
            .collect()
    } else {
        Vec::new()
    };
    let any_shifted = shifts.iter().any(|&s| s > 0);
    unsafe { vn_replace_vkBindImageMemory2_args_handle(args, objects) };
    if any_shifted {
        let mut infos = unsafe { std::slice::from_raw_parts(args.pBindInfos, count) }.to_vec();
        for (info, shift) in infos.iter_mut().zip(shifts.iter()) {
            info.memoryOffset = info.memoryOffset.saturating_add(*shift);
        }
        args.ret = unsafe { f(args.device, args.bindInfoCount, infos.as_ptr()) };
    } else {
        args.ret = unsafe { f(args.device, args.bindInfoCount, args.pBindInfos) };
    }
    Ok(())
}

pub fn dispatch_get_image_memory_requirements(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetImageMemoryRequirements,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetImageMemoryRequirements else {
        return Err(());
    };
    let shifted_plane0_offset = objects.get_image_shifted_plane0_offset(args.image);
    unsafe {
        vn_replace_vkGetImageMemoryRequirements_args_handle(args, objects);
        f(args.device, args.image, args.pMemoryRequirements);
        nvidia_quirks::adjust_mem_reqs_for_omitted_offset(
            &mut *args.pMemoryRequirements,
            shifted_plane0_offset,
        );
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryTypeBits);
    }
    Ok(())
}

pub fn dispatch_get_image_memory_requirements2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetImageMemoryRequirements2,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetImageMemoryRequirements2 else {
        return Err(());
    };
    let (shifted_plane0_offset, is_redirected) = if !args.pInfo.is_null() {
        let img_id = unsafe { (*args.pInfo).image };
        (
            objects.get_image_shifted_plane0_offset(img_id),
            objects.get_image_nv_optimal_redirect(img_id).is_some(),
        )
    } else {
        (0, false)
    };
    unsafe {
        vn_replace_vkGetImageMemoryRequirements2_args_handle(args, objects);
        f(args.device, args.pInfo, args.pMemoryRequirements);
        nvidia_quirks::adjust_mem_reqs_for_omitted_offset(
            &mut (*args.pMemoryRequirements).memoryRequirements,
            shifted_plane0_offset,
        );
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryRequirements.memoryTypeBits);
        if is_redirected {
            let ded = pnext::find_struct(
                (*args.pMemoryRequirements).pNext,
                VK_STRUCTURE_TYPE_MEMORY_DEDICATED_REQUIREMENTS,
            ) as *mut VkMemoryDedicatedRequirements;
            if !ded.is_null() {
                (*ded).prefersDedicatedAllocation = VK_TRUE;
                (*ded).requiresDedicatedAllocation = VK_TRUE;
            }
        }
    }
    Ok(())
}

pub fn dispatch_get_device_image_memory_requirements(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetDeviceImageMemoryRequirements,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetDeviceImageMemoryRequirements else {
        return Err(());
    };
    let mut is_redirected = false;
    let mut stripped_yuv_orig_usage: Option<(*mut VkImageCreateInfo, VkImageUsageFlags)> = None;
    let _redirect_guard = if !args.pInfo.is_null() && unsafe { !(*args.pInfo).pCreateInfo.is_null() } {
        let ci = unsafe { &mut *((*args.pInfo).pCreateInfo as *mut VkImageCreateInfo) };
        if unsafe {
            nvidia_quirks::should_redirect_linear_color_image(
                dev.physical_device.nv_optimal_linear_redirect(),
                ci,
            )
            .is_some()
        } {
            is_redirected = true;
            Some(unsafe { OptimalRedirectGuard::apply(ci) })
        } else {
            if ci.imageType == VK_IMAGE_TYPE_2D
                && unsafe { nvidia_quirks::image_create_info_is_linear_mod_only(ci) }
            {
                if let Some(stripped) = nvidia_quirks::strip_speculative_linear_yuv_color_usage(
                    dev.physical_device.nv_optimal_linear_redirect(),
                    ci.format,
                    ci.usage,
                ) {
                    let orig = ci.usage;
                    ci.usage = stripped;
                    stripped_yuv_orig_usage = Some((ci as *mut VkImageCreateInfo, orig));
                }
            }
            None
        }
    } else {
        None
    };
    unsafe {
        vn_replace_vkGetDeviceImageMemoryRequirements_args_handle(args, objects);
        f(args.device, args.pInfo, args.pMemoryRequirements);
        dev.physical_device
            .mem_type_spoof_bits(&mut (*args.pMemoryRequirements).memoryRequirements.memoryTypeBits);
        if is_redirected {
            let ded = pnext::find_struct(
                (*args.pMemoryRequirements).pNext,
                VK_STRUCTURE_TYPE_MEMORY_DEDICATED_REQUIREMENTS,
            ) as *mut VkMemoryDedicatedRequirements;
            if !ded.is_null() {
                (*ded).prefersDedicatedAllocation = VK_TRUE;
                (*ded).requiresDedicatedAllocation = VK_TRUE;
            }
        }
    }
    if let Some((ci_ptr, orig)) = stripped_yuv_orig_usage {
        unsafe { (*ci_ptr).usage = orig };
    }
    drop(_redirect_guard);
    Ok(())
}

pub fn dispatch_get_image_subresource_layout(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetImageSubresourceLayout,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    if let Some(meta) = objects.get_image_nv_optimal_redirect(args.image) {
        if !args.pLayout.is_null() {
            unsafe { *args.pLayout = meta.synthesized_layout() };
        }
        return Ok(());
    }
    let Some(f) = dev.proc_table.GetImageSubresourceLayout else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetImageSubresourceLayout_args_handle(args, objects);
        f(args.device, args.image, args.pSubresource, args.pLayout);
    }
    Ok(())
}

pub fn dispatch_get_image_subresource_layout2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetImageSubresourceLayout2,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    if let Some(meta) = objects.get_image_nv_optimal_redirect(args.image) {
        if !args.pLayout.is_null() {
            unsafe { (*args.pLayout).subresourceLayout = meta.synthesized_layout() };
        }
        return Ok(());
    }
    let Some(f) = dev.proc_table.GetImageSubresourceLayout2 else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetImageSubresourceLayout2_args_handle(args, objects);
        f(args.device, args.image, args.pSubresource, args.pLayout);
    }
    Ok(())
}

pub fn dispatch_get_device_image_subresource_layout(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetDeviceImageSubresourceLayout,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    if !args.pInfo.is_null() && unsafe { !(*args.pInfo).pCreateInfo.is_null() } {
        let ci = unsafe { &*(*args.pInfo).pCreateInfo };
        if let Some(meta) = unsafe {
            nvidia_quirks::should_redirect_linear_color_image(
                dev.physical_device.nv_optimal_linear_redirect(),
                ci,
            )
        } {
            if !args.pLayout.is_null() {
                unsafe { (*args.pLayout).subresourceLayout = meta.synthesized_layout() };
            }
            return Ok(());
        }
    }
    let Some(f) = dev.proc_table.GetDeviceImageSubresourceLayout else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetDeviceImageSubresourceLayout_args_handle(args, objects);
        f(args.device, args.pInfo, args.pLayout);
    }
    Ok(())
}

pub fn dispatch_get_image_drm_format_modifier_properties_ext(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetImageDrmFormatModifierPropertiesEXT,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    if objects.get_image_nv_optimal_redirect(args.image).is_some() {
        if !args.pProperties.is_null() {
            unsafe { (*args.pProperties).drmFormatModifier = 0 };
        }
        args.ret = VK_SUCCESS;
        return Ok(());
    }
    let Some(f) = dev.proc_table.GetImageDrmFormatModifierPropertiesEXT else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetImageDrmFormatModifierPropertiesEXT_args_handle(args, objects);
        args.ret = f(args.device, args.image, args.pProperties);
    }
    Ok(())
}

pub fn dispatch_get_video_session_memory_requirements_khr(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetVideoSessionMemoryRequirementsKHR,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetVideoSessionMemoryRequirementsKHR else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetVideoSessionMemoryRequirementsKHR_args_handle(args, objects);
        args.ret = f(
            args.device,
            args.videoSession,
            args.pMemoryRequirementsCount,
            args.pMemoryRequirements,
        );
        if (args.ret == VK_SUCCESS || args.ret == VK_INCOMPLETE)
            && !args.pMemoryRequirements.is_null()
            && !args.pMemoryRequirementsCount.is_null()
        {
            let count = *args.pMemoryRequirementsCount as usize;
            for i in 0..count {
                let req = &mut *args.pMemoryRequirements.add(i);
                dev.physical_device
                    .mem_type_spoof_bits(&mut req.memoryRequirements.memoryTypeBits);
            }
        }
    }
    Ok(())
}

pub fn dispatch_get_descriptor_set_layout_support(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetDescriptorSetLayoutSupport,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.GetDescriptorSetLayoutSupport else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetDescriptorSetLayoutSupport_args_handle(args, objects);
        f(args.device, args.pCreateInfo, args.pSupport);
    }
    Ok(())
}

pub fn dispatch_copy_image_to_image(
    objects: &ObjectTable,
    args: &mut Cmd_vkCopyImageToImage,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.CopyImageToImage else {
        return Err(());
    };
    unsafe {
        vn_replace_vkCopyImageToImage_args_handle(args, objects);
        args.ret = f(args.device, args.pCopyImageToImageInfo);
    }
    Ok(())
}

pub fn dispatch_transition_image_layout(
    objects: &ObjectTable,
    args: &mut Cmd_vkTransitionImageLayout,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.TransitionImageLayout else {
        return Err(());
    };
    unsafe {
        vn_replace_vkTransitionImageLayout_args_handle(args, objects);
        args.ret = f(args.device, args.transitionCount, args.pTransitions);
    }
    Ok(())
}

pub fn dispatch_copy_image_to_memory_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkCopyImageToMemoryMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.CopyImageToMemory else {
        return Err(());
    };
    unsafe { vn_replace_vkCopyImageToMemoryMESA_args_handle(args, objects) };
    let info = unsafe { &*args.pCopyImageToMemoryInfo };
    let region = VkImageToMemoryCopy {
        sType: VK_STRUCTURE_TYPE_IMAGE_TO_MEMORY_COPY,
        pNext: ptr::null(),
        pHostPointer: args.pData,
        memoryRowLength: info.memoryRowLength,
        memoryImageHeight: info.memoryImageHeight,
        imageSubresource: info.imageSubresource,
        imageOffset: info.imageOffset,
        imageExtent: info.imageExtent,
    };
    let local_info = VkCopyImageToMemoryInfo {
        sType: VK_STRUCTURE_TYPE_COPY_IMAGE_TO_MEMORY_INFO,
        pNext: ptr::null(),
        flags: info.flags,
        srcImage: info.srcImage,
        srcImageLayout: info.srcImageLayout,
        regionCount: 1,
        pRegions: &region,
    };
    args.ret = unsafe { f(args.device, &local_info) };
    Ok(())
}

pub fn dispatch_copy_memory_to_image_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkCopyMemoryToImageMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.CopyMemoryToImage else {
        return Err(());
    };
    unsafe { vn_replace_vkCopyMemoryToImageMESA_args_handle(args, objects) };
    let info = unsafe { &*args.pCopyMemoryToImageInfo };
    let mut regions = Vec::with_capacity(info.regionCount as usize);
    for i in 0..info.regionCount as usize {
        let r = unsafe { &*info.pRegions.add(i) };
        regions.push(VkMemoryToImageCopy {
            sType: VK_STRUCTURE_TYPE_MEMORY_TO_IMAGE_COPY,
            pNext: ptr::null(),
            pHostPointer: r.pData,
            memoryRowLength: r.memoryRowLength,
            memoryImageHeight: r.memoryImageHeight,
            imageSubresource: r.imageSubresource,
            imageOffset: r.imageOffset,
            imageExtent: r.imageExtent,
        });
    }
    let local_info = VkCopyMemoryToImageInfo {
        sType: VK_STRUCTURE_TYPE_COPY_MEMORY_TO_IMAGE_INFO,
        pNext: ptr::null(),
        flags: info.flags,
        dstImage: info.dstImage,
        dstImageLayout: info.dstImageLayout,
        regionCount: info.regionCount,
        pRegions: regions.as_ptr(),
    };
    args.ret = unsafe { f(args.device, &local_info) };
    Ok(())
}

pub fn dispatch_write_sampler_descriptor_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkWriteSamplerDescriptorMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.WriteSamplerDescriptorsEXT else {
        return Err(());
    };
    unsafe { vn_replace_vkWriteSamplerDescriptorMESA_args_handle(args, objects) };
    let desc = VkHostAddressRangeEXT {
        address: args.pData,
        size: args.dataSize,
    };
    args.ret = unsafe { f(args.device, 1, args.pSampler, &desc) };
    Ok(())
}

pub fn dispatch_write_resource_descriptor_mesa(
    objects: &ObjectTable,
    args: &mut Cmd_vkWriteResourceDescriptorMESA,
) -> Result<(), ()> {
    let Some(dev) = objects.get_device(args.device as usize as u64) else {
        return Err(());
    };
    let Some(f) = dev.proc_table.WriteResourceDescriptorsEXT else {
        return Err(());
    };
    unsafe { vn_replace_vkWriteResourceDescriptorMESA_args_handle(args, objects) };
    let desc = VkHostAddressRangeEXT {
        address: args.pData,
        size: args.dataSize,
    };
    args.ret = unsafe { f(args.device, 1, args.pResource, &desc) };
    Ok(())
}

fn reserve_pipeline_ids(
    objects: &ObjectTable,
    count: usize,
    p_pipelines: *const VkPipeline,
) -> Option<Vec<u64>> {
    if count > 0 && p_pipelines.is_null() {
        return None;
    }
    let mut guest_ids = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    for i in 0..count {
        let gid = unsafe { *p_pipelines.add(i) };
        if !seen.insert(gid) || !objects.reserve_check(gid) {
            return None;
        }
        guest_ids.push(gid);
    }
    Some(guest_ids)
}

fn finish_create_pipelines(
    objects: &ObjectTable,
    dev: &VenusDevice,
    guest_ids: &[u64],
    ret: VkResult,
    host_handles: &[u64],
    p_pipelines: *mut VkPipeline,
) -> Result<(), ()> {
    let failed = ret < VK_SUCCESS;
    for (i, &gid) in guest_ids.iter().enumerate() {
        let host_handle = if failed {
            if host_handles[i] != 0
                && let Some(destroy_fn) = dev.proc_table.DestroyPipeline
            {
                unsafe { destroy_fn(dev.handle, host_handles[i], ptr::null()) };
            }
            0
        } else {
            host_handles[i]
        };
        if host_handle == 0 {
            unsafe { *p_pipelines.add(i) = 0 };
        }
        // Register VK_NULL_HANDLE tombstones for failed pipelines so later
        // async vkCmdBindPipeline / vkDestroyPipeline never marks the ring fatal.
        if !objects.insert(
            gid,
            VK_OBJECT_TYPE_PIPELINE,
            host_handle,
            ObjectPayload::Simple { dev_id: dev.id },
        ) {
            if host_handle != 0
                && let Some(destroy_fn) = dev.proc_table.DestroyPipeline
            {
                unsafe { destroy_fn(dev.handle, host_handle, ptr::null()) };
            }
            return Err(());
        }
        dev.track_object(gid);
    }
    Ok(())
}

pub fn dispatch_create_graphics_pipelines(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateGraphicsPipelines,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let Some(create_fn) = dev.proc_table.CreateGraphicsPipelines else {
        return Err(());
    };
    let count = args.createInfoCount as usize;
    let Some(guest_ids) = reserve_pipeline_ids(objects, count, args.pPipelines) else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateGraphicsPipelines_args_handle(args, objects) };
    let mut host_handles = vec![0u64; count];
    args.ret = unsafe {
        create_fn(
            args.device,
            args.pipelineCache,
            args.createInfoCount,
            args.pCreateInfos,
            ptr::null(),
            host_handles.as_mut_ptr(),
        )
    };
    finish_create_pipelines(objects, &dev, &guest_ids, args.ret, &host_handles, args.pPipelines)
}

pub fn dispatch_create_compute_pipelines(
    objects: &ObjectTable,
    args: &mut Cmd_vkCreateComputePipelines,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let Some(create_fn) = dev.proc_table.CreateComputePipelines else {
        return Err(());
    };
    let count = args.createInfoCount as usize;
    let Some(guest_ids) = reserve_pipeline_ids(objects, count, args.pPipelines) else {
        return Err(());
    };
    unsafe { vn_replace_vkCreateComputePipelines_args_handle(args, objects) };
    let mut host_handles = vec![0u64; count];
    args.ret = unsafe {
        create_fn(
            args.device,
            args.pipelineCache,
            args.createInfoCount,
            args.pCreateInfos,
            ptr::null(),
            host_handles.as_mut_ptr(),
        )
    };
    finish_create_pipelines(objects, &dev, &guest_ids, args.ret, &host_handles, args.pPipelines)
}

pub fn dispatch_destroy_pipeline(
    objects: &ObjectTable,
    args: &mut Cmd_vkDestroyPipeline,
) -> Result<(), ()> {
    let dev_id = args.device as usize as u64;
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let Some(destroy_fn) = dev.proc_table.DestroyPipeline else {
        return Err(());
    };
    let obj_id = args.pipeline;
    if obj_id == 0 {
        return Ok(());
    }
    let Some(entry) = objects.get_entry(obj_id) else {
        return Ok(());
    };
    if entry.obj_type != VK_OBJECT_TYPE_PIPELINE {
        return Ok(());
    }
    if entry.handle != 0 {
        unsafe {
            vn_replace_vkDestroyPipeline_args_handle(args, objects);
            destroy_fn(args.device, args.pipeline, ptr::null());
        }
    }
    dev.untrack_object(obj_id);
    let _ = objects.remove_typed(VK_OBJECT_TYPE_PIPELINE, obj_id);
    Ok(())
}

pub fn dispatch_cmd_bind_pipeline(
    objects: &ObjectTable,
    args: &mut Cmd_vkCmdBindPipeline,
) -> Result<(), ()> {
    let cb_id = args.commandBuffer as usize as u64;
    let Some((dev_id, _)) = objects.get_command_buffer_info(cb_id) else {
        return Err(());
    };
    let Some(dev) = objects.get_device(dev_id) else {
        return Err(());
    };
    let Some(bind_fn) = dev.proc_table.CmdBindPipeline else {
        return Err(());
    };
    if args.pipeline != 0 {
        let Some(entry) = objects.get_entry(args.pipeline) else {
            return Err(());
        };
        if entry.obj_type != VK_OBJECT_TYPE_PIPELINE {
            return Err(());
        }
        if entry.handle == 0 {
            return Ok(());
        }
    }
    unsafe {
        vn_replace_vkCmdBindPipeline_args_handle(args, objects);
        bind_fn(args.commandBuffer, args.pipelineBindPoint, args.pipeline);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_pool::SharedHostInstance;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

    const MOCK_FENCE_HANDLE: VkFence = 0x1234_5678;

    static CREATE_CALLS: AtomicU32 = AtomicU32::new(0);
    static CREATE_PNEXT_WAS_NULL: AtomicBool = AtomicBool::new(false);
    static CREATE_STYPE: AtomicI32 = AtomicI32::new(0);
    static CREATE_FLAGS: AtomicU32 = AtomicU32::new(u32::MAX);
    static RESET_CALLS: AtomicU32 = AtomicU32::new(0);
    static RESET_COUNT: AtomicU32 = AtomicU32::new(0);
    static RESET_HANDLE: AtomicU64 = AtomicU64::new(0);

    unsafe extern "C" fn mock_create_fence(
        _device: VkDevice,
        p_create_info: *const VkFenceCreateInfo,
        _p_allocator: *const VkAllocationCallbacks,
        p_fence: *mut VkFence,
    ) -> VkResult {
        CREATE_CALLS.fetch_add(1, Ordering::Relaxed);
        let ci = unsafe { &*p_create_info };
        CREATE_STYPE.store(ci.sType, Ordering::Relaxed);
        CREATE_PNEXT_WAS_NULL.store(ci.pNext.is_null(), Ordering::Relaxed);
        CREATE_FLAGS.store(ci.flags, Ordering::Relaxed);
        unsafe { *p_fence = MOCK_FENCE_HANDLE };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_reset_fences(
        _device: VkDevice,
        fence_count: u32,
        p_fences: *const VkFence,
    ) -> VkResult {
        RESET_CALLS.fetch_add(1, Ordering::Relaxed);
        RESET_COUNT.store(fence_count, Ordering::Relaxed);
        if fence_count > 0 && !p_fences.is_null() {
            RESET_HANDLE.store(unsafe { *p_fences }, Ordering::Relaxed);
        }
        VK_SUCCESS
    }

    fn test_device(proc_table: DeviceProcTable) -> VenusDevice {
        let shared_inst = SharedHostInstance::empty_for_test();
        let pd = Arc::new(VenusPhysicalDevice {
            id: 1,
            shared_inst: shared_inst.clone(),
            handle: ptr::null_mut(),
            proc_table: PhysicalDeviceProcTable::default(),
            properties: VkPhysicalDeviceProperties::default(),
            api_version: VK_API_VERSION_1_3,
            extensions: Vec::new(),
            khr_external_memory_fd: false,
            ext_external_memory_dma_buf: false,
            khr_portability_subset: false,
            khr_external_fence_fd: true,
            ext_external_memory_host: false,
            host_ext_memory_budget: false,
            is_nvidia: false,
            memory_properties: VkPhysicalDeviceMemoryProperties::default(),
            mem_type_spoof: false,
            vram_budget: None,
            host_ptr_props: VkPhysicalDeviceExternalMemoryHostPropertiesEXT::default(),
            is_dma_buf_fd_export_supported: false,
            is_opaque_fd_export_supported: false,
            queue_family_properties: Vec::new(),
            devices: Mutex::new(Vec::new()),
        });
        let shared = SharedHostDevice::empty_for_test(proc_table, shared_inst);
        VenusDevice {
            id: 2,
            shared,
            handle: ptr::null_mut(),
            physical_device: pd,
            proc_table,
            queues: Mutex::new(Vec::new()),
            free_syncs: Mutex::new(Vec::new()),
            objects: Mutex::new(HashSet::new()),
            video_obj_slabs: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn scanout_reuses_ring_completion_and_keeps_timed_out_markers_pending() {
        use crate::queue::dispatch_queue_submit;
        use std::time::Instant;

        static MARKERS: AtomicU32 = AtomicU32::new(0);
        static WAIT_RESULT: AtomicI32 = AtomicI32::new(VK_TIMEOUT);
        unsafe extern "C" fn create(
            _: VkDevice,
            _: *const VkFenceCreateInfo,
            _: *const VkAllocationCallbacks,
            out: *mut VkFence,
        ) -> VkResult {
            unsafe { *out = 42 };
            VK_SUCCESS
        }
        unsafe extern "C" fn reset(_: VkDevice, _: u32, _: *const VkFence) -> VkResult {
            VK_SUCCESS
        }
        unsafe extern "C" fn submit(
            _: VkQueue,
            _: u32,
            _: *const VkSubmitInfo,
            fence: VkFence,
        ) -> VkResult {
            if fence != 0 {
                MARKERS.fetch_add(1, Ordering::Relaxed);
            }
            VK_SUCCESS
        }
        unsafe extern "C" fn wait(
            _: VkDevice,
            _: u32,
            _: *const VkFence,
            _: VkBool32,
            _: u64,
        ) -> VkResult {
            let result = WAIT_RESULT.load(Ordering::Relaxed);
            if result == VK_TIMEOUT {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            result
        }
        let dev = Arc::new(test_device(DeviceProcTable {
            CreateFence: Some(create),
            ResetFences: Some(reset),
            QueueSubmit: Some(submit),
            WaitForFences: Some(wait),
            ..Default::default()
        }));
        let channel = FenceChannel::in_memory();
        let queue = VenusQueue::create(
            3,
            dev.clone(),
            0,
            0,
            0,
            1 as VkQueue,
            Arc::new(Mutex::new(())),
            channel.clone(),
        )
        .unwrap();
        dev.queues.lock().unwrap().push(queue.clone());
        let objects = ObjectTable::new();
        assert!(objects.insert(
            1,
            VK_OBJECT_TYPE_QUEUE,
            1,
            ObjectPayload::Queue(queue.clone())
        ));
        let work = || {
            let mut args = Cmd_vkQueueSubmit {
                queue: 1 as VkQueue,
                ..Default::default()
            };
            dispatch_queue_submit(&objects, &mut args).unwrap();
            assert_eq!(args.ret, VK_SUCCESS);
        };

        dev.sync_scanout().unwrap();
        assert_eq!(MARKERS.load(Ordering::Relaxed), 0);
        work();
        assert!(queue.submit_sync(1, 99));
        let generation = queue.enqueue_marker(None).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(
            queue.wait_generation(generation, Instant::now()),
            Err(-libc::ETIMEDOUT)
        );
        assert!(dev.free_syncs.lock().unwrap().is_empty());
        WAIT_RESULT.store(VK_SUCCESS, Ordering::Relaxed);
        dev.sync_scanout().unwrap();
        dev.sync_scanout().unwrap();
        assert_eq!(MARKERS.load(Ordering::Relaxed), 1);

        // A later uncovered submission needs a new marker. A retry must share it.
        work();
        WAIT_RESULT.store(VK_TIMEOUT, Ordering::Relaxed);
        assert_eq!(dev.sync_scanout(), Err(-libc::ETIMEDOUT));
        assert!(dev.free_syncs.lock().unwrap().is_empty());
        WAIT_RESULT.store(VK_SUCCESS, Ordering::Relaxed);
        dev.sync_scanout().unwrap();
        assert_eq!(MARKERS.load(Ordering::Relaxed), 2);
        work();
        WAIT_RESULT.store(VK_ERROR_DEVICE_LOST, Ordering::Relaxed);
        assert_eq!(dev.sync_scanout(), Err(-libc::EIO));
        assert!(dev.free_syncs.lock().unwrap().is_empty());
        dev.queues.lock().unwrap().clear();
        queue.destroy(&objects, &Mutex::new([const { None }; 64]));
        let retired = channel.drain();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].fence_id, 99);
    }

    #[test]
    fn guest_submit_sync_reuses_completed_and_pending_markers_in_fifo_order() {
        use crate::queue::dispatch_queue_submit;

        static MARKERS: AtomicU32 = AtomicU32::new(0);
        static WAIT_RESULT: AtomicI32 = AtomicI32::new(VK_TIMEOUT);
        unsafe extern "C" fn create(
            _: VkDevice,
            _: *const VkFenceCreateInfo,
            _: *const VkAllocationCallbacks,
            out: *mut VkFence,
        ) -> VkResult {
            unsafe { *out = 99 };
            VK_SUCCESS
        }
        unsafe extern "C" fn reset(_: VkDevice, _: u32, _: *const VkFence) -> VkResult {
            VK_SUCCESS
        }
        unsafe extern "C" fn submit(
            _: VkQueue,
            _: u32,
            _: *const VkSubmitInfo,
            fence: VkFence,
        ) -> VkResult {
            if fence != 0 {
                MARKERS.fetch_add(1, Ordering::Relaxed);
            }
            VK_SUCCESS
        }
        unsafe extern "C" fn wait(
            _: VkDevice,
            _: u32,
            _: *const VkFence,
            _: VkBool32,
            _: u64,
        ) -> VkResult {
            let result = WAIT_RESULT.load(Ordering::Relaxed);
            if result == VK_TIMEOUT {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            result
        }
        let dev = Arc::new(test_device(DeviceProcTable {
            CreateFence: Some(create),
            ResetFences: Some(reset),
            QueueSubmit: Some(submit),
            WaitForFences: Some(wait),
            ..Default::default()
        }));
        let channel = FenceChannel::in_memory();
        let queue = VenusQueue::create(
            4,
            dev.clone(),
            0,
            0,
            0,
            1 as VkQueue,
            Arc::new(Mutex::new(())),
            channel.clone(),
        )
        .unwrap();
        dev.queues.lock().unwrap().push(queue.clone());
        let objects = ObjectTable::new();
        assert!(objects.insert(
            1,
            VK_OBJECT_TYPE_QUEUE,
            1,
            ObjectPayload::Queue(queue.clone())
        ));
        let work = || {
            let mut args = Cmd_vkQueueSubmit {
                queue: 1 as VkQueue,
                ..Default::default()
            };
            dispatch_queue_submit(&objects, &mut args).unwrap();
            assert_eq!(args.ret, VK_SUCCESS);
        };

        // Idle queue retires guest fence immediately with zero vkQueueSubmit markers.
        assert!(queue.submit_sync(1, 5));
        assert_eq!(MARKERS.load(Ordering::Relaxed), 0);
        assert_eq!(
            channel.drain().into_iter().map(|r| r.fence_id).collect::<Vec<_>>(),
            vec![5]
        );

        // Two guest fences covering the same submission share one pending marker and retire FIFO.
        work();
        assert!(queue.submit_sync(1, 10));
        assert!(queue.submit_sync(1, 11));
        assert_eq!(MARKERS.load(Ordering::Relaxed), 1);
        assert!(channel.drain().is_empty());

        WAIT_RESULT.store(VK_SUCCESS, Ordering::Relaxed);
        dev.sync_scanout().unwrap();
        assert_eq!(MARKERS.load(Ordering::Relaxed), 1);
        assert_eq!(
            channel.drain().into_iter().map(|r| r.fence_id).collect::<Vec<_>>(),
            vec![10, 11]
        );

        // Another guest fence on the already-completed generation retires immediately without a marker.
        assert!(queue.submit_sync(1, 12));
        assert_eq!(MARKERS.load(Ordering::Relaxed), 1);
        assert_eq!(
            channel.drain().into_iter().map(|r| r.fence_id).collect::<Vec<_>>(),
            vec![12]
        );

        dev.queues.lock().unwrap().clear();
        queue.destroy(&objects, &Mutex::new([const { None }; 64]));
    }

    #[test]
    fn alloc_sync_fence_is_non_exportable_and_reuses_pool() {
        let dev = test_device(DeviceProcTable {
            CreateFence: Some(mock_create_fence),
            ResetFences: Some(mock_reset_fences),
            ..Default::default()
        });
        let first = dev.alloc_sync_fence().expect("first sync fence");
        assert_eq!(first, MOCK_FENCE_HANDLE);
        assert_eq!(CREATE_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(CREATE_STYPE.load(Ordering::Relaxed), VK_STRUCTURE_TYPE_FENCE_CREATE_INFO);
        assert!(CREATE_PNEXT_WAS_NULL.load(Ordering::Relaxed));
        assert_eq!(CREATE_FLAGS.load(Ordering::Relaxed), 0);
        assert_eq!(RESET_CALLS.load(Ordering::Relaxed), 0);

        dev.free_sync_fence(first);
        let reused = dev.alloc_sync_fence().expect("reused sync fence");
        assert_eq!(reused, first);
        assert_eq!(CREATE_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(RESET_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(RESET_COUNT.load(Ordering::Relaxed), 1);
        assert_eq!(RESET_HANDLE.load(Ordering::Relaxed), MOCK_FENCE_HANDLE);
    }
}
