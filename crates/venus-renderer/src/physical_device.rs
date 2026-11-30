//! Physical device enumeration, capability caching, memory-type spoofing, and NVIDIA quirks.

use core::ffi::c_char;
use std::ffi::CStr;
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::device::VenusDevice;
use crate::generated::info::vkr_extension_get_spec_version;
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::instance::{api_version_cap_minor, VenusInstance, VKR_MAX_API_VERSION};
use crate::nvidia_quirks;
use crate::object::{ObjectPayload, ObjectTable};
use crate::queue::VenusQueue;

pub struct VenusPhysicalDevice {
    pub id: u64,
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
    pub nv_linear_color_attachment: bool,
    pub memory_properties: VkPhysicalDeviceMemoryProperties,
    pub mem_type_spoof: bool,
    pub id_properties: VkPhysicalDeviceIDProperties,
    pub host_ptr_props: VkPhysicalDeviceExternalMemoryHostPropertiesEXT,
    pub is_dma_buf_fd_export_supported: bool,
    pub is_opaque_fd_export_supported: bool,
    pub queue_family_properties: Vec<VkQueueFamilyProperties>,
    pub devices: Mutex<Vec<Arc<VenusDevice>>>,
}

unsafe impl Send for VenusPhysicalDevice {}
unsafe impl Sync for VenusPhysicalDevice {}

impl VenusPhysicalDevice {
    pub fn new(id: u64, handle: VkPhysicalDevice, inst: &VenusInstance) -> Self {
        let vk = unsafe { init_physical_device_proc_table(inst.handle, inst.gipa) };

        let mut properties = VkPhysicalDeviceProperties::default();
        if let Some(f) = vk.GetPhysicalDeviceProperties {
            unsafe { f(handle, &mut properties) };
        }
        let is_nvidia = properties.vendorID == nvidia_quirks::PCI_VENDOR_ID_NVIDIA;
        properties.apiVersion = api_version_cap_minor(properties.apiVersion, VKR_MAX_API_VERSION);
        nvidia_quirks::remap_vendor_id(&mut properties);
        let api_version = properties.apiVersion.min(inst.api_version);

        // Extensions + feature probes
        let mut khr_external_memory_fd = false;
        let mut ext_external_memory_dma_buf = false;
        let mut khr_external_fence_fd = false;
        let mut ext_external_memory_host = false;
        let mut khr_portability_subset = false;
        let mut nv_linear_color_attachment = false;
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
                            "VK_NV_linear_color_attachment" => {
                                nv_linear_color_attachment = true;
                            }
                            "VK_KHR_portability_subset" => khr_portability_subset = true,
                            _ => {}
                        }
                        let spec = vkr_extension_get_spec_version(name);
                        if spec != 0 {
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

        if nv_linear_color_attachment {
            nv_linear_color_attachment = nvidia_quirks::probe_nv_linear_color_attachment(&vk, handle);
        }
        nvidia_quirks::floor_driver_version_for_dmabuf_wsi(
            &mut properties,
            is_nvidia,
            nv_linear_color_attachment,
        );

        if ext_external_memory_host && !khr_external_memory_fd && !ext_external_memory_dma_buf {
            let mut prop = VkExtensionProperties::default();
            let name_bytes = b"VK_KHR_external_memory_fd\0";
            for (i, &b) in name_bytes.iter().enumerate() {
                prop.extensionName[i] = b as c_char;
            }
            prop.specVersion = 0;
            advertised_exts.push(prop);
        }

        // Memory properties + mem_type_spoof + exportability probes
        let mut memory_properties = VkPhysicalDeviceMemoryProperties::default();
        if let Some(f) = vk.GetPhysicalDeviceMemoryProperties {
            unsafe { f(handle, &mut memory_properties) };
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

        // Extra properties (ID + ExternalMemoryHostProperties)
        let mut id_properties = VkPhysicalDeviceIDProperties {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
            ..Default::default()
        };
        let mut host_ptr_props = VkPhysicalDeviceExternalMemoryHostPropertiesEXT {
            sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_MEMORY_HOST_PROPERTIES_EXT,
            ..Default::default()
        };
        if let Some(f) = vk.GetPhysicalDeviceProperties2 {
            let mut props2 = VkPhysicalDeviceProperties2 {
                sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                pNext: (&mut id_properties as *mut VkPhysicalDeviceIDProperties).cast(),
                properties: VkPhysicalDeviceProperties::default(),
            };
            if ext_external_memory_host {
                host_ptr_props.pNext = id_properties.pNext;
                id_properties.pNext =
                    (&mut host_ptr_props as *mut VkPhysicalDeviceExternalMemoryHostPropertiesEXT).cast();
            }
            unsafe { f(handle, &mut props2) };
            id_properties.pNext = ptr::null_mut();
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
            nv_linear_color_attachment,
            memory_properties,
            mem_type_spoof,
            id_properties,
            host_ptr_props,
            is_dma_buf_fd_export_supported,
            is_opaque_fd_export_supported,
            queue_family_properties,
            devices: Mutex::new(Vec::new()),
        }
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

    let handles = inst.phys_handles.lock().unwrap();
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
        let pd = Arc::new(VenusPhysicalDevice::new(guest_id, handles[i], &inst));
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
        p.apiVersion = pd.properties.apiVersion;
        p.driverVersion = pd.properties.driverVersion;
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
            &pd.proc_table,
            pd.handle,
            pd.nv_linear_color_attachment,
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
            &pd.proc_table,
            pd.handle,
            pd.nv_linear_color_attachment,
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
    unsafe {
        vn_replace_vkGetPhysicalDeviceImageFormatProperties_args_handle(args, objects);
        args.ret = f(
            args.physicalDevice,
            args.format,
            args.r#type,
            args.tiling,
            args.usage,
            args.flags,
            args.pImageFormatProperties,
        );
        if args.ret == VK_ERROR_FORMAT_NOT_SUPPORTED
            && pd.nv_linear_color_attachment
            && args.tiling == VK_IMAGE_TILING_LINEAR
            && (args.usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) != 0
            && (args.usage & nvidia_quirks::NV_LINEAR_UNSUPPORTED_USAGE_MASK) != 0
        {
            args.ret = f(
                args.physicalDevice,
                args.format,
                args.r#type,
                args.tiling,
                args.usage & !nvidia_quirks::NV_LINEAR_UNSUPPORTED_USAGE_MASK,
                args.flags,
                args.pImageFormatProperties,
            );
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
        args.ret = f(
            args.physicalDevice,
            args.pImageFormatInfo,
            args.pImageFormatProperties,
        );
        if args.ret == VK_ERROR_FORMAT_NOT_SUPPORTED
            && pd.nv_linear_color_attachment
            && !args.pImageFormatInfo.is_null()
            && nvidia_quirks::image_format_info_is_linear_mod(&*args.pImageFormatInfo)
            && ((*args.pImageFormatInfo).usage & VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT as u32) != 0
            && ((*args.pImageFormatInfo).usage & nvidia_quirks::NV_LINEAR_UNSUPPORTED_USAGE_MASK) != 0
        {
            let info = &mut *(args.pImageFormatInfo as *mut VkPhysicalDeviceImageFormatInfo2);
            let orig_usage = info.usage;
            info.usage &= !nvidia_quirks::NV_LINEAR_UNSUPPORTED_USAGE_MASK;
            args.ret = f(args.physicalDevice, info, args.pImageFormatProperties);
            info.usage = orig_usage;
        }
    }
    Ok(())
}
