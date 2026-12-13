//! Plain-old-data (`Pod`) marker trait and unaligned wire serialization helpers.

use std::mem::{size_of, size_of_val};
use std::ptr;

/// Marker trait for `#[repr(C)]` plain-old-data wire types with no padding bytes
/// and where every bit pattern is valid.
///
/// # Safety
/// Implementors must be `#[repr(C)]` (or primitive integers/arrays thereof), have no
/// uninitialized padding bytes, and accept every bit pattern as a valid value.
pub unsafe trait Pod: Copy {}

unsafe impl Pod for u8 {}
unsafe impl Pod for u16 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}

/// Safely read a `Pod` `#[repr(C)]` struct from raw bytes (unaligned-safe).
pub fn read_pod<T: Pod>(bytes: &[u8]) -> Option<T> {
    if bytes.len() < size_of::<T>() {
        return None;
    }
    Some(unsafe { ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

/// View a `Pod` `#[repr(C)]` value with no uninitialized padding as raw bytes.
pub fn as_pod_bytes<T: Pod>(val: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), size_of_val(val)) }
}

/// Fill an initialized wire value without allocating a temporary buffer.
pub(crate) fn fill_pod<T: Pod>(
    fill: impl FnOnce(&mut [u8]) -> std::io::Result<()>,
) -> std::io::Result<T> {
    // SAFETY: Pod permits zero and every subsequent byte pattern, has no
    // padding, and the slice exclusively borrows the initialized value.
    let mut value: T = unsafe { std::mem::zeroed() };
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(ptr::from_mut(&mut value).cast::<u8>(), size_of::<T>())
    };
    fill(bytes)?;
    Ok(value)
}

/// Copy bytes starting at `offset` from a `Pod` config struct into `dst`, zero-filling past the end.
pub fn read_pod_slice<T: Pod>(val: &T, offset: u32, dst: &mut [u8]) {
    let bytes = as_pod_bytes(val);
    let off = offset as usize;
    for (i, slot) in dst.iter_mut().enumerate() {
        *slot = bytes.get(off + i).copied().unwrap_or(0);
    }
}
