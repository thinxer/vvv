//! Shared Venus renderer backend trait, resource constants, fence channel, and memory backing.

use libc::iovec;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

pub const CAPSET_VENUS: u32 = 4;
pub const VIRGL_RENDERER_FENCE_FLAG_MERGEABLE: u32 = 1 << 0;

pub const BLOB_MEM_GUEST: u32 = 1;
pub const BLOB_MEM_HOST3D: u32 = 2;
pub const BLOB_MEM_HOST3D_GUEST: u32 = 3;

pub const BLOB_FLAG_USE_MAPPABLE: u32 = 1 << 0;
pub const BLOB_FLAG_USE_SHAREABLE: u32 = 1 << 1;
pub const BLOB_FLAG_USE_CROSS_DEVICE: u32 = 1 << 2;

pub const MAP_CACHE_MASK: u32 = 0x0f;
pub const MAP_CACHE_NONE: u32 = 0;
pub const MAP_CACHE_CACHED: u32 = 1;
pub const MAP_CACHE_WC: u32 = 3;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BlobFdType {
    Dmabuf,
    Opaque,
    Shm,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RetiredFence {
    pub ctx_id: u32,
    pub ring_idx: u32,
    pub fence_id: u64,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct CreateBlobArgs {
    pub res_handle: u32,
    pub ctx_id: u32,
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
    pub iovecs: *const iovec,
    pub num_iovs: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

/// Renderer interface covering everything VirtIO-GPU needs from a Venus backend.
pub trait VenusBackend {
    fn fence_fd(&self) -> Option<&OwnedFd>;
    fn take_retired_fences(&mut self) -> Vec<RetiredFence>;
    fn get_capset_info(&self, capset_id: u32) -> (u32, u32);
    fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]);
    fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32>;
    fn ctx_destroy(&mut self, ctx_id: u32);
    fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32);
    fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32);
    fn submit_cmd(&mut self, ctx_id: u32, cmd_words: &[u32], in_fences: &[u64]) -> Result<(), i32>;
    fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32>;
    fn resource_unref(&mut self, res_id: u32);
    fn attach_backing(
        &mut self,
        res_id: u32,
        iovecs: *const iovec,
        num_iovs: u32,
    ) -> Result<(), i32>;
    fn detach_backing(&mut self, res_id: u32);
    fn transfer_write(
        &mut self,
        ctx_id: u32,
        res_id: u32,
        box_: &VirglBox,
        level: u32,
        stride: u32,
        layer_stride: u32,
        offset: u64,
    ) -> Result<(), i32>;
    fn transfer_read(
        &mut self,
        ctx_id: u32,
        res_id: u32,
        box_: &VirglBox,
        level: u32,
        stride: u32,
        layer_stride: u32,
        offset: u64,
    ) -> Result<(), i32>;
    fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32>;
    /// Exact Vulkan allocation size for an exported blob when it cannot be queried via `lseek`
    /// (e.g. dedicated `BlobFdType::Opaque` optimal scanout allocations).
    fn blob_alloc_size(&self, _res_id: u32) -> Option<u64> {
        None
    }
    /// Wait for host GPU work writing to a scanout blob to finish before presenting it
    /// to external consumers that cannot wait via `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (e.g. `Opaque`).
    fn sync_blob(&mut self, _res_id: u32) {}
    fn get_map_info(&self, res_id: u32) -> Result<u32, i32>;
    fn create_context_fence(
        &mut self,
        ctx_id: u32,
        flags: u32,
        ring_idx: u32,
        fence_id: u64,
    ) -> Result<(), i32>;
    fn reset(&mut self);
}

impl VenusBackend for Box<dyn VenusBackend + Send> {
    fn fence_fd(&self) -> Option<&OwnedFd> {
        (**self).fence_fd()
    }

    fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
        (**self).take_retired_fences()
    }

    fn get_capset_info(&self, capset_id: u32) -> (u32, u32) {
        (**self).get_capset_info(capset_id)
    }

    fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]) {
        (**self).fill_caps(capset_id, version, out)
    }

    fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32> {
        (**self).ctx_create(ctx_id, ctx_flags, name)
    }

    fn ctx_destroy(&mut self, ctx_id: u32) {
        (**self).ctx_destroy(ctx_id)
    }

    fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32) {
        (**self).ctx_attach_resource(ctx_id, res_id)
    }

    fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32) {
        (**self).ctx_detach_resource(ctx_id, res_id)
    }

    fn submit_cmd(&mut self, ctx_id: u32, cmd_words: &[u32], in_fences: &[u64]) -> Result<(), i32> {
        (**self).submit_cmd(ctx_id, cmd_words, in_fences)
    }

    fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32> {
        (**self).create_blob(args)
    }

    fn resource_unref(&mut self, res_id: u32) {
        (**self).resource_unref(res_id)
    }

    fn attach_backing(
        &mut self,
        res_id: u32,
        iovecs: *const iovec,
        num_iovs: u32,
    ) -> Result<(), i32> {
        (**self).attach_backing(res_id, iovecs, num_iovs)
    }

    fn detach_backing(&mut self, res_id: u32) {
        (**self).detach_backing(res_id)
    }

    fn transfer_write(
        &mut self,
        ctx_id: u32,
        res_id: u32,
        box_: &VirglBox,
        level: u32,
        stride: u32,
        layer_stride: u32,
        offset: u64,
    ) -> Result<(), i32> {
        (**self).transfer_write(ctx_id, res_id, box_, level, stride, layer_stride, offset)
    }

    fn transfer_read(
        &mut self,
        ctx_id: u32,
        res_id: u32,
        box_: &VirglBox,
        level: u32,
        stride: u32,
        layer_stride: u32,
        offset: u64,
    ) -> Result<(), i32> {
        (**self).transfer_read(ctx_id, res_id, box_, level, stride, layer_stride, offset)
    }

    fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
        (**self).export_blob(res_id)
    }

    fn blob_alloc_size(&self, res_id: u32) -> Option<u64> {
        (**self).blob_alloc_size(res_id)
    }

    fn sync_blob(&mut self, res_id: u32) {
        (**self).sync_blob(res_id)
    }

    fn get_map_info(&self, res_id: u32) -> Result<u32, i32> {
        (**self).get_map_info(res_id)
    }

    fn create_context_fence(
        &mut self,
        ctx_id: u32,
        flags: u32,
        ring_idx: u32,
        fence_id: u64,
    ) -> Result<(), i32> {
        (**self).create_context_fence(ctx_id, flags, ring_idx, fence_id)
    }

    fn reset(&mut self) {
        (**self).reset()
    }
}

pub const PIPE_FENCE_RECORD_SIZE: usize = 24;

pub fn encode_pipe_fence(worker_gen: u64, fence: RetiredFence) -> [u8; PIPE_FENCE_RECORD_SIZE] {
    let mut buf = [0u8; PIPE_FENCE_RECORD_SIZE];
    buf[0..8].copy_from_slice(&worker_gen.to_le_bytes());
    buf[8..12].copy_from_slice(&fence.ctx_id.to_le_bytes());
    buf[12..16].copy_from_slice(&fence.ring_idx.to_le_bytes());
    buf[16..24].copy_from_slice(&fence.fence_id.to_le_bytes());
    buf
}

pub fn decode_pipe_fence(buf: &[u8; PIPE_FENCE_RECORD_SIZE]) -> (u64, RetiredFence) {
    let worker_gen = u64::from_le_bytes(buf[0..8].try_into().unwrap());
    let ctx_id = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    let ring_idx = u32::from_le_bytes(buf[12..16].try_into().unwrap());
    let fence_id = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    (
        worker_gen,
        RetiredFence {
            ctx_id,
            ring_idx,
            fence_id,
        },
    )
}

enum FenceSink {
    EventFd(OwnedFd),
    PipeWriter { fd: OwnedFd, worker_gen: u64 },
    InMemory,
}

/// Async fence retirement notifier shared by `venus-renderer` and `vhost-gpu`.
pub struct FenceChannel {
    sink: FenceSink,
    retired: Mutex<Vec<RetiredFence>>,
}

impl FenceChannel {
    pub fn new() -> io::Result<Arc<Self>> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Arc::new(Self {
            sink: FenceSink::EventFd(unsafe { OwnedFd::from_raw_fd(fd) }),
            retired: Mutex::new(Vec::new()),
        }))
    }

    pub fn with_pipe_writer(fd: OwnedFd, worker_gen: u64) -> Arc<Self> {
        Arc::new(Self {
            sink: FenceSink::PipeWriter { fd, worker_gen },
            retired: Mutex::new(Vec::new()),
        })
    }

    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            sink: FenceSink::InMemory,
            retired: Mutex::new(Vec::new()),
        })
    }

    pub fn event_fd(&self) -> Option<&OwnedFd> {
        match &self.sink {
            FenceSink::EventFd(fd) => Some(fd),
            _ => None,
        }
    }

    pub fn push(&self, fence: RetiredFence) {
        match &self.sink {
            FenceSink::PipeWriter { fd, worker_gen } => {
                let buf = encode_pipe_fence(*worker_gen, fence);
                let mut off = 0usize;
                while off < buf.len() {
                    let n = unsafe {
                        libc::write(
                            fd.as_raw_fd(),
                            buf[off..].as_ptr().cast(),
                            buf.len() - off,
                        )
                    };
                    if n > 0 {
                        off += n as usize;
                    } else if n < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    } else {
                        break;
                    }
                }
            }
            FenceSink::EventFd(fd) => {
                self.retired.lock().unwrap().push(fence);
                let one: u64 = 1;
                unsafe {
                    libc::write(fd.as_raw_fd(), (&one as *const u64).cast(), 8);
                }
            }
            FenceSink::InMemory => {
                self.retired.lock().unwrap().push(fence);
            }
        }
    }

    pub fn drain(&self) -> Vec<RetiredFence> {
        if let FenceSink::EventFd(fd) = &self.sink {
            let mut val = 0u64;
            loop {
                let n = unsafe { libc::read(fd.as_raw_fd(), (&mut val as *mut u64).cast(), 8) };
                if n <= 0 {
                    break;
                }
            }
        }
        std::mem::take(&mut *self.retired.lock().unwrap())
    }
}

/// Owned virtual memory backing: either an `mmap` region or a heap `Vec<u8>` (for in-memory tests).
pub enum MappedBacking {
    Mmap { ptr: *mut u8, len: usize },
    Heap { ptr: *mut u8, len: usize, cap: usize },
}

// SAFETY: Access to the underlying buffer is synchronized by the owning container.
unsafe impl Send for MappedBacking {}
unsafe impl Sync for MappedBacking {}

impl MappedBacking {
    /// Wrap an existing `mmap` allocation (`ptr` must be non-null and mapped for `len` bytes).
    ///
    /// # Safety
    /// `ptr` must be a valid `mmap` mapping of `len` bytes exclusively owned by this value.
    pub unsafe fn from_mmap(ptr: *mut u8, len: usize) -> Self {
        Self::Mmap { ptr, len }
    }

    pub fn from_vec(mut buf: Vec<u8>) -> Self {
        let ptr = buf.as_mut_ptr();
        let len = buf.len();
        let cap = buf.capacity();
        std::mem::forget(buf);
        Self::Heap { ptr, len, cap }
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        match *self {
            Self::Mmap { ptr, .. } | Self::Heap { ptr, .. } => ptr,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match *self {
            Self::Mmap { len, .. } | Self::Heap { len, .. } => len,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for MappedBacking {
    fn drop(&mut self) {
        match *self {
            Self::Mmap { ptr, len } => {
                if !ptr.is_null() && len > 0 {
                    unsafe { libc::munmap(ptr.cast(), len) };
                }
            }
            Self::Heap { ptr, len, cap } => {
                unsafe { drop(Vec::from_raw_parts(ptr, len, cap)) };
            }
        }
    }
}
