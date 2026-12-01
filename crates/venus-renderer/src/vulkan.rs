//! Dynamic loader for `libvulkan.so.1` (zero build-time `libvulkan-dev` dependency).

use libc::{c_char, c_void, dlclose, dlerror, dlopen, dlsym, RTLD_LAZY, RTLD_LOCAL, RTLD_NOW};
use std::ptr;

use crate::generated::vk_sys::{init_global_proc_table, GlobalProcTable, PFN_vkGetInstanceProcAddr};

pub struct VulkanLibrary {
    handle: *mut c_void,
    pub get_instance_proc_addr: PFN_vkGetInstanceProcAddr,
    pub global_procs: GlobalProcTable,
}

// SAFETY: Vulkan entrypoints resolved from libvulkan.so.1 are process-wide thread-safe.
unsafe impl Send for VulkanLibrary {}
unsafe impl Sync for VulkanLibrary {}

impl VulkanLibrary {
    pub fn load() -> Result<Self, i32> {
        let mut handle = unsafe { dlopen(c"libvulkan.so.1".as_ptr(), RTLD_NOW | RTLD_LOCAL) };
        if handle.is_null() {
            handle = unsafe { dlopen(c"libvulkan.so".as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        }
        if handle.is_null() {
            let err = unsafe { dlerror() };
            let msg = if err.is_null() {
                "unknown error"
            } else {
                unsafe { std::ffi::CStr::from_ptr(err) }
                    .to_str()
                    .unwrap_or("non-utf8 error")
            };
            eprintln!("venus-renderer: failed to dlopen libvulkan.so.1: {msg}");
            return Err(-libc::ENODEV);
        }

        unsafe { dlerror() };
        let sym = unsafe { dlsym(handle, c"vkGetInstanceProcAddr".as_ptr()) };
        let err = unsafe { dlerror() };
        if !err.is_null() || sym.is_null() {
            eprintln!("venus-renderer: failed to resolve vkGetInstanceProcAddr");
            unsafe { dlclose(handle) };
            return Err(-libc::ENODEV);
        }

        let get_instance_proc_addr: PFN_vkGetInstanceProcAddr =
            Some(unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn(_, *const c_char) -> _>(sym) });
        let global_procs = unsafe { init_global_proc_table(get_instance_proc_addr) };

        Ok(Self {
            handle,
            get_instance_proc_addr,
            global_procs,
        })
    }

    pub unsafe fn from_get_instance_proc_addr(
        get_instance_proc_addr: PFN_vkGetInstanceProcAddr,
    ) -> Result<Self, i32> {
        if get_instance_proc_addr.is_none() {
            return Err(-libc::EINVAL);
        }
        let global_procs = unsafe { init_global_proc_table(get_instance_proc_addr) };
        Ok(Self {
            handle: ptr::null_mut(),
            get_instance_proc_addr,
            global_procs,
        })
    }
}

impl Drop for VulkanLibrary {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { dlclose(self.handle) };
            self.handle = ptr::null_mut();
        }
    }
}
