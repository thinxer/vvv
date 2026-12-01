//! POSIX fd/mmap/memfd/shm resource helpers for Venus contexts and blobs.

use libc::{c_int, c_void, iovec, MAP_ANONYMOUS, MAP_FAILED, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_NONE, PROT_READ, PROT_WRITE};
use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::Arc;
use vhost_gpu::backend::BlobFdType;

pub const VIRTGPU_DRM_CAPSET_VENUS: u32 = 4;

pub const VIRGL_RENDERER_BLOB_MEM_GUEST: u32 = 1;
pub const VIRGL_RENDERER_BLOB_MEM_HOST3D: u32 = 2;
pub const VIRGL_RENDERER_BLOB_MEM_HOST3D_GUEST: u32 = 3;
pub const VIRGL_RENDERER_BLOB_MEM_GUEST_VRAM: u32 = 4;

pub const VIRGL_RENDERER_BLOB_FLAG_USE_MAPPABLE: u32 = 1 << 0;
pub const VIRGL_RENDERER_BLOB_FLAG_USE_SHAREABLE: u32 = 1 << 1;
pub const VIRGL_RENDERER_BLOB_FLAG_USE_CROSS_DEVICE: u32 = 1 << 2;

pub const VIRGL_RENDERER_MAP_CACHE_MASK: u32 = 0x0f;
pub const VIRGL_RENDERER_MAP_CACHE_NONE: u32 = 0;
pub const VIRGL_RENDERER_MAP_CACHE_CACHED: u32 = 1;
pub const VIRGL_RENDERER_MAP_CACHE_UNCACHED: u32 = 2;
pub const VIRGL_RENDERER_MAP_CACHE_WC: u32 = 3;

#[inline]
pub fn page_size() -> usize {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 { ps as usize } else { 4096 }
}

#[inline]
pub fn align_up(val: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (val + align - 1) & !(align - 1)
}

#[inline]
pub fn align_up_u64(val: u64, align: u64) -> u64 {
    debug_assert!(align.is_power_of_two());
    (val + align - 1) & !(align - 1)
}

pub fn dup_cloexec(fd: RawFd) -> Result<OwnedFd, i32> {
    if fd < 0 {
        return Err(-libc::EINVAL);
    }
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new_fd < 0 {
        return Err(-last_errno());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(new_fd) })
}

pub fn create_memfd_sealed(name: &CStr, size: usize) -> Result<OwnedFd, i32> {
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(-last_errno());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) } != 0 {
        return Err(-last_errno());
    }
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(-last_errno());
    }
    Ok(owned)
}

#[inline]
fn last_errno() -> i32 {
    unsafe { *libc::__errno_location() }
}

enum MappedBacking {
    Mmap { ptr: *mut u8, len: usize },
    Heap { ptr: *mut u8, len: usize, cap: usize },
}

/// Shared memory mapping owned by a context resource / ring / encoder stream.
pub struct MappedMemory {
    backing: MappedBacking,
}

// SAFETY: Writes/reads use guest-synchronized atomic / command-stream subranges.
unsafe impl Send for MappedMemory {}
unsafe impl Sync for MappedMemory {}

impl MappedMemory {
    pub fn map_fd(fd: RawFd, len: usize) -> Result<Self, i32> {
        if len == 0 {
            return Err(-libc::EINVAL);
        }
        let ptr = unsafe { libc::mmap(ptr::null_mut(), len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) };
        if ptr == MAP_FAILED {
            return Err(-last_errno());
        }
        Ok(Self {
            backing: MappedBacking::Mmap {
                ptr: ptr.cast::<u8>(),
                len,
            },
        })
    }

    pub fn from_zeroed_vec(len: usize) -> Result<Self, i32> {
        if len == 0 {
            return Err(-libc::EINVAL);
        }
        let mut buf = vec![0u8; len];
        let ptr = buf.as_mut_ptr();
        let cap = buf.capacity();
        std::mem::forget(buf);
        Ok(Self {
            backing: MappedBacking::Heap { ptr, len, cap },
        })
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        match self.backing {
            MappedBacking::Mmap { ptr, .. } | MappedBacking::Heap { ptr, .. } => ptr,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self.backing {
            MappedBacking::Mmap { len, .. } | MappedBacking::Heap { len, .. } => len,
        }
    }
}

impl Drop for MappedMemory {
    fn drop(&mut self) {
        match self.backing {
            MappedBacking::Mmap { ptr, len } => {
                if !ptr.is_null() && len > 0 {
                    unsafe { libc::munmap(ptr.cast::<c_void>(), len) };
                }
            }
            MappedBacking::Heap { ptr, len, cap } => {
                unsafe { drop(Vec::from_raw_parts(ptr, len, cap)) };
            }
        }
    }
}

/// Aligned POSIX shm mapping used for `VK_EXT_external_memory_host` import/export.
pub struct ShmBacking {
    pub fd: OwnedFd,
    pub ptr: *mut u8,
    pub size: usize,
}

unsafe impl Send for ShmBacking {}
unsafe impl Sync for ShmBacking {}

impl ShmBacking {
    pub fn create(existing_fd: Option<RawFd>, size: u64, alignment: u64) -> Option<Self> {
        let align = alignment.max(page_size() as u64);
        if !align.is_power_of_two() {
            return None;
        }
        let aligned_size = align_up_u64(size.max(1), align) as usize;
        if let Some(fd) = existing_fd {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_size < 0 || (st.st_size as u64) < aligned_size as u64 {
                return None;
            }
        }
        let fd = match existing_fd {
            Some(raw) => dup_cloexec(raw).ok()?,
            None => create_memfd_sealed(c"vkr-host-mem", aligned_size).ok()?,
        };
        let ptr = map_aligned(fd.as_raw_fd(), aligned_size, align as usize)?;
        Some(Self {
            fd,
            ptr,
            size: aligned_size,
        })
    }
}

impl Drop for ShmBacking {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            unsafe { libc::munmap(self.ptr.cast::<c_void>(), self.size) };
        }
    }
}

fn map_aligned(fd: RawFd, size: usize, alignment: usize) -> Option<*mut u8> {
    let ps = page_size();
    if alignment <= ps {
        let ptr = unsafe { libc::mmap(ptr::null_mut(), size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) };
        return if ptr == MAP_FAILED { None } else { Some(ptr.cast()) };
    }
    let window_size = size.checked_add(alignment)?;
    let window = unsafe { libc::mmap(ptr::null_mut(), window_size, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) };
    if window == MAP_FAILED {
        return None;
    }
    let w_addr = window as usize;
    let aligned_addr = align_up(w_addr, alignment);
    let ptr = unsafe {
        libc::mmap(
            aligned_addr as *mut c_void,
            size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_FIXED,
            fd,
            0,
        )
    };
    if ptr == MAP_FAILED {
        unsafe { libc::munmap(window, window_size) };
        return None;
    }
    if aligned_addr > w_addr {
        unsafe { libc::munmap(window, aligned_addr - w_addr) };
    }
    let w_end = w_addr + window_size;
    let p_end = aligned_addr + size;
    if p_end < w_end {
        unsafe { libc::munmap(p_end as *mut c_void, w_end - p_end) };
    }
    Some(ptr.cast())
}

pub enum ContextResource {
    Mapped {
        mem: Arc<MappedMemory>,
        fd_type: BlobFdType,
    },
    Fd {
        fd: OwnedFd,
        fd_type: BlobFdType,
        size: u64,
    },
    Empty {
        fd_type: BlobFdType,
        size: u64,
    },
}

impl ContextResource {
    pub fn mapped(&self) -> Option<&Arc<MappedMemory>> {
        match self {
            ContextResource::Mapped { mem, .. } => Some(mem),
            _ => None,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            ContextResource::Mapped { mem, .. } => mem.len() as u64,
            ContextResource::Fd { size, .. } | ContextResource::Empty { size, .. } => *size,
        }
    }

    pub fn fd_and_type(&self) -> Option<(RawFd, BlobFdType)> {
        match self {
            ContextResource::Fd { fd, fd_type, .. } => Some((fd.as_raw_fd(), *fd_type)),
            _ => None,
        }
    }
}

pub struct GlobalResource {
    pub size: u64,
    pub fd_type: Option<BlobFdType>,
    pub fd: Option<OwnedFd>,
    pub map_info: u32,
    pub iovecs: Vec<iovec>,
}

// SAFETY: `iovec` pointers live in guest memory for the lifetime of attachment and are not accessed across threads.
unsafe impl Send for GlobalResource {}

pub fn fd_type_bit(t: BlobFdType) -> u32 {
    match t {
        BlobFdType::Dmabuf => 1 << 0,
        BlobFdType::Opaque => 1 << 1,
        BlobFdType::Shm => 1 << 2,
    }
}

pub fn check_fd_seek_size(fd: RawFd) -> Option<u64> {
    let sz = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
    if sz < 0 { None } else { Some(sz as u64) }
}

pub fn default_mem_type_is_mappable(property_flags: u32) -> Result<u32, i32> {
    use crate::generated::vk_sys::*;
    if (property_flags & VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT as u32) == 0 {
        return Err(-libc::EINVAL);
    }
    let coherent = (property_flags & VK_MEMORY_PROPERTY_HOST_COHERENT_BIT as u32) != 0;
    let cached = (property_flags & VK_MEMORY_PROPERTY_HOST_CACHED_BIT as u32) != 0;
    Ok(if coherent && cached {
        VIRGL_RENDERER_MAP_CACHE_CACHED
    } else {
        VIRGL_RENDERER_MAP_CACHE_WC
    })
}

pub fn raw_iovec_total_size(iovecs: *const iovec, num_iovs: u32) -> usize {
    if iovecs.is_null() || num_iovs == 0 {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(iovecs, num_iovs as usize) };
    slice.iter().fold(0usize, |acc, v| acc.saturating_add(v.iov_len))
}

#[allow(dead_code)]
#[inline]
pub fn close_raw_if_valid(fd: c_int) {
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
}
