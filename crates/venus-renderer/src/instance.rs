//! Vulkan instance lifecycle and global/instance queries.

use core::ffi::{c_char, CStr};
use std::ptr;
use std::sync::{Arc, Mutex};

use crate::generated::info::vkr_extension_get_spec_version;
use crate::generated::vk_sys::*;
use crate::generated::wire_commands::*;
use crate::object::{ObjectPayload, ObjectTable};
use crate::physical_device::VenusPhysicalDevice;
use crate::queue::VenusQueue;
use crate::vulkan::VulkanLibrary;

pub const VKR_MAX_API_VERSION: u32 = VK_API_VERSION_1_4;
pub const VK_VVV_VENUS_VIDEO_DECODE_EXTENSION_NAME: &CStr = c"VK_VVV_venus_video_decode";
pub const VK_VVV_VENUS_VIDEO_DECODE_SPEC_VERSION: u32 = 1;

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
    pub handle: VkInstance,
    pub api_version: u32,
    pub video_decode_enabled: bool,
    pub gipa: PFN_vkGetInstanceProcAddr,
    pub proc_table: InstanceProcTable,
    pub phys_handles: Mutex<Vec<VkPhysicalDevice>>,
    pub phys_devs: Mutex<Vec<Option<Arc<VenusPhysicalDevice>>>>,
}

unsafe impl Send for VenusInstance {}
unsafe impl Sync for VenusInstance {}

impl VenusInstance {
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
        let mut pds_g = self.phys_devs.lock().unwrap();
        *pds_g = vec![None; count as usize];
        VK_SUCCESS
    }

    pub fn lookup_physical_device_id(&self, handle: VkPhysicalDevice) -> Option<u64> {
        let handles_g = self.phys_handles.lock().unwrap();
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
        self.phys_handles.lock().unwrap().clear();
        if let Some(destroy_fn) = self.proc_table.DestroyInstance {
            unsafe { destroy_fn(self.handle, ptr::null()) };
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
            } else {
                args.ret = VK_ERROR_EXTENSION_NOT_PRESENT;
                return Ok(());
            }
        }
    }

    let mut host_inst_ver = 0u32;
    let Some(enum_ver) = vulkan.global_procs.EnumerateInstanceVersion else {
        args.ret = VK_ERROR_INITIALIZATION_FAILED;
        return Ok(());
    };
    args.ret = unsafe { enum_ver(&mut host_inst_ver) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }
    if host_inst_ver < VK_API_VERSION_1_1 {
        args.ret = VK_ERROR_INITIALIZATION_FAILED;
        return Ok(());
    }

    let mut app_info = VkApplicationInfo {
        sType: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        pNext: ptr::null(),
        pApplicationName: ptr::null(),
        applicationVersion: 0,
        pEngineName: ptr::null(),
        engineVersion: 0,
        apiVersion: VK_API_VERSION_1_1,
    };
    if !orig_ci.pApplicationInfo.is_null() {
        app_info = unsafe { *orig_ci.pApplicationInfo };
        if app_info.apiVersion < VK_API_VERSION_1_1 {
            app_info.apiVersion = VK_API_VERSION_1_1;
        }
    }

    let guest_id = unsafe { *args.pInstance as usize as u64 };
    if !objects.reserve_check(guest_id) {
        return Err(());
    }

    let ci = VkInstanceCreateInfo {
        pApplicationInfo: &app_info,
        enabledLayerCount: 0,
        ppEnabledLayerNames: ptr::null(),
        enabledExtensionCount: 0,
        ppEnabledExtensionNames: ptr::null(),
        ..*orig_ci
    };

    let Some(create_fn) = vulkan.global_procs.CreateInstance else {
        args.ret = VK_ERROR_INITIALIZATION_FAILED;
        return Ok(());
    };
    let mut host_handle: VkInstance = ptr::null_mut();
    args.ret = unsafe { create_fn(&ci, ptr::null(), &mut host_handle) };
    if args.ret != VK_SUCCESS {
        return Ok(());
    }

    let proc_table = unsafe { init_instance_proc_table(host_handle, vulkan.get_instance_proc_addr) };
    let inst = Arc::new(VenusInstance {
        id: guest_id,
        handle: host_handle,
        api_version: app_info.apiVersion,
        video_decode_enabled,
        gipa: vulkan.get_instance_proc_addr,
        proc_table,
        phys_handles: Mutex::new(Vec::new()),
        phys_devs: Mutex::new(Vec::new()),
    });

    if !objects.insert(
        guest_id,
        VK_OBJECT_TYPE_INSTANCE,
        host_handle as usize as u64,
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
