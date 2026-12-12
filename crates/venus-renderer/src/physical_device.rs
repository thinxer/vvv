//! Physical device enumeration, capability caching, memory-type spoofing, and NVIDIA quirks.

use core::ffi::{c_char, c_void};
use std::ffi::CStr;
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::device::VenusDevice;
use crate::device_pool::SharedHostInstance;
use crate::generated::info::{is_vvv_video_extension, vkr_extension_get_spec_version};
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::instance::{api_version_cap_minor, VenusInstance, VKR_MAX_API_VERSION};
use crate::nvidia_quirks;
use crate::object::{ObjectPayload, ObjectTable};
use crate::pnext;
use crate::queue::VenusQueue;
use crate::vram_budget::VramBudget;

pub struct VenusPhysicalDevice {
    pub id: u64,
    pub shared_inst: Arc<SharedHostInstance>,
    pub handle: VkPhysicalDevice,
    pub proc_table: PhysicalDeviceProcTable,
    pub properties: VkPhysicalDeviceProperties,
    pub api_version: u32,
    pub extensions: Vec<VkExtensionProperties>,
    pub khr_external_memory_fd: bool,
    pub ext_external_memory_dma_buf: bool,
    pub khr_portability_subset: bool,
    pub khr_external_fence_fd: bool,
    pub ext_external_memory_host: bool,
    pub host_ext_memory_budget: bool,
    pub is_nvidia: bool,
    pub memory_properties: VkPhysicalDeviceMemoryProperties,
    pub mem_type_spoof: bool,
    pub vram_budget: Option<Arc<VramBudget>>,
    pub host_ptr_props: VkPhysicalDeviceExternalMemoryHostPropertiesEXT,
    pub is_dma_buf_fd_export_supported: bool,
    pub is_opaque_fd_export_supported: bool,
    pub queue_family_properties: Vec<VkQueueFamilyProperties>,
    pub devices: Mutex<Vec<Arc<VenusDevice>>>,
}

unsafe impl Send for VenusPhysicalDevice {}
unsafe impl Sync for VenusPhysicalDevice {}

/// Standard VirtIO-GPU PCI vendor and device IDs presented to guests.
pub const VIRTIO_GPU_VENDOR_ID: u32 = 0x1af4;
pub const VIRTIO_GPU_DEVICE_ID: u32 = 0x1050;

/// Present a consistent VirtIO-GPU identity (`vendorID`, `deviceID`, `driverID`)
/// while preserving host `deviceName` for diagnostics, so guest Mesa Venus and
/// applications do not branch on host GPU vendor/device/driver IDs.
#[inline]
pub fn normalize_virtio_gpu_properties(props: &mut VkPhysicalDeviceProperties) {
    props.vendorID = VIRTIO_GPU_VENDOR_ID;
    props.deviceID = VIRTIO_GPU_DEVICE_ID;
}

/// Normalize `driverID` in chained `VkPhysicalDeviceDriverProperties` and
/// `VkPhysicalDeviceVulkan12Properties` structs to `VK_DRIVER_ID_MESA_VENUS`.
pub unsafe fn normalize_virtio_gpu_driver_id(pnext: *mut c_void) {
    let drv_props = unsafe {
        pnext::find_struct(pnext, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES)
            as *mut VkPhysicalDeviceDriverProperties
    };
    if !drv_props.is_null() {
        unsafe { (*drv_props).driverID = VK_DRIVER_ID_MESA_VENUS };
    }
    let vk12_props = unsafe {
        pnext::find_struct(pnext, VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES)
            as *mut VkPhysicalDeviceVulkan12Properties
    };
    if !vk12_props.is_null() {
        unsafe { (*vk12_props).driverID = VK_DRIVER_ID_MESA_VENUS };
    }
}

impl VenusPhysicalDevice {
    pub fn new(
        id: u64,
        handle: VkPhysicalDevice,
        inst: &VenusInstance,
        vram_budget: Option<Arc<VramBudget>>,
    ) -> Self {
        let vk = unsafe { init_physical_device_proc_table(inst.handle, inst.gipa) };

        let mut properties = VkPhysicalDeviceProperties::default();
        if let Some(f) = vk.GetPhysicalDeviceProperties {
            unsafe { f(handle, &mut properties) };
        }
        let is_nvidia = properties.vendorID == nvidia_quirks::PCI_VENDOR_ID_NVIDIA;
        properties.apiVersion = api_version_cap_minor(properties.apiVersion, VKR_MAX_API_VERSION);
        normalize_virtio_gpu_properties(&mut properties);
        let api_version = properties.apiVersion.min(inst.api_version);

        // Extensions + feature probes
        let mut khr_external_memory_fd = false;
        let mut ext_external_memory_dma_buf = false;
        let mut khr_external_fence_fd = false;
        let mut ext_external_memory_host = false;
        let mut khr_portability_subset = false;
        let mut host_ext_memory_budget = false;
        let mut advertised_exts: Vec<VkExtensionProperties> = Vec::new();

        if let Some(enum_ext) = vk.EnumerateDeviceExtensionProperties {
            let mut count = 0u32;
            if unsafe { enum_ext(handle, ptr::null(), &mut count, ptr::null_mut()) } == VK_SUCCESS {
                let mut raw = vec![VkExtensionProperties::default(); count as usize];
                if unsafe { enum_ext(handle, ptr::null(), &mut count, raw.as_mut_ptr()) } == VK_SUCCESS
                {
                    raw.truncate(count as usize);
                    for mut prop in raw {
                        let name = unsafe { CStr::from_ptr(prop.extensionName.as_ptr()) }
                            .to_str()
                            .unwrap_or("");
                        match name {
                            "VK_KHR_external_memory_fd" => khr_external_memory_fd = true,
                            "VK_EXT_external_memory_dma_buf" => ext_external_memory_dma_buf = true,
                            "VK_KHR_external_fence_fd" => khr_external_fence_fd = true,
                            "VK_EXT_external_memory_host" => ext_external_memory_host = true,
                            "VK_KHR_portability_subset" => khr_portability_subset = true,
                            "VK_EXT_memory_budget" => host_ext_memory_budget = true,
                            _ => {}
                        }
                        let spec = vkr_extension_get_spec_version(name);
                        if spec != 0 {
                            if is_vvv_video_extension(name) && !inst.video_decode_enabled {
                                continue;
                            }
                            if prop.specVersion > spec {
                                prop.specVersion = spec;
                            }
                            advertised_exts.push(prop);
                        }
                    }
                }
            }
        }

        if khr_external_fence_fd {
            if let Some(f) = vk.GetPhysicalDeviceExternalFenceProperties {
                let info = VkPhysicalDeviceExternalFenceInfo {
                    sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_FENCE_INFO,
                    pNext: ptr::null(),
                    handleType: VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT,
                };
                let mut props = VkExternalFenceProperties {
                    sType: VK_STRUCTURE_TYPE_EXTERNAL_FENCE_PROPERTIES,
                    ..Default::default()
                };
                unsafe { f(handle, &info, &mut props) };
                if (props.externalFenceFeatures & VK_EXTERNAL_FENCE_FEATURE_EXPORTABLE_BIT as u32) == 0 {
                    khr_external_fence_fd = false;
                }
            } else {
                khr_external_fence_fd = false;
            }
        }

        if ext_external_memory_host && !khr_external_memory_fd && !ext_external_memory_dma_buf {
            let mut prop = VkExtensionProperties::default();
            let name_bytes = b"VK_KHR_external_memory_fd\0";
            for (i, &b) in name_bytes.iter().enumerate() {
                prop.extensionName[i] = b as c_char;
            }
            prop.specVersion = 0;
            advertised_exts.push(prop);
        }

        // Synthesize VK_EXT_memory_budget when a VRAM cap is configured and the
        // host driver (e.g., NVIDIA GB10) does not advertise it natively.
        if vram_budget.as_ref().is_some_and(|b| b.limit_bytes() > 0) && !host_ext_memory_budget {
            let mut prop = VkExtensionProperties::default();
            let name_bytes = b"VK_EXT_memory_budget\0";
            for (i, &b) in name_bytes.iter().enumerate() {
                prop.extensionName[i] = b as c_char;
            }
            prop.specVersion = 1;
            advertised_exts.push(prop);
        }

        // Memory properties + mem_type_spoof + exportability probes
        let mut memory_properties = VkPhysicalDeviceMemoryProperties::default();
        if let Some(f) = vk.GetPhysicalDeviceMemoryProperties {
            unsafe { f(handle, &mut memory_properties) };
        }
        if let Some(limit) = vram_budget
            .as_ref()
            .map(|b| b.limit_bytes())
            .filter(|&l| l > 0)
        {
            let heap_cnt = (memory_properties.memoryHeapCount as usize)
                .min(VK_MAX_MEMORY_HEAPS as usize);
            for i in 0..heap_cnt {
                if memory_properties.memoryHeaps[i].size > limit {
                    memory_properties.memoryHeaps[i].size = limit;
                }
            }
        }
        let mut mem_type_spoof = false;
        let both = (VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT) as u32;
        if memory_properties.memoryTypeCount > 0
            && (memory_properties.memoryTypes[0].propertyFlags & both) == both
        {
            let cnt = (memory_properties.memoryTypeCount as usize)
                .min((VK_MAX_MEMORY_TYPES as usize) - 1);
            for i in (0..cnt).rev() {
                memory_properties.memoryTypes[i + 1] = memory_properties.memoryTypes[i];
            }
            memory_properties.memoryTypeCount = (cnt + 1) as u32;
            memory_properties.memoryTypes[0].propertyFlags = VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT as u32;
            memory_properties.memoryTypes[1].propertyFlags &= !(VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT as u32);
            mem_type_spoof = true;
        }

        let mut is_dma_buf_fd_export_supported = false;
        let mut is_opaque_fd_export_supported = false;
        if let Some(f) = vk.GetPhysicalDeviceExternalBufferProperties {
            let mut info = VkPhysicalDeviceExternalBufferInfo {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_BUFFER_INFO,
                pNext: ptr::null(),
                flags: 0,
                usage: VK_BUFFER_USAGE_TRANSFER_SRC_BIT as u32,
                handleType: 0,
            };
            if ext_external_memory_dma_buf {
                info.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
                let mut ep = VkExternalBufferProperties {
                    sType: VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES,
                    ..Default::default()
                };
                unsafe { f(handle, &info, &mut ep) };
                is_dma_buf_fd_export_supported = (ep.externalMemoryProperties.externalMemoryFeatures
                    & VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT as u32)
                    != 0
                    && (ep.externalMemoryProperties.exportFromImportedHandleTypes
                        & VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32)
                        != 0;
            }
            if khr_external_memory_fd {
                info.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
                let mut ep = VkExternalBufferProperties {
                    sType: VK_STRUCTURE_TYPE_EXTERNAL_BUFFER_PROPERTIES,
                    ..Default::default()
                };
                unsafe { f(handle, &info, &mut ep) };
                is_opaque_fd_export_supported = (ep.externalMemoryProperties.externalMemoryFeatures
                    & VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT as u32)
                    != 0
                    && (ep.externalMemoryProperties.exportFromImportedHandleTypes
                        & VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT as u32)
                        != 0;
            }
        }

        // ExternalMemoryHostProperties (only needed when VK_EXT_external_memory_host is supported)
        let mut host_ptr_props = VkPhysicalDeviceExternalMemoryHostPropertiesEXT {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_MEMORY_HOST_PROPERTIES_EXT,
            ..Default::default()
        };
        if ext_external_memory_host
            && let Some(f) = vk.GetPhysicalDeviceProperties2
        {
            let mut props2 = VkPhysicalDeviceProperties2 {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                pNext: (&mut host_ptr_props as *mut VkPhysicalDeviceExternalMemoryHostPropertiesEXT)
                    .cast(),
                properties: VkPhysicalDeviceProperties::default(),
            };
            unsafe { f(handle, &mut props2) };
            host_ptr_props.pNext = ptr::null_mut();
        }

        // Queue family properties
        let mut queue_family_properties = Vec::new();
        if let Some(f) = vk.GetPhysicalDeviceQueueFamilyProperties {
            let mut count = 0u32;
            unsafe { f(handle, &mut count, ptr::null_mut()) };
            queue_family_properties.resize(count as usize, VkQueueFamilyProperties::default());
            unsafe { f(handle, &mut count, queue_family_properties.as_mut_ptr()) };
            queue_family_properties.truncate(count as usize);
        }

        Self {
            id,
            shared_inst: inst.shared.clone(),
            handle,
            proc_table: vk,
            properties,
            api_version,
            extensions: advertised_exts,
            khr_external_memory_fd,
            ext_external_memory_dma_buf,
            khr_portability_subset,
            khr_external_fence_fd,
            ext_external_memory_host,
            host_ext_memory_budget,
            is_nvidia,
            memory_properties,
            mem_type_spoof,
            vram_budget,
            host_ptr_props,
            is_dma_buf_fd_export_supported,
            is_opaque_fd_export_supported,
            queue_family_properties,
            devices: Mutex::new(Vec::new()),
        }
    }

    #[inline]
    pub fn nv_optimal_linear_redirect(&self) -> bool {
        self.is_nvidia && self.is_opaque_fd_export_supported
    }

    #[inline]
    pub fn mem_type_spoof_bits(&self, bits: &mut u32) {
        if self.mem_type_spoof {
            *bits = (*bits << 1) | 1u32;
        }
    }

    pub fn add_device(&self, dev: Arc<VenusDevice>) {
        self.devices.lock().unwrap().push(dev);
    }

    pub fn remove_device(&self, dev_id: u64) {
        self.devices.lock().unwrap().retain(|d| d.id != dev_id);
    }

    pub fn destroy(
        &self,
        objects: &ObjectTable,
        sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    ) {
        let devs: Vec<Arc<VenusDevice>> = self.devices.lock().unwrap().drain(..).collect();
        for dev in devs {
            dev.destroy(objects, sync_queues);
        }
        let _ = objects.remove_typed(VK_OBJECT_TYPE_PHYSICAL_DEVICE, self.id);
    }
}

pub fn dispatch_enumerate_physical_devices(
    objects: &ObjectTable,
    slot: &Mutex<Option<Arc<VenusInstance>>>,
    vram_budget: &Option<Arc<VramBudget>>,
    args: &mut Cmd_vkEnumeratePhysicalDevices,
) -> Result<(), ()> {
    let inst_id = args.instance as usize as u64;
    let inst = {
        let g = slot.lock().unwrap();
        let Some(cur) = g.as_ref() else {
            return Err(());
        };
        if cur.id != inst_id {
            return Err(());
        }
        cur.clone()
    };

    args.ret = inst.enumerate_physical_devices();
    if args.ret != VK_SUCCESS {
        return Ok(());
    }

    let handles = inst.shared.phys_handles.lock().unwrap();
    let total = handles.len() as u32;
    let count_ref = unsafe { &mut *args.pPhysicalDeviceCount };
    if args.pPhysicalDevices.is_null() {
        *count_ref = total;
        args.ret = VK_SUCCESS;
        return Ok(());
    }

    let count = if total > *count_ref {
        args.ret = VK_INCOMPLETE;
        *count_ref
    } else {
        *count_ref = total;
        args.ret = VK_SUCCESS;
        total
    };

    let mut pds = inst.phys_devs.lock().unwrap();
    let mut created_indices: Vec<usize> = Vec::new();
    for i in 0..count as usize {
        let guest_id = unsafe { *args.pPhysicalDevices.add(i) as usize as u64 };
        if let Some(existing) = &pds[i] {
            if existing.id != guest_id {
                return Err(());
            }
            continue;
        }
        if !objects.reserve_check(guest_id) {
            for idx in created_indices {
                if let Some(pd) = pds[idx].take() {
                    let _ = objects.remove_typed(VK_OBJECT_TYPE_PHYSICAL_DEVICE, pd.id);
                }
            }
            return Err(());
        }
        let pd = Arc::new(VenusPhysicalDevice::new(
            guest_id,
            handles[i],
            &inst,
            vram_budget.clone(),
        ));
        if !objects.insert(
            guest_id,
            VK_OBJECT_TYPE_PHYSICAL_DEVICE,
            handles[i] as usize as u64,
            ObjectPayload::PhysicalDevice(pd.clone()),
        ) {
            for idx in created_indices {
                if let Some(old_pd) = pds[idx].take() {
                    let _ = objects.remove_typed(VK_OBJECT_TYPE_PHYSICAL_DEVICE, old_pd.id);
                }
            }
            return Err(());
        }
        pds[i] = Some(pd);
        created_indices.push(i);
    }
    Ok(())
}

pub fn dispatch_enumerate_physical_device_groups(
    objects: &ObjectTable,
    slot: &Mutex<Option<Arc<VenusInstance>>>,
    args: &mut Cmd_vkEnumeratePhysicalDeviceGroups,
) -> Result<(), ()> {
    let inst_id = args.instance as usize as u64;
    let inst = {
        let g = slot.lock().unwrap();
        let Some(cur) = g.as_ref() else {
            return Err(());
        };
        if cur.id != inst_id {
            return Err(());
        }
        cur.clone()
    };

    args.ret = inst.enumerate_physical_devices();
    if args.ret != VK_SUCCESS {
        return Ok(());
    }
    let Some(enum_groups) = inst.proc_table.EnumeratePhysicalDeviceGroups else {
        return Err(());
    };

    let count_ref = unsafe { &mut *args.pPhysicalDeviceGroupCount };
    let orig_props = args.pPhysicalDeviceGroupProperties;
    let mut host_props = if !orig_props.is_null() {
        vec![
            VkPhysicalDeviceGroupProperties {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_GROUP_PROPERTIES,
                ..Default::default()
            };
            *count_ref as usize
        ]
    } else {
        Vec::new()
    };

    unsafe { vn_replace_vkEnumeratePhysicalDeviceGroups_args_handle(args, objects) };
    let props_ptr = if host_props.is_empty() {
        ptr::null_mut()
    } else {
        host_props.as_mut_ptr()
    };
    args.ret = unsafe { enum_groups(args.instance, count_ref, props_ptr) };
    args.pPhysicalDeviceGroupProperties = orig_props;
    if args.ret != VK_SUCCESS || orig_props.is_null() {
        return Ok(());
    }

    for i in 0..(*count_ref as usize) {
        let hp = &host_props[i];
        let out = unsafe { &mut *orig_props.add(i) };
        out.physicalDeviceCount = hp.physicalDeviceCount;
        out.subsetAllocation = hp.subsetAllocation;
        for j in 0..(hp.physicalDeviceCount as usize).min(VK_MAX_DEVICE_GROUP_SIZE as usize) {
            let Some(pd_id) = inst.lookup_physical_device_id(hp.physicalDevices[j]) else {
                args.ret = VK_ERROR_INITIALIZATION_FAILED;
                return Ok(());
            };
            out.physicalDevices[j] = pd_id as usize as VkPhysicalDevice;
        }
    }
    Ok(())
}

pub fn dispatch_enumerate_device_extension_properties(
    objects: &ObjectTable,
    args: &mut Cmd_vkEnumerateDeviceExtensionProperties,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    if !args.pLayerName.is_null() {
        return Err(());
    }
    let count_ref = unsafe { &mut *args.pPropertyCount };
    let total = pd.extensions.len() as u32;
    if args.pProperties.is_null() {
        *count_ref = total;
        args.ret = VK_SUCCESS;
        return Ok(());
    }
    let count = if total > *count_ref {
        args.ret = VK_INCOMPLETE;
        *count_ref
    } else {
        *count_ref = total;
        args.ret = VK_SUCCESS;
        total
    };
    for i in 0..count as usize {
        unsafe { *args.pProperties.add(i) = pd.extensions[i] };
    }
    Ok(())
}

pub fn dispatch_get_physical_device_properties(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceProperties,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    unsafe { *args.pProperties = pd.properties };
    Ok(())
}

pub fn dispatch_get_physical_device_properties2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceProperties2,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    let Some(f) = pd.proc_table.GetPhysicalDeviceProperties2 else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetPhysicalDeviceProperties2_args_handle(args, objects);
        f(args.physicalDevice, args.pProperties);
        let p = &mut (*args.pProperties).properties;
        p.vendorID = pd.properties.vendorID;
        p.deviceID = pd.properties.deviceID;
        p.apiVersion = pd.properties.apiVersion;
        p.driverVersion = pd.properties.driverVersion;
        normalize_virtio_gpu_driver_id((*args.pProperties).pNext);
    }
    Ok(())
}

pub fn dispatch_get_physical_device_memory_properties(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceMemoryProperties,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    unsafe { *args.pMemoryProperties = pd.memory_properties };
    Ok(())
}

pub fn dispatch_get_physical_device_memory_properties2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceMemoryProperties2,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    unsafe {
        if !(*args.pMemoryProperties).pNext.is_null() {
            let Some(f) = pd.proc_table.GetPhysicalDeviceMemoryProperties2 else {
                return Err(());
            };
            vn_replace_vkGetPhysicalDeviceMemoryProperties2_args_handle(args, objects);
            f(args.physicalDevice, args.pMemoryProperties);
        }
        (*args.pMemoryProperties).memoryProperties = pd.memory_properties;
        if let Some(budget) = pd.vram_budget.as_ref().filter(|b| b.limit_bytes() > 0) {
            let budget_ptr = pnext::find_struct(
                (*args.pMemoryProperties).pNext,
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT,
            ) as *mut VkPhysicalDeviceMemoryBudgetPropertiesEXT;
            if !budget_ptr.is_null() {
                let heap_cnt = (pd.memory_properties.memoryHeapCount as usize)
                    .min(VK_MAX_MEMORY_HEAPS as usize);
                let used = budget.total_used();
                let bp = &mut *budget_ptr;
                for i in 0..heap_cnt {
                    let cap = pd.memory_properties.memoryHeaps[i].size;
                    let effective_budget = if pd.host_ext_memory_budget && bp.heapBudget[i] > 0 {
                        bp.heapBudget[i].min(cap)
                    } else {
                        cap
                    };
                    bp.heapBudget[i] = effective_budget;
                    bp.heapUsage[i] = used.min(effective_budget);
                }
                for i in heap_cnt..(VK_MAX_MEMORY_HEAPS as usize) {
                    bp.heapBudget[i] = 0;
                    bp.heapUsage[i] = 0;
                }
            }
        }
    }
    Ok(())
}

pub fn dispatch_get_physical_device_format_properties(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceFormatProperties,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    let Some(f) = pd.proc_table.GetPhysicalDeviceFormatProperties else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetPhysicalDeviceFormatProperties_args_handle(args, objects);
        f(args.physicalDevice, args.format, args.pFormatProperties);
        nvidia_quirks::promote_linear_color_attachment(
            pd.nv_optimal_linear_redirect(),
            args.format,
            &mut *args.pFormatProperties,
            ptr::null_mut(),
        );
    }
    Ok(())
}

pub fn dispatch_get_physical_device_format_properties2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceFormatProperties2,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    let Some(f) = pd.proc_table.GetPhysicalDeviceFormatProperties2 else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetPhysicalDeviceFormatProperties2_args_handle(args, objects);
        f(args.physicalDevice, args.format, args.pFormatProperties);
        let fp2 = &mut *args.pFormatProperties;
        nvidia_quirks::promote_linear_color_attachment(
            pd.nv_optimal_linear_redirect(),
            args.format,
            &mut fp2.formatProperties,
            fp2.pNext,
        );
    }
    Ok(())
}

pub fn dispatch_get_physical_device_image_format_properties(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceImageFormatProperties,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    let Some(f) = pd.proc_table.GetPhysicalDeviceImageFormatProperties else {
        return Err(());
    };
    let redirect = pd.nv_optimal_linear_redirect()
        && args.r#type == VK_IMAGE_TYPE_2D
        && args.tiling == VK_IMAGE_TILING_LINEAR
        && (args.usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) != 0
        && (args.flags & VK_IMAGE_CREATE_DISJOINT_BIT as u32) == 0
        && nvidia_quirks::linear_redirect_format_bpp(args.format).is_some();
    let query_tiling = if redirect {
        VK_IMAGE_TILING_OPTIMAL
    } else {
        args.tiling
    };
    let query_usage = if !redirect
        && args.r#type == VK_IMAGE_TYPE_2D
        && args.tiling == VK_IMAGE_TILING_LINEAR
    {
        nvidia_quirks::strip_speculative_linear_yuv_color_usage(
            pd.nv_optimal_linear_redirect(),
            args.format,
            args.usage,
        )
        .unwrap_or(args.usage)
    } else {
        args.usage
    };
    unsafe {
        vn_replace_vkGetPhysicalDeviceImageFormatProperties_args_handle(args, objects);
        args.ret = f(
            args.physicalDevice,
            args.format,
            args.r#type,
            query_tiling,
            query_usage,
            args.flags,
            args.pImageFormatProperties,
        );
        if redirect && args.ret == VK_SUCCESS && !args.pImageFormatProperties.is_null() {
            (*args.pImageFormatProperties).sampleCounts &= VK_SAMPLE_COUNT_1_BIT as u32;
        }
    }
    Ok(())
}

pub fn dispatch_get_physical_device_image_format_properties2(
    objects: &ObjectTable,
    args: &mut Cmd_vkGetPhysicalDeviceImageFormatProperties2,
) -> Result<(), ()> {
    let Some(pd) = objects.get_physical_device(args.physicalDevice as usize as u64) else {
        return Err(());
    };
    let Some(f) = pd.proc_table.GetPhysicalDeviceImageFormatProperties2 else {
        return Err(());
    };
    unsafe {
        vn_replace_vkGetPhysicalDeviceImageFormatProperties2_args_handle(args, objects);
        let redirect = pd.nv_optimal_linear_redirect()
            && !args.pImageFormatInfo.is_null()
            && (*args.pImageFormatInfo).r#type == VK_IMAGE_TYPE_2D
            && ((*args.pImageFormatInfo).usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) != 0
            && ((*args.pImageFormatInfo).flags & VK_IMAGE_CREATE_DISJOINT_BIT as u32) == 0
            && nvidia_quirks::linear_redirect_format_bpp((*args.pImageFormatInfo).format).is_some()
            && nvidia_quirks::image_format_info_is_linear_mod(&*args.pImageFormatInfo);
        if !redirect {
            let stripped_usage = if !args.pImageFormatInfo.is_null()
                && (*args.pImageFormatInfo).r#type == VK_IMAGE_TYPE_2D
                && nvidia_quirks::image_format_info_is_linear_mod(&*args.pImageFormatInfo)
            {
                nvidia_quirks::strip_speculative_linear_yuv_color_usage(
                    pd.nv_optimal_linear_redirect(),
                    (*args.pImageFormatInfo).format,
                    (*args.pImageFormatInfo).usage,
                )
            } else {
                None
            };
            if let Some(usage) = stripped_usage {
                let info = &mut *(args.pImageFormatInfo as *mut VkPhysicalDeviceImageFormatInfo2);
                let orig_usage = info.usage;
                info.usage = usage;
                args.ret = f(args.physicalDevice, info, args.pImageFormatProperties);
                info.usage = orig_usage;
            } else {
                args.ret = f(
                    args.physicalDevice,
                    args.pImageFormatInfo,
                    args.pImageFormatProperties,
                );
            }
            return Ok(());
        }

        let info = &mut *(args.pImageFormatInfo as *mut VkPhysicalDeviceImageFormatInfo2);
        let orig_tiling = info.tiling;
        info.tiling = VK_IMAGE_TILING_OPTIMAL;

        // Unlink VkPhysicalDeviceImageDrmFormatModifierInfoEXT when switching to OPTIMAL.
        let prev_mod = pnext::find_prev_struct(
            (info as *mut VkPhysicalDeviceImageFormatInfo2).cast(),
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_DRM_FORMAT_MODIFIER_INFO_EXT,
        );
        let mod_ptr = if !prev_mod.is_null() {
            let p = pnext::pnext_get_next(prev_mod);
            let next_after = (*(p as *const VkBaseInStructure)).pNext;
            pnext::pnext_set_next(prev_mod, next_after.cast());
            p
        } else {
            ptr::null()
        };

        // Translate external handle type DMA_BUF_BIT_EXT -> OPAQUE_FD_BIT for OPTIMAL query.
        let ext_info = pnext::find_struct(
            info.pNext,
            VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
        ) as *mut VkPhysicalDeviceExternalImageFormatInfo;
        let mut orig_handle_type: VkExternalMemoryHandleTypeFlagBits = 0;
        let mut rewrote_dmabuf = false;
        if !ext_info.is_null()
            && (*ext_info).handleType == VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT
        {
            orig_handle_type = (*ext_info).handleType;
            (*ext_info).handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
            rewrote_dmabuf = true;
        }

        args.ret = f(args.physicalDevice, info, args.pImageFormatProperties);

        // Restore input structures.
        if rewrote_dmabuf {
            (*ext_info).handleType = orig_handle_type;
        }
        if !prev_mod.is_null() {
            pnext::pnext_set_next(prev_mod, mod_ptr);
        }
        info.tiling = orig_tiling;

        if args.ret == VK_SUCCESS && !args.pImageFormatProperties.is_null() {
            (*args.pImageFormatProperties)
                .imageFormatProperties
                .sampleCounts &= VK_SAMPLE_COUNT_1_BIT as u32;
            if rewrote_dmabuf {
                let ext_props = pnext::find_struct(
                    (*args.pImageFormatProperties).pNext,
                    VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES,
                ) as *mut VkExternalImageFormatProperties;
                if !ext_props.is_null() {
                    let ep = &mut (*ext_props).externalMemoryProperties;
                    ep.externalMemoryFeatures |=
                        VK_EXTERNAL_MEMORY_FEATURE_DEDICATED_ONLY_BIT as u32;
                    if (ep.exportFromImportedHandleTypes
                        & VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT as u32)
                        != 0
                    {
                        ep.exportFromImportedHandleTypes |=
                            VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32;
                    }
                    if (ep.compatibleHandleTypes
                        & VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT as u32)
                        != 0
                    {
                        ep.compatibleHandleTypes |=
                            VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT as u32;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_gpu_identity_normalizes_ids_and_preserves_device_name() {
        let mut props = VkPhysicalDeviceProperties {
            vendorID: 0x10de,
            deviceID: 0x2e12,
            ..Default::default()
        };
        let name = b"NVIDIA GB10\0";
        for (dst, &src) in props.deviceName.iter_mut().zip(name.iter()) {
            *dst = src as c_char;
        }
        normalize_virtio_gpu_properties(&mut props);
        assert_eq!(props.vendorID, VIRTIO_GPU_VENDOR_ID);
        assert_eq!(props.deviceID, VIRTIO_GPU_DEVICE_ID);
        assert_eq!(
            &props.deviceName[..name.len()],
            &name.map(|b| b as c_char)[..]
        );

        let mut vk12 = VkPhysicalDeviceVulkan12Properties {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES,
            pNext: ptr::null_mut(),
            driverID: 4, // VK_DRIVER_ID_NVIDIA_PROPRIETARY
            ..Default::default()
        };
        let mut drv = VkPhysicalDeviceDriverProperties {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES,
            pNext: (&mut vk12 as *mut VkPhysicalDeviceVulkan12Properties).cast(),
            driverID: 4,
            ..Default::default()
        };
        unsafe {
            normalize_virtio_gpu_driver_id(
                (&mut drv as *mut VkPhysicalDeviceDriverProperties).cast(),
            );
        }
        assert_eq!(drv.driverID, VK_DRIVER_ID_MESA_VENUS);
        assert_eq!(vk12.driverID, VK_DRIVER_ID_MESA_VENUS);
    }

    #[test]
    fn memory_properties2_reports_capped_vram_budget() {
        unsafe extern "C" fn mock_get_mem_props2(
            _pd: VkPhysicalDevice,
            _props: *mut VkPhysicalDeviceMemoryProperties2,
        ) {
        }

        let budget = VramBudget::create(256 * 1024 * 1024).unwrap();
        let _resv = budget.try_reserve(64 * 1024 * 1024).unwrap();

        let mut mem_props = VkPhysicalDeviceMemoryProperties::default();
        mem_props.memoryHeapCount = 1;
        mem_props.memoryHeaps[0].size = 256 * 1024 * 1024;
        mem_props.memoryHeaps[0].flags = VK_MEMORY_HEAP_DEVICE_LOCAL_BIT as u32;

        let mut proc_table = PhysicalDeviceProcTable::default();
        proc_table.GetPhysicalDeviceMemoryProperties2 = Some(mock_get_mem_props2);

        let pd = Arc::new(VenusPhysicalDevice {
            id: 42,
            shared_inst: SharedHostInstance::empty_for_test(),
            handle: 0x1234usize as VkPhysicalDevice,
            proc_table,
            properties: VkPhysicalDeviceProperties::default(),
            api_version: VK_API_VERSION_1_3,
            extensions: Vec::new(),
            khr_external_memory_fd: false,
            ext_external_memory_dma_buf: false,
            khr_portability_subset: false,
            khr_external_fence_fd: false,
            ext_external_memory_host: false,
            host_ext_memory_budget: false,
            is_nvidia: true,
            memory_properties: mem_props,
            mem_type_spoof: false,
            vram_budget: Some(budget.clone()),
            host_ptr_props: VkPhysicalDeviceExternalMemoryHostPropertiesEXT::default(),
            is_dma_buf_fd_export_supported: false,
            is_opaque_fd_export_supported: false,
            queue_family_properties: Vec::new(),
            devices: Mutex::new(Vec::new()),
        });

        let objects = ObjectTable::new();
        assert!(objects.insert(
            42,
            VK_OBJECT_TYPE_PHYSICAL_DEVICE,
            0x1234,
            ObjectPayload::PhysicalDevice(pd),
        ));

        let mut budget_props = VkPhysicalDeviceMemoryBudgetPropertiesEXT {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT,
            pNext: ptr::null_mut(),
            ..Default::default()
        };
        let mut props2 = VkPhysicalDeviceMemoryProperties2 {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2,
            pNext: (&mut budget_props as *mut VkPhysicalDeviceMemoryBudgetPropertiesEXT).cast(),
            memoryProperties: VkPhysicalDeviceMemoryProperties::default(),
        };
        let mut args = Cmd_vkGetPhysicalDeviceMemoryProperties2 {
            physicalDevice: 42usize as VkPhysicalDevice,
            pMemoryProperties: &mut props2,
        };
        assert!(dispatch_get_physical_device_memory_properties2(&objects, &mut args).is_ok());
        assert_eq!(props2.memoryProperties.memoryHeaps[0].size, 256 * 1024 * 1024);
        assert_eq!(budget_props.heapBudget[0], 256 * 1024 * 1024);
        assert_eq!(budget_props.heapUsage[0], 64 * 1024 * 1024);
    }
}
