//! Vulkan instance lifecycle and global/instance queries.

use core::ffi::{c_char, CStr};
use std::sync::{Arc, Mutex};

use crate::device_pool::{HostDevicePool, SharedHostInstance};
use crate::generated::info::{is_vvv_video_extension, vkr_extension_get_spec_version};
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::object::{ObjectPayload, ObjectTable};
use crate::physical_device::VenusPhysicalDevice;
use crate::queue::VenusQueue;
use crate::vulkan::VulkanLibrary;

pub const VKR_MAX_API_VERSION: u32 = VK_API_VERSION_1_4;
pub const VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME: &CStr = c"VK_VVV_venus_video_decode";
pub const VK_VVV_VENUS_VIDEO_DECODE_SPEC_VERSION: u32 = 1;
pub const VK_VVV_VENUS_VIDEO_ENCODE_SPEC_VERSION: u32 = 1;
pub const VK_VVV_VENUS_VIDEO_ENCODE_EXTENSION_NAME: &CStr = c"VK_VVV_venus_video_encode";

#[inline]
pub fn api_version_cap_minor(version: u32, cap: u32) -> u32 {
    if VK_API_VERSION_MAJOR(version) == VK_API_VERSION_MAJOR(cap)
        && VK_API_VERSION_MINOR(version) > VK_API_VERSION_MINOR(cap)
    {
        cap - VK_API_VERSION_PATCH(cap) + VK_API_VERSION_PATCH(version)
    } else {
        version
    }
}

pub struct VenusInstance {
    pub id: u64,
    pub shared: Arc<SharedHostInstance>,
    pub handle: VkInstance,
    pub api_version: u32,
    pub video_decode_enabled: bool,
    pub video_encode_enabled: bool,
    pub gipa: PFN_vkGetInstanceProcAddr,
    pub proc_table: InstanceProcTable,
    pub phys_devs: Mutex<Vec<Option<Arc<VenusPhysicalDevice>>>>,
}

unsafe impl Send for VenusInstance {}
unsafe impl Sync for VenusInstance {}

impl VenusInstance {
    /// Apply the protocol opt-ins to the renderer/driver extension intersection.
    pub(crate) fn allows_extension(&self, name: &str) -> bool {
        if !is_vvv_video_extension(name) {
            return true;
        }
        if name.starts_with("VK_KHR_video_encode_") {
            self.video_encode_enabled
        } else if name.starts_with("VK_KHR_video_decode_") {
            self.video_decode_enabled
        } else {
            self.video_decode_enabled || self.video_encode_enabled
        }
    }

    pub fn enumerate_physical_devices(&self) -> VkResult {
        let ret = self.shared.enumerate_physical_devices();
        if ret != VK_SUCCESS {
            return ret;
        }
        let count = self.shared.phys_handles.lock().unwrap().len();
        let mut pds_g = self.phys_devs.lock().unwrap();
        if pds_g.is_empty() {
            *pds_g = vec![None; count];
        }
        VK_SUCCESS
    }

    pub fn lookup_physical_device_id(&self, handle: VkPhysicalDevice) -> Option<u64> {
        let handles_g = self.shared.phys_handles.lock().unwrap();
        let pds_g = self.phys_devs.lock().unwrap();
        for (i, &h) in handles_g.iter().enumerate() {
            if h == handle {
                return pds_g.get(i).and_then(|o| o.as_ref()).map(|pd| pd.id);
            }
        }
        None
    }

    pub fn destroy(
        &self,
        objects: &ObjectTable,
        sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    ) {
        let pds: Vec<Arc<VenusPhysicalDevice>> = {
            let mut g = self.phys_devs.lock().unwrap();
            g.drain(..).flatten().collect()
        };
        for pd in pds {
            pd.destroy(objects, sync_queues);
        }
        let _ = objects.remove_typed(VK_OBJECT_TYPE_INSTANCE, self.id);
    }
}

pub fn dispatch_enumerate_instance_version(
    vulkan: &VulkanLibrary,
    args: &mut Cmd_vkEnumerateInstanceVersion,
) {
    let mut version = 0u32;
    if let Some(f) = vulkan.global_procs.EnumerateInstanceVersion {
        args.ret = unsafe { f(&mut version) };
    } else {
        args.ret = VK_ERROR_INITIALIZATION_FAILED;
    }
    if args.ret == VK_SUCCESS {
        version = api_version_cap_minor(version, VKR_MAX_API_VERSION);
    }
    unsafe { *args.pApiVersion = version };
}

pub fn dispatch_enumerate_instance_extension_properties(
    args: &mut Cmd_vkEnumerateInstanceExtensionProperties,
) {
    let names = [
        c"VK_EXT_command_serialization",
        c"VK_MESA_venus_protocol",
        VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME,
        VK_VVV_VENUS_VIDEO_ENCODE_EXTENSION_NAME,
    ];
    let count_ref = unsafe { &mut *args.pPropertyCount };
    if args.pProperties.is_null() {
        *count_ref = names.len() as u32;
        args.ret = VK_SUCCESS;
        return;
    }
    let count = (*count_ref as usize).min(names.len());
    for (i, c_name) in names.iter().take(count).enumerate() {
        let mut prop = VkExtensionProperties::default();
        let bytes = c_name.to_bytes_with_nul();
        for (j, &b) in bytes.iter().enumerate() {
            prop.extensionName[j] = b as c_char;
        }
        prop.specVersion = if *c_name == VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME {
            VK_VVV_VENUS_VIDEO_DECODE_SPEC_VERSION
        } else if *c_name == VK_VVV_VENUS_VIDEO_ENCODE_EXTENSION_NAME {
            VK_VVV_VENUS_VIDEO_ENCODE_SPEC_VERSION
        } else {
            let name_str = c_name.to_str().unwrap_or("");
            vkr_extension_get_spec_version(name_str)
        };
        unsafe { *args.pProperties.add(i) = prop };
    }
    *count_ref = count as u32;
    args.ret = if count == names.len() {
        VK_SUCCESS
    } else {
        VK_INCOMPLETE
    };
}

pub fn dispatch_create_instance(
    vulkan: &VulkanLibrary,
    pool: &HostDevicePool,
    objects: &ObjectTable,
    sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    slot: &Mutex<Option<Arc<VenusInstance>>>,
    args: &mut Cmd_vkCreateInstance,
) -> Result<(), ()> {
    if slot.lock().unwrap().is_some() {
        return Err(());
    }
    let orig_ci = unsafe { &*args.pCreateInfo };
    if orig_ci.enabledLayerCount != 0 {
        args.ret = VK_ERROR_LAYER_NOT_PRESENT;
        return Ok(());
    }
    let mut video_decode_enabled = false;
    let mut video_encode_enabled = false;
    if orig_ci.enabledExtensionCount != 0 {
        if orig_ci.ppEnabledExtensionNames.is_null() {
            args.ret = VK_ERROR_EXTENSION_NOT_PRESENT;
            return Ok(());
        }
        for i in 0..orig_ci.enabledExtensionCount as usize {
            let ext_ptr = unsafe { *orig_ci.ppEnabledExtensionNames.add(i) };
            if ext_ptr.is_null() {
                args.ret = VK_ERROR_EXTENSION_NOT_PRESENT;
                return Ok(());
            }
            let ext_cstr = unsafe { CStr::from_ptr(ext_ptr) };
            if ext_cstr == VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME {
                video_decode_enabled = true;
            } else if ext_cstr == VK_VVV_VENUS_VIDEO_ENCODE_EXTENSION_NAME {
                video_encode_enabled = true;
            } else {
                args.ret = VK_ERROR_EXTENSION_NOT_PRESENT;
                return Ok(());
            }
        }
    }

    let mut requested_api_version = VK_API_VERSION_1_1;
    if !orig_ci.pApplicationInfo.is_null() {
        let app_info = unsafe { *orig_ci.pApplicationInfo };
        if app_info.apiVersion >= VK_API_VERSION_1_1 {
            requested_api_version = app_info.apiVersion;
        }
    }

    let guest_id = unsafe { *args.pInstance as usize as u64 };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    let shared = match pool.get_or_create_instance(vulkan, orig_ci, requested_api_version) {
        Ok(s) => {
            args.ret = VK_SUCCESS;
            s
        }
        Err(ret) => {
            args.ret = ret;
            return Ok(());
        }
    };

    let inst = Arc::new(VenusInstance {
        id: guest_id,
        handle: shared.handle,
        api_version: requested_api_version,
        video_decode_enabled,
        video_encode_enabled,
        gipa: shared.gipa,
        proc_table: shared.proc_table,
        shared,
        phys_devs: Mutex::new(Vec::new()),
    });

    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_INSTANCE,
        inst.handle as usize as u64,
        ObjectPayload::Instance(inst.clone()),
    ) {
        inst.destroy(objects, sync_queues);
        return Err(());
    }
    *slot.lock().unwrap() = Some(inst);
    Ok(())
}

pub fn dispatch_destroy_instance(
    objects: &ObjectTable,
    sync_queues: &Mutex<[Option<Arc<VenusQueue>>; 64]>,
    slot: &Mutex<Option<Arc<VenusInstance>>>,
    args: &Cmd_vkDestroyInstance,
) {
    let inst_id = args.instance as usize as u64;
    if inst_id == 0 {
        return;
    }
    let inst = {
        let mut g = slot.lock().unwrap();
        if g.as_ref().is_some_and(|i| i.id == inst_id) {
            g.take()
        } else {
            None
        }
    };
    if let Some(inst) = inst {
        inst.destroy(objects, sync_queues);
    } else if let Some(inst) = objects.get_instance(inst_id) {
        inst.destroy(objects, sync_queues);
    }
}
