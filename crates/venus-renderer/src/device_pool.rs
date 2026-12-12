//! Shared host `VkInstance` and `VkDevice` pooling across Venus contexts.

use core::ffi::c_char;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::ptr;
use std::sync::{Arc, Mutex, Weak};

use crate::generated::info::ExtensionTable;
use crate::generated::vk_sys::*;
use crate::generated::wire_structs::vn_device_create_info_pnext_payload_len;
use crate::instance::VKR_MAX_API_VERSION;
use crate::physical_device::VenusPhysicalDevice;
use crate::vulkan::VulkanLibrary;

pub struct SharedHostInstance {
    pub handle: VkInstance,
    pub api_version: u32,
    pub gipa: PFN_vkGetInstanceProcAddr,
    pub proc_table: InstanceProcTable,
    pub phys_handles: Mutex<Vec<VkPhysicalDevice>>,
}

unsafe impl Send for SharedHostInstance {}
unsafe impl Sync for SharedHostInstance {}

impl SharedHostInstance {
    pub fn enumerate_physical_devices(&self) -> VkResult {
        let mut handles_g = self.phys_handles.lock().unwrap();
        if !handles_g.is_empty() {
            return VK_SUCCESS;
        }
        let Some(enum_pd) = self.proc_table.EnumeratePhysicalDevices else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        let mut count = 0u32;
        let ret = unsafe { enum_pd(self.handle, &mut count, ptr::null_mut()) };
        if ret != VK_SUCCESS {
            return ret;
        }
        let mut handles = vec![ptr::null_mut(); count as usize];
        let ret = unsafe { enum_pd(self.handle, &mut count, handles.as_mut_ptr()) };
        if ret != VK_SUCCESS {
            return ret;
        }
        handles.truncate(count as usize);
        *handles_g = handles;
        VK_SUCCESS
    }

    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Arc<Self> {
        Arc::new(Self {
            handle: ptr::null_mut(),
            api_version: VK_API_VERSION_1_3,
            gipa: None,
            proc_table: InstanceProcTable::default(),
            phys_handles: Mutex::new(Vec::new()),
        })
    }
}

impl Drop for SharedHostInstance {
    fn drop(&mut self) {
        if !self.handle.is_null()
            && let Some(destroy_fn) = self.proc_table.DestroyInstance
        {
            unsafe { destroy_fn(self.handle, ptr::null()) };
        }
    }
}

pub struct SharedHostQueue {
    pub flags: VkDeviceQueueCreateFlags,
    pub family: u32,
    pub index: u32,
    pub handle: VkQueue,
    pub vk_mutex: Arc<Mutex<()>>,
}

unsafe impl Send for SharedHostQueue {}
unsafe impl Sync for SharedHostQueue {}

#[derive(PartialEq, Eq, Clone, Debug)]
pub struct DevicePoolKey {
    pub phys_handle: usize,
    pub flags: u32,
    pub extensions: BTreeSet<String>,
    pub core_features: Vec<u8>,
    pub pnext_features: BTreeMap<i32, Vec<u8>>,
}

pub struct SharedHostDevice {
    pub handle: VkDevice,
    pub proc_table: DeviceProcTable,
    pub queues: Vec<SharedHostQueue>,
    pub queue_counts: BTreeMap<(u32, u32), u32>,
    pub key: Option<DevicePoolKey>,
    _shared_inst: Arc<SharedHostInstance>,
}

unsafe impl Send for SharedHostDevice {}
unsafe impl Sync for SharedHostDevice {}

impl SharedHostDevice {
    pub fn lookup_queue(
        &self,
        flags: VkDeviceQueueCreateFlags,
        family: u32,
        index: u32,
    ) -> Option<&SharedHostQueue> {
        self.queues
            .iter()
            .find(|q| q.flags == flags && q.family == family && q.index == index)
    }

    #[cfg(test)]
    pub(crate) fn empty_for_test(
        proc_table: DeviceProcTable,
        shared_inst: Arc<SharedHostInstance>,
    ) -> Arc<Self> {
        Arc::new(Self {
            handle: ptr::null_mut(),
            proc_table,
            queues: Vec::new(),
            queue_counts: BTreeMap::new(),
            key: None,
            _shared_inst: shared_inst,
        })
    }
}

impl Drop for SharedHostDevice {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            let thresh = crate::stall_threshold_ms();
            let t_wait = (thresh > 0).then(std::time::Instant::now);
            if let Some(wait_idle) = self.proc_table.DeviceWaitIdle {
                unsafe { wait_idle(self.handle) };
            }
            let wait_idle_ms = t_wait.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
            let t_destroy = (thresh > 0).then(std::time::Instant::now);
            if let Some(destroy_dev) = self.proc_table.DestroyDevice {
                unsafe { destroy_dev(self.handle, ptr::null()) };
            }
            if let Some(t_destroy) = t_destroy {
                let destroy_ms = t_destroy.elapsed().as_secs_f64() * 1e3;
                eprintln!(
                    "vvv-stall: [{:.3}s] pool_destroy_device queues={} wait_idle={:.1}ms destroy={:.1}ms",
                    crate::monotonic_secs(),
                    self.queues.len(),
                    wait_idle_ms,
                    destroy_ms,
                );
            }
        }
    }
}

pub struct HostDevicePool {
    enabled: bool,
    instance: Mutex<Option<Weak<SharedHostInstance>>>,
    devices: Mutex<Vec<Weak<SharedHostDevice>>>,
}

impl HostDevicePool {
    pub fn new() -> Self {
        let enabled = std::env::var("VVV_VENUS_SHARE_DEVICE").ok().as_deref() != Some("0");
        Self::with_sharing(enabled)
    }

    pub fn with_sharing(enabled: bool) -> Self {
        Self {
            enabled,
            instance: Mutex::new(None),
            devices: Mutex::new(Vec::new()),
        }
    }

    pub fn get_or_create_instance(
        &self,
        vulkan: &VulkanLibrary,
        orig_ci: &VkInstanceCreateInfo,
        requested_api_version: u32,
    ) -> Result<Arc<SharedHostInstance>, VkResult> {
        let mut guard = self.instance.lock().unwrap();
        let can_pool = self.enabled && orig_ci.flags == 0;
        if can_pool
            && let Some(existing) = guard.as_ref().and_then(Weak::upgrade)
            && existing.api_version >= requested_api_version
        {
            return Ok(existing);
        }

        let Some(enum_ver) = vulkan.global_procs.EnumerateInstanceVersion else {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        };
        let mut host_inst_ver = 0u32;
        let ret = unsafe { enum_ver(&mut host_inst_ver) };
        if ret != VK_SUCCESS {
            return Err(ret);
        }
        if host_inst_ver < VK_API_VERSION_1_1 {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }

        let inst_api_version = if can_pool {
            host_inst_ver
                .min(VKR_MAX_API_VERSION)
                .max(requested_api_version)
        } else {
            requested_api_version
        };

        let mut app_info = if !orig_ci.pApplicationInfo.is_null() {
            unsafe { *orig_ci.pApplicationInfo }
        } else {
            VkApplicationInfo {
                sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
                pNext: ptr::null(),
                pApplicationName: ptr::null(),
                applicationVersion: 0,
                pEngineName: ptr::null(),
                engineVersion: 0,
                apiVersion: inst_api_version,
            }
        };
        app_info.apiVersion = inst_api_version;

        let ci = VkInstanceCreateInfo {
            pApplicationInfo: &app_info,
            enabledLayerCount: 0,
            ppEnabledLayerNames: ptr::null(),
            enabledExtensionCount: 0,
            ppEnabledExtensionNames: ptr::null(),
            ..*orig_ci
        };

        let Some(create_fn) = vulkan.global_procs.CreateInstance else {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        };
        let mut host_handle: VkInstance = ptr::null_mut();
        let ret = unsafe { create_fn(&ci, ptr::null(), &mut host_handle) };
        if ret != VK_SUCCESS {
            return Err(ret);
        }

        let proc_table =
            unsafe { init_instance_proc_table(host_handle, vulkan.get_instance_proc_addr) };
        let shared = Arc::new(SharedHostInstance {
            handle: host_handle,
            api_version: inst_api_version,
            gipa: vulkan.get_instance_proc_addr,
            proc_table,
            phys_handles: Mutex::new(Vec::new()),
        });
        if can_pool {
            *guard = Some(Arc::downgrade(&shared));
        }
        Ok(shared)
    }

    pub fn build_device_key(
        phys_handle: VkPhysicalDevice,
        ci: &VkDeviceCreateInfo,
        ext_ptrs: &[*const c_char],
        qcis: &[VkDeviceQueueCreateInfo],
    ) -> Option<(DevicePoolKey, BTreeMap<(u32, u32), u32>)> {
        if ci.enabledLayerCount != 0 {
            return None;
        }
        let mut extensions = BTreeSet::new();
        for &p in ext_ptrs {
            if p.is_null() {
                return None;
            }
            let s = unsafe { CStr::from_ptr(p) }.to_str().ok()?.to_owned();
            extensions.insert(s);
        }

        let feat_len = std::mem::size_of::<VkPhysicalDeviceFeatures>();
        let mut core_features = vec![0u8; feat_len];
        let mut has_core_features = false;
        if !ci.pEnabledFeatures.is_null() {
            let src = unsafe {
                std::slice::from_raw_parts(ci.pEnabledFeatures.cast::<u8>(), feat_len)
            };
            core_features.copy_from_slice(src);
            has_core_features = true;
        }

        let mut pnext_features = BTreeMap::new();
        let mut cur = ci.pNext.cast::<VkBaseInStructure>();
        while !cur.is_null() {
            let stype = unsafe { (*cur).sType };
            let payload_len = vn_device_create_info_pnext_payload_len(stype)?;
            if stype == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2 {
                if has_core_features {
                    return None;
                }
                let f2 = unsafe { &*(cur.cast::<VkPhysicalDeviceFeatures2>()) };
                let src = unsafe {
                    std::slice::from_raw_parts(
                        (&f2.features as *const VkPhysicalDeviceFeatures).cast::<u8>(),
                        feat_len,
                    )
                };
                core_features.copy_from_slice(src);
                has_core_features = true;
            } else {
                if pnext_features.contains_key(&stype) {
                    return None;
                }
                let payload = unsafe {
                    std::slice::from_raw_parts(cur.cast::<u8>().add(16), payload_len)
                };
                pnext_features.insert(stype, payload.to_vec());
            }
            cur = unsafe { (*cur).pNext };
        }

        let mut req_queues = BTreeMap::new();
        for qci in qcis {
            if !qci.pNext.is_null() {
                return None;
            }
            *req_queues
                .entry((qci.queueFamilyIndex, qci.flags))
                .or_insert(0) += qci.queueCount;
        }

        let key = DevicePoolKey {
            phys_handle: phys_handle as usize,
            flags: ci.flags,
            extensions,
            core_features,
            pnext_features,
        };
        Some((key, req_queues))
    }

    pub fn get_or_create_device(
        &self,
        pd: &VenusPhysicalDevice,
        ci: &VkDeviceCreateInfo,
        ext_ptrs: &[*const c_char],
        qcis: &[VkDeviceQueueCreateInfo],
    ) -> Result<Arc<SharedHostDevice>, VkResult> {
        let Some(create_fn) = pd.proc_table.CreateDevice else {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        };
        let shareable = if self.enabled {
            Self::build_device_key(pd.handle, ci, ext_ptrs, qcis)
        } else {
            None
        };

        let thresh = crate::stall_threshold_ms();
        let t_lock = (thresh > 0).then(std::time::Instant::now);
        let mut guard = self.devices.lock().unwrap();
        let lock_ms = t_lock.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1e3);
        if let Some((ref key, ref req_queues)) = shareable {
            let mut matched = None;
            guard.retain(|w| {
                let Some(dev) = w.upgrade() else {
                    return false;
                };
                if matched.is_none()
                    && dev.key.as_ref() == Some(key)
                    && req_queues
                        .iter()
                        .all(|(k, &cnt)| dev.queue_counts.get(k).copied().unwrap_or(0) >= cnt)
                {
                    matched = Some(dev);
                }
                true
            });
            if let Some(dev) = matched {
                if thresh > 0 && lock_ms >= thresh as f64 {
                    eprintln!(
                        "vvv-stall: [{:.3}s] pool_create_device hit=true lock={:.1}ms",
                        crate::monotonic_secs(),
                        lock_ms,
                    );
                }
                return Ok(dev);
            }
        }

        let t_create = (thresh > 0).then(std::time::Instant::now);
        let mut host_handle: VkDevice = ptr::null_mut();
        let ret = unsafe { create_fn(pd.handle, ci, ptr::null(), &mut host_handle) };
        if ret != VK_SUCCESS {
            return Err(ret);
        }

        let ext_table = ExtensionTable::from_cstrs(ext_ptrs);
        let shared_api_ver = pd.properties.apiVersion.min(pd.shared_inst.api_version);
        let proc_table = unsafe {
            init_device_proc_table(
                host_handle,
                pd.proc_table.GetDeviceProcAddr,
                shared_api_ver,
                &ext_table,
            )
        };

        let mut queues = Vec::new();
        let mut queue_counts = BTreeMap::new();
        for qci in qcis {
            *queue_counts
                .entry((qci.queueFamilyIndex, qci.flags))
                .or_insert(0) += qci.queueCount;
            for j in 0..qci.queueCount {
                let mut q_handle: VkQueue = ptr::null_mut();
                if qci.flags != 0 {
                    let info2 = VkDeviceQueueInfo2 {
                        sType: VK_STRUCTURE_TYPE_DEVICE_QUEUE_INFO_2,
                        pNext: ptr::null(),
                        flags: qci.flags,
                        queueFamilyIndex: qci.queueFamilyIndex,
                        queueIndex: j,
                    };
                    if let Some(f) = proc_table.GetDeviceQueue2 {
                        unsafe { f(host_handle, &info2, &mut q_handle) };
                    }
                } else if let Some(f) = proc_table.GetDeviceQueue {
                    unsafe { f(host_handle, qci.queueFamilyIndex, j, &mut q_handle) };
                }
                queues.push(SharedHostQueue {
                    flags: qci.flags,
                    family: qci.queueFamilyIndex,
                    index: j,
                    handle: q_handle,
                    vk_mutex: Arc::new(Mutex::new(())),
                });
            }
        }

        let shared = Arc::new(SharedHostDevice {
            handle: host_handle,
            proc_table,
            queues,
            queue_counts,
            key: shareable.map(|(k, _)| k),
            _shared_inst: pd.shared_inst.clone(),
        });
        if let Some(t_create) = t_create {
            let create_ms = t_create.elapsed().as_secs_f64() * 1e3;
            eprintln!(
                "vvv-stall: [{:.3}s] pool_create_device hit=false queues={} exts={} lock={:.1}ms create={:.1}ms",
                crate::monotonic_secs(),
                shared.queues.len(),
                ext_ptrs.len(),
                lock_ms,
                create_ms,
            );
        }
        if shared.key.is_some() {
            guard.push(Arc::downgrade(&shared));
        }
        Ok(shared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

    use crate::context::VenusContext;
    use crate::device;
    use crate::generated::wire_commands::*;
    use crate::instance;
    use crate::object::ObjectPayload;
    use crate::physical_device;
    use crate::queue::FenceChannel;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    static CREATE_INSTANCE_CALLS: AtomicU32 = AtomicU32::new(0);
    static DESTROY_INSTANCE_CALLS: AtomicU32 = AtomicU32::new(0);
    static CREATE_DEVICE_CALLS: AtomicU32 = AtomicU32::new(0);
    static DESTROY_DEVICE_CALLS: AtomicU32 = AtomicU32::new(0);
    static DEVICE_WAIT_IDLE_CALLS: AtomicU32 = AtomicU32::new(0);
    static NEXT_DEV_HANDLE: AtomicUsize = AtomicUsize::new(0x3000);
    static FAIL_PIPELINES: AtomicBool = AtomicBool::new(false);
    static PARTIAL_LEAK_HANDLE_ON_FAIL: AtomicBool = AtomicBool::new(false);
    static DESTROY_PIPELINE_CALLS: AtomicU32 = AtomicU32::new(0);
    static CMD_BIND_PIPELINE_CALLS: AtomicU32 = AtomicU32::new(0);
    static PIPELINE_RET: AtomicI32 = AtomicI32::new(VK_ERROR_INITIALIZATION_FAILED);

    fn reset_mock_counters() {
        CREATE_INSTANCE_CALLS.store(0, Ordering::SeqCst);
        DESTROY_INSTANCE_CALLS.store(0, Ordering::SeqCst);
        CREATE_DEVICE_CALLS.store(0, Ordering::SeqCst);
        DESTROY_DEVICE_CALLS.store(0, Ordering::SeqCst);
        DEVICE_WAIT_IDLE_CALLS.store(0, Ordering::SeqCst);
        NEXT_DEV_HANDLE.store(0x3000, Ordering::SeqCst);
        FAIL_PIPELINES.store(false, Ordering::SeqCst);
        PARTIAL_LEAK_HANDLE_ON_FAIL.store(false, Ordering::SeqCst);
        DESTROY_PIPELINE_CALLS.store(0, Ordering::SeqCst);
        CMD_BIND_PIPELINE_CALLS.store(0, Ordering::SeqCst);
        PIPELINE_RET.store(VK_ERROR_INITIALIZATION_FAILED, Ordering::SeqCst);
    }

    const MOCK_INST: usize = 0x1001;
    const MOCK_PHYS: usize = 0x2001;

    unsafe extern "C" fn mock_enum_instance_version(p_ver: *mut u32) -> VkResult {
        unsafe { *p_ver = VK_API_VERSION_1_3 };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_create_instance(
        _ci: *const VkInstanceCreateInfo,
        _alloc: *const VkAllocationCallbacks,
        p_inst: *mut VkInstance,
    ) -> VkResult {
        CREATE_INSTANCE_CALLS.fetch_add(1, Ordering::SeqCst);
        unsafe { *p_inst = MOCK_INST as VkInstance };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_destroy_instance(
        _inst: VkInstance,
        _alloc: *const VkAllocationCallbacks,
    ) {
        DESTROY_INSTANCE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn mock_enum_physical_devices(
        _inst: VkInstance,
        p_count: *mut u32,
        p_devs: *mut VkPhysicalDevice,
    ) -> VkResult {
        if p_devs.is_null() {
            unsafe { *p_count = 1 };
            return VK_SUCCESS;
        }
        unsafe {
            if *p_count == 0 {
                return VK_INCOMPLETE;
            }
            *p_count = 1;
            *p_devs = MOCK_PHYS as VkPhysicalDevice;
        }
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_get_phys_props(
        _pd: VkPhysicalDevice,
        p_props: *mut VkPhysicalDeviceProperties,
    ) {
        let mut props = VkPhysicalDeviceProperties::default();
        props.apiVersion = VK_API_VERSION_1_3;
        props.vendorID = 0x10de;
        props.deviceID = 0x2e12;
        unsafe { *p_props = props };
    }

    unsafe extern "C" fn mock_enum_dev_exts(
        _pd: VkPhysicalDevice,
        _layer: *const c_char,
        p_count: *mut u32,
        p_props: *mut VkExtensionProperties,
    ) -> VkResult {
        let names: [&[u8]; 2] = [
            b"VK_KHR_swapchain\0",
            b"VK_KHR_external_memory_fd\0",
        ];
        if p_props.is_null() {
            unsafe { *p_count = names.len() as u32 };
            return VK_SUCCESS;
        }
        let n = unsafe { (*p_count as usize).min(names.len()) };
        for i in 0..n {
            let mut ep = VkExtensionProperties::default();
            for (j, &b) in names[i].iter().enumerate() {
                ep.extensionName[j] = b as c_char;
            }
            ep.specVersion = 1;
            unsafe { *p_props.add(i) = ep };
        }
        unsafe { *p_count = n as u32 };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_get_phys_queue_props(
        _pd: VkPhysicalDevice,
        p_count: *mut u32,
        p_props: *mut VkQueueFamilyProperties,
    ) {
        if p_props.is_null() {
            unsafe { *p_count = 1 };
            return;
        }
        if unsafe { *p_count } >= 1 {
            unsafe {
                *p_props = VkQueueFamilyProperties {
                    queueFlags: VK_QUEUE_GRAPHICS_BIT as u32 | VK_QUEUE_COMPUTE_BIT as u32,
                    queueCount: 4,
                    timestampValidBits: 64,
                    minImageTransferGranularity: VkExtent3D {
                        width: 1,
                        height: 1,
                        depth: 1,
                    },
                };
                *p_count = 1;
            }
        }
    }

    unsafe extern "C" fn mock_get_phys_mem_props(
        _pd: VkPhysicalDevice,
        p_mem: *mut VkPhysicalDeviceMemoryProperties,
    ) {
        let mut mem = VkPhysicalDeviceMemoryProperties::default();
        mem.memoryHeapCount = 1;
        mem.memoryHeaps[0].size = 1 << 30;
        mem.memoryHeaps[0].flags = VK_MEMORY_HEAP_DEVICE_LOCAL_BIT as u32;
        mem.memoryTypeCount = 1;
        mem.memoryTypes[0].heapIndex = 0;
        mem.memoryTypes[0].propertyFlags = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT as u32;
        unsafe { *p_mem = mem };
    }

    unsafe extern "C" fn mock_get_phys_ext_buf_props(
        _pd: VkPhysicalDevice,
        _info: *const VkPhysicalDeviceExternalBufferInfo,
        p_props: *mut VkExternalBufferProperties,
    ) {
        unsafe {
            *p_props = VkExternalBufferProperties::default();
        }
    }

    unsafe extern "C" fn mock_create_device(
        _pd: VkPhysicalDevice,
        _ci: *const VkDeviceCreateInfo,
        _alloc: *const VkAllocationCallbacks,
        p_dev: *mut VkDevice,
    ) -> VkResult {
        CREATE_DEVICE_CALLS.fetch_add(1, Ordering::SeqCst);
        let h = NEXT_DEV_HANDLE.fetch_add(1, Ordering::SeqCst);
        unsafe { *p_dev = h as VkDevice };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_destroy_device(
        _dev: VkDevice,
        _alloc: *const VkAllocationCallbacks,
    ) {
        DESTROY_DEVICE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn mock_device_wait_idle(_dev: VkDevice) -> VkResult {
        DEVICE_WAIT_IDLE_CALLS.fetch_add(1, Ordering::SeqCst);
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_get_device_queue(
        dev: VkDevice,
        family: u32,
        index: u32,
        p_q: *mut VkQueue,
    ) {
        let h = (dev as usize) ^ ((family as usize + 1) << 16) ^ (index as usize + 1);
        unsafe { *p_q = h as VkQueue };
    }

    unsafe extern "C" fn mock_get_device_queue2(
        dev: VkDevice,
        info: *const VkDeviceQueueInfo2,
        p_q: *mut VkQueue,
    ) {
        let info = unsafe { &*info };
        unsafe { mock_get_device_queue(dev, info.queueFamilyIndex, info.queueIndex, p_q) };
    }

    unsafe extern "C" fn mock_create_fence(
        _dev: VkDevice,
        _ci: *const VkFenceCreateInfo,
        _alloc: *const VkAllocationCallbacks,
        p_fence: *mut VkFence,
    ) -> VkResult {
        unsafe { *p_fence = 0x9999 };
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_reset_fences(
        _dev: VkDevice,
        _count: u32,
        _p_fences: *const VkFence,
    ) -> VkResult {
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_destroy_fence(
        _dev: VkDevice,
        _fence: VkFence,
        _alloc: *const VkAllocationCallbacks,
    ) {
    }

    unsafe extern "C" fn mock_queue_submit(
        _q: VkQueue,
        _count: u32,
        _submits: *const VkSubmitInfo,
        _fence: VkFence,
    ) -> VkResult {
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_wait_for_fences(
        _dev: VkDevice,
        _count: u32,
        _p_fences: *const VkFence,
        _wait_all: VkBool32,
        _timeout: u64,
    ) -> VkResult {
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_create_graphics_pipelines(
        _dev: VkDevice,
        _cache: VkPipelineCache,
        count: u32,
        _infos: *const VkGraphicsPipelineCreateInfo,
        _alloc: *const VkAllocationCallbacks,
        p_pipelines: *mut VkPipeline,
    ) -> VkResult {
        if FAIL_PIPELINES.load(Ordering::SeqCst) {
            for i in 0..count as usize {
                let val = if i == 0 && PARTIAL_LEAK_HANDLE_ON_FAIL.load(Ordering::SeqCst) {
                    0x7777
                } else {
                    0
                };
                unsafe { *p_pipelines.add(i) = val };
            }
            return PIPELINE_RET.load(Ordering::SeqCst);
        }
        for i in 0..count as usize {
            unsafe { *p_pipelines.add(i) = 0x5000 + i as u64 + 1 };
        }
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_create_compute_pipelines(
        _dev: VkDevice,
        _cache: VkPipelineCache,
        count: u32,
        _infos: *const VkComputePipelineCreateInfo,
        _alloc: *const VkAllocationCallbacks,
        p_pipelines: *mut VkPipeline,
    ) -> VkResult {
        if FAIL_PIPELINES.load(Ordering::SeqCst) {
            for i in 0..count as usize {
                unsafe { *p_pipelines.add(i) = 0 };
            }
            return PIPELINE_RET.load(Ordering::SeqCst);
        }
        for i in 0..count as usize {
            unsafe { *p_pipelines.add(i) = 0x6000 + i as u64 + 1 };
        }
        VK_SUCCESS
    }

    unsafe extern "C" fn mock_destroy_pipeline(
        _dev: VkDevice,
        _pipeline: VkPipeline,
        _alloc: *const VkAllocationCallbacks,
    ) {
        DESTROY_PIPELINE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn mock_cmd_bind_pipeline(
        _cb: VkCommandBuffer,
        _bp: VkPipelineBindPoint,
        _pipeline: VkPipeline,
    ) {
        CMD_BIND_PIPELINE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn mock_get_device_proc_addr(
        _dev: VkDevice,
        p_name: *const c_char,
    ) -> *const c_void {
        if p_name.is_null() {
            return ptr::null();
        }
        let name = unsafe { CStr::from_ptr(p_name) }.to_bytes();
        match name {
            b"vkDestroyDevice" => mock_destroy_device as *const () as *const c_void,
            b"vkDeviceWaitIdle" => mock_device_wait_idle as *const () as *const c_void,
            b"vkGetDeviceQueue" => mock_get_device_queue as *const () as *const c_void,
            b"vkGetDeviceQueue2" => mock_get_device_queue2 as *const () as *const c_void,
            b"vkCreateFence" => mock_create_fence as *const () as *const c_void,
            b"vkResetFences" => mock_reset_fences as *const () as *const c_void,
            b"vkDestroyFence" => mock_destroy_fence as *const () as *const c_void,
            b"vkQueueSubmit" => mock_queue_submit as *const () as *const c_void,
            b"vkWaitForFences" => mock_wait_for_fences as *const () as *const c_void,
            b"vkCreateGraphicsPipelines" => {
                mock_create_graphics_pipelines as *const () as *const c_void
            }
            b"vkCreateComputePipelines" => {
                mock_create_compute_pipelines as *const () as *const c_void
            }
            b"vkDestroyPipeline" => mock_destroy_pipeline as *const () as *const c_void,
            b"vkCmdBindPipeline" => mock_cmd_bind_pipeline as *const () as *const c_void,
            _ => ptr::null(),
        }
    }

    unsafe extern "C" fn mock_get_instance_proc_addr(
        inst: VkInstance,
        p_name: *const c_char,
    ) -> *const c_void {
        if p_name.is_null() {
            return ptr::null();
        }
        let name = unsafe { CStr::from_ptr(p_name) }.to_bytes();
        if inst.is_null() {
            return match name {
                b"vkEnumerateInstanceVersion" => {
                    mock_enum_instance_version as *const () as *const c_void
                }
                b"vkCreateInstance" => mock_create_instance as *const () as *const c_void,
                _ => ptr::null(),
            };
        }
        match name {
            b"vkDestroyInstance" => mock_destroy_instance as *const () as *const c_void,
            b"vkEnumeratePhysicalDevices" => {
                mock_enum_physical_devices as *const () as *const c_void
            }
            b"vkGetPhysicalDeviceProperties" => mock_get_phys_props as *const () as *const c_void,
            b"vkEnumerateDeviceExtensionProperties" => {
                mock_enum_dev_exts as *const () as *const c_void
            }
            b"vkGetPhysicalDeviceQueueFamilyProperties" => {
                mock_get_phys_queue_props as *const () as *const c_void
            }
            b"vkGetPhysicalDeviceMemoryProperties" => {
                mock_get_phys_mem_props as *const () as *const c_void
            }
            b"vkGetPhysicalDeviceExternalBufferProperties" => {
                mock_get_phys_ext_buf_props as *const () as *const c_void
            }
            b"vkCreateDevice" => mock_create_device as *const () as *const c_void,
            b"vkGetDeviceProcAddr" => mock_get_device_proc_addr as *const () as *const c_void,
            _ => ptr::null(),
        }
    }

    fn mock_vulkan() -> Arc<VulkanLibrary> {
        Arc::new(unsafe {
            VulkanLibrary::from_get_instance_proc_addr(Some(mock_get_instance_proc_addr))
                .expect("build mock VulkanLibrary")
        })
    }

    fn setup_ctx_with_device(
        ctx_id: u32,
        pool: &Arc<HostDevicePool>,
        exts: &[*const c_char],
        features: Option<&VkPhysicalDeviceFeatures>,
        pnext_ptr: *const c_void,
        queue_count: u32,
    ) -> (Arc<VenusContext>, u64) {
        let ctx = VenusContext::with_pool(
            ctx_id,
            b"pool-test",
            mock_vulkan(),
            pool.clone(),
            FenceChannel::in_memory(),
        );
        let inst_ci = VkInstanceCreateInfo {
            sType: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            ..Default::default()
        };
        let mut inst_id: VkInstance = 10usize as VkInstance;
        let mut inst_args = Cmd_vkCreateInstance {
            pCreateInfo: &inst_ci,
            pAllocator: ptr::null(),
            pInstance: &mut inst_id,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(instance::dispatch_create_instance(
            &ctx.vulkan,
            &ctx.pool,
            &ctx.objects,
            &ctx.sync_queues,
            &ctx.instance,
            &mut inst_args,
        )
        .is_ok());
        assert_eq!(inst_args.ret, VK_SUCCESS);

        let mut pd_id: VkPhysicalDevice = 20usize as VkPhysicalDevice;
        let mut pd_count = 1u32;
        let mut enum_args = Cmd_vkEnumeratePhysicalDevices {
            instance: 10usize as VkInstance,
            pPhysicalDeviceCount: &mut pd_count,
            pPhysicalDevices: &mut pd_id,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(physical_device::dispatch_enumerate_physical_devices(
            &ctx.objects,
            &ctx.instance,
            &ctx.vram_budget,
            &mut enum_args,
        )
        .is_ok());
        assert_eq!(enum_args.ret, VK_SUCCESS);

        let prios = vec![1.0f32; queue_count as usize];
        let qci = VkDeviceQueueCreateInfo {
            sType: VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            pNext: ptr::null(),
            flags: 0,
            queueFamilyIndex: 0,
            queueCount: queue_count,
            pQueuePriorities: prios.as_ptr(),
        };
        let dev_ci = VkDeviceCreateInfo {
            sType: VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            pNext: pnext_ptr,
            flags: 0,
            queueCreateInfoCount: 1,
            pQueueCreateInfos: &qci,
            enabledLayerCount: 0,
            ppEnabledLayerNames: ptr::null(),
            enabledExtensionCount: exts.len() as u32,
            ppEnabledExtensionNames: if exts.is_empty() {
                ptr::null()
            } else {
                exts.as_ptr()
            },
            pEnabledFeatures: features.map_or(ptr::null(), |f| f as *const _),
        };
        let dev_gid = 30u64;
        let mut dev_handle_out: VkDevice = dev_gid as usize as VkDevice;
        let mut dev_args = Cmd_vkCreateDevice {
            physicalDevice: 20usize as VkPhysicalDevice,
            pCreateInfo: &dev_ci,
            pAllocator: ptr::null(),
            pDevice: &mut dev_handle_out,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(device::dispatch_create_device(
            ctx.ctx_id,
            &ctx.pool,
            &ctx.objects,
            &ctx.sync_queues,
            &ctx.fences,
            &mut dev_args,
        )
        .is_ok());
        assert_eq!(dev_args.ret, VK_SUCCESS);
        (ctx, dev_gid)
    }

    #[test]
    fn shared_pool_multiplexes_25_contexts_into_one_instance_and_one_device() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_mock_counters();

        let pool = Arc::new(HostDevicePool::with_sharing(true));
        let mut feats = VkPhysicalDeviceFeatures::default();
        feats.samplerAnisotropy = VK_TRUE;
        let v12 = VkPhysicalDeviceVulkan12Features {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            pNext: ptr::null_mut(),
            timelineSemaphore: VK_TRUE,
            ..Default::default()
        };
        let exts = [c"VK_KHR_swapchain".as_ptr()];

        let mut ctxs = Vec::with_capacity(25);
        for i in 1..=25u32 {
            let qcnt = if i == 1 { 2 } else { 1 };
            let (ctx, _) = setup_ctx_with_device(
                i,
                &pool,
                &exts,
                Some(&feats),
                (&v12 as *const VkPhysicalDeviceVulkan12Features).cast(),
                qcnt,
            );
            ctxs.push(ctx);
        }

        assert_eq!(CREATE_INSTANCE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(DESTROY_DEVICE_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(DESTROY_INSTANCE_CALLS.load(Ordering::SeqCst), 0);

        for ctx in ctxs.drain(..24) {
            ctx.destroy();
            drop(ctx);
        }
        assert_eq!(DESTROY_DEVICE_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(DESTROY_INSTANCE_CALLS.load(Ordering::SeqCst), 0);

        let last = ctxs.pop().unwrap();
        last.destroy();
        drop(last);
        assert_eq!(DEVICE_WAIT_IDLE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(DESTROY_DEVICE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(DESTROY_INSTANCE_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pool_separates_mismatched_features_extensions_pnext_and_disabled_sharing() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_mock_counters();

        let pool = Arc::new(HostDevicePool::with_sharing(true));
        let mut f_a = VkPhysicalDeviceFeatures::default();
        f_a.samplerAnisotropy = VK_TRUE;
        let mut f_b = VkPhysicalDeviceFeatures::default();
        f_b.samplerAnisotropy = VK_FALSE;

        let (c1, _) = setup_ctx_with_device(1, &pool, &[], Some(&f_a), ptr::null(), 1);
        let (c2, _) = setup_ctx_with_device(2, &pool, &[], Some(&f_b), ptr::null(), 1);
        assert_eq!(CREATE_INSTANCE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 2);

        // Extension difference creates another device.
        let exts = [c"VK_KHR_swapchain".as_ptr()];
        let (c3, _) = setup_ctx_with_device(3, &pool, &exts, Some(&f_a), ptr::null(), 1);
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 3);

        // pNext feature difference creates another device.
        let v12 = VkPhysicalDeviceVulkan12Features {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            timelineSemaphore: VK_TRUE,
            ..Default::default()
        };
        let (c4, _) = setup_ctx_with_device(
            4,
            &pool,
            &[],
            Some(&f_a),
            (&v12 as *const VkPhysicalDeviceVulkan12Features).cast(),
            1,
        );
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 4);

        // Requesting more queues than pooled device allocates a new device.
        let (c5, _) = setup_ctx_with_device(5, &pool, &[], Some(&f_a), ptr::null(), 2);
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 5);

        for c in [c1, c2, c3, c4, c5] {
            c.destroy();
        }
        assert_eq!(DESTROY_DEVICE_CALLS.load(Ordering::SeqCst), 5);
        assert_eq!(DESTROY_INSTANCE_CALLS.load(Ordering::SeqCst), 1);

        // Disabled sharing never pools instances or devices.
        reset_mock_counters();
        let disabled_pool = Arc::new(HostDevicePool::with_sharing(false));
        let (d1, _) = setup_ctx_with_device(10, &disabled_pool, &[], Some(&f_a), ptr::null(), 1);
        let (d2, _) = setup_ctx_with_device(11, &disabled_pool, &[], Some(&f_a), ptr::null(), 1);
        assert_eq!(CREATE_INSTANCE_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(CREATE_DEVICE_CALLS.load(Ordering::SeqCst), 2);
        d1.destroy();
        d2.destroy();
        assert_eq!(DESTROY_DEVICE_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(DESTROY_INSTANCE_CALLS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_pipelines_register_tombstones_and_allow_bind_and_destroy() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_mock_counters();

        let pool = Arc::new(HostDevicePool::with_sharing(true));
        let (ctx, dev_id) = setup_ctx_with_device(1, &pool, &[], None, ptr::null(), 1);

        // Insert a fake command buffer owned by `dev_id`.
        let cb_id = 500u64;
        assert!(ctx.objects.insert(
            cb_id,
            VK_OBJECT_TYPE_COMMAND_BUFFER,
            0x8001,
            ObjectPayload::CommandBuffer {
                dev_id,
                pool_id: 400,
            },
        ));

        // 1. Failing graphics + compute pipelines with partial handle leak protection.
        FAIL_PIPELINES.store(true, Ordering::SeqCst);
        PARTIAL_LEAK_HANDLE_ON_FAIL.store(true, Ordering::SeqCst);
        PIPELINE_RET.store(VK_ERROR_INITIALIZATION_FAILED, Ordering::SeqCst);

        let gfx_gid = 601u64;
        let mut gfx_out: VkPipeline = gfx_gid;
        let gfx_ci = VkGraphicsPipelineCreateInfo {
            sType: VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
            ..Default::default()
        };
        let mut gfx_args = Cmd_vkCreateGraphicsPipelines {
            device: dev_id as usize as VkDevice,
            pipelineCache: 0,
            createInfoCount: 1,
            pCreateInfos: &gfx_ci,
            pAllocator: ptr::null(),
            pPipelines: &mut gfx_out,
            ret: VK_SUCCESS,
        };
        assert!(device::dispatch_create_graphics_pipelines(&ctx.objects, &mut gfx_args).is_ok());
        assert_eq!(gfx_args.ret, VK_ERROR_INITIALIZATION_FAILED);
        assert_eq!(gfx_out, 0);
        // Leaked partial host handle must have been destroyed right away.
        assert_eq!(DESTROY_PIPELINE_CALLS.load(Ordering::SeqCst), 1);

        let cmp_gid = 602u64;
        let mut cmp_out: VkPipeline = cmp_gid;
        let cmp_ci = VkComputePipelineCreateInfo {
            sType: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            ..Default::default()
        };
        let mut cmp_args = Cmd_vkCreateComputePipelines {
            device: dev_id as usize as VkDevice,
            pipelineCache: 0,
            createInfoCount: 1,
            pCreateInfos: &cmp_ci,
            pAllocator: ptr::null(),
            pPipelines: &mut cmp_out,
            ret: VK_SUCCESS,
        };
        assert!(device::dispatch_create_compute_pipelines(&ctx.objects, &mut cmp_args).is_ok());
        assert_eq!(cmp_args.ret, VK_ERROR_INITIALIZATION_FAILED);
        assert_eq!(cmp_out, 0);

        // Both failed guest IDs are registered as tombstones (`handle == 0`).
        assert_eq!(ctx.objects.get_entry(gfx_gid).unwrap().handle, 0);
        assert_eq!(ctx.objects.get_entry(cmp_gid).unwrap().handle, 0);

        // Binding & destroying tombstone pipelines must succeed without host calls or fatal flag.
        let mut bind_gfx = Cmd_vkCmdBindPipeline {
            commandBuffer: cb_id as usize as VkCommandBuffer,
            pipelineBindPoint: VK_PIPELINE_BIND_POINT_GRAPHICS,
            pipeline: gfx_gid,
        };
        assert!(device::dispatch_cmd_bind_pipeline(&ctx.objects, &mut bind_gfx).is_ok());
        let mut bind_cmp = Cmd_vkCmdBindPipeline {
            commandBuffer: cb_id as usize as VkCommandBuffer,
            pipelineBindPoint: VK_PIPELINE_BIND_POINT_COMPUTE,
            pipeline: cmp_gid,
        };
        assert!(device::dispatch_cmd_bind_pipeline(&ctx.objects, &mut bind_cmp).is_ok());
        assert_eq!(CMD_BIND_PIPELINE_CALLS.load(Ordering::SeqCst), 0);

        let mut destroy_gfx = Cmd_vkDestroyPipeline {
            device: dev_id as usize as VkDevice,
            pipeline: gfx_gid,
            pAllocator: ptr::null(),
        };
        assert!(device::dispatch_destroy_pipeline(&ctx.objects, &mut destroy_gfx).is_ok());
        let mut destroy_cmp = Cmd_vkDestroyPipeline {
            device: dev_id as usize as VkDevice,
            pipeline: cmp_gid,
            pAllocator: ptr::null(),
        };
        assert!(device::dispatch_destroy_pipeline(&ctx.objects, &mut destroy_cmp).is_ok());
        assert_eq!(DESTROY_PIPELINE_CALLS.load(Ordering::SeqCst), 1);
        assert!(!ctx.get_fatal());

        // 2. Succeeding pipeline DOES forward CmdBindPipeline and DestroyPipeline.
        FAIL_PIPELINES.store(false, Ordering::SeqCst);
        let ok_gid = 603u64;
        let mut ok_out: VkPipeline = ok_gid;
        let mut ok_args = Cmd_vkCreateComputePipelines {
            device: dev_id as usize as VkDevice,
            pipelineCache: 0,
            createInfoCount: 1,
            pCreateInfos: &cmp_ci,
            pAllocator: ptr::null(),
            pPipelines: &mut ok_out,
            ret: VK_ERROR_INITIALIZATION_FAILED,
        };
        assert!(device::dispatch_create_compute_pipelines(&ctx.objects, &mut ok_args).is_ok());
        assert_eq!(ok_args.ret, VK_SUCCESS);

        let mut bind_ok = Cmd_vkCmdBindPipeline {
            commandBuffer: cb_id as usize as VkCommandBuffer,
            pipelineBindPoint: VK_PIPELINE_BIND_POINT_COMPUTE,
            pipeline: ok_gid,
        };
        assert!(device::dispatch_cmd_bind_pipeline(&ctx.objects, &mut bind_ok).is_ok());
        assert_eq!(CMD_BIND_PIPELINE_CALLS.load(Ordering::SeqCst), 1);

        let mut destroy_ok = Cmd_vkDestroyPipeline {
            device: dev_id as usize as VkDevice,
            pipeline: ok_gid,
            pAllocator: ptr::null(),
        };
        assert!(device::dispatch_destroy_pipeline(&ctx.objects, &mut destroy_ok).is_ok());
        assert_eq!(DESTROY_PIPELINE_CALLS.load(Ordering::SeqCst), 2);
        assert!(!ctx.get_fatal());

        let _ = ctx.objects.remove_typed(VK_OBJECT_TYPE_COMMAND_BUFFER, cb_id);
        ctx.destroy();
    }
}
