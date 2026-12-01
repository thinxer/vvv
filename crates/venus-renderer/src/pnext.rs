//! Generic Vulkan `pNext` structure chain traversal helpers.

use core::ffi::c_void;
use std::ptr;

use crate::generated::vk_sys::{VkBaseInStructure, VkBaseOutStructure, VkStructureType};

#[inline]
pub unsafe fn pnext_stype(s: *const c_void) -> VkStructureType {
    unsafe { *(s as *const VkStructureType) }
}

#[inline]
pub unsafe fn pnext_get_next(s: *const c_void) -> *const c_void {
    unsafe { (*(s as *const VkBaseInStructure)).pNext as *const c_void }
}

#[inline]
pub unsafe fn pnext_set_next(s: *mut c_void, next: *const c_void) {
    unsafe {
        (*(s as *mut VkBaseOutStructure)).pNext = next as *mut VkBaseOutStructure;
    }
}

pub unsafe fn find_struct(mut s: *const c_void, stype: VkStructureType) -> *mut c_void {
    while !s.is_null() {
        if unsafe { pnext_stype(s) } == stype {
            return s as *mut c_void;
        }
        s = unsafe { pnext_get_next(s) };
    }
    ptr::null_mut()
}

pub unsafe fn find_prev_struct(mut s: *const c_void, stype: VkStructureType) -> *mut c_void {
    if s.is_null() {
        return ptr::null_mut();
    }
    while unsafe { !pnext_get_next(s).is_null() } {
        let next = unsafe { pnext_get_next(s) };
        if unsafe { pnext_stype(next) } == stype {
            return s as *mut c_void;
        }
        s = next;
    }
    ptr::null_mut()
}
