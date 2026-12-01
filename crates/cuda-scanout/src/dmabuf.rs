//! Zero-copy Linux DMA-BUF import via direct CUDA external memory (GB10 linear buffers).
use crate::{GpuSource, driver::*};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    ffi::{c_int, c_short, c_ulong},
    fs::File,
    io::{Seek, SeekFrom},
    os::fd::{AsRawFd, RawFd},
    sync::Arc,
};

const AB24: u32 = u32::from_le_bytes(*b"AB24");
const XB24: u32 = u32::from_le_bytes(*b"XB24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

fn is_linear_modifier(modifier: u64) -> bool {
    matches!(modifier, DRM_FORMAT_MOD_LINEAR | DRM_FORMAT_MOD_INVALID)
}

fn required_linear_bytes(width: u32, height: u32, stride: u32, offset: u32) -> Result<u64> {
    ensure!(width > 0 && height > 0, "invalid DMA-BUF size {width}x{height}");
    let row_bytes = u64::from(width).checked_mul(4).context("DMA-BUF row overflow")?;
    ensure!(
        u64::from(stride) >= row_bytes,
        "DMA-BUF stride {stride} < width*4 ({row_bytes})"
    );
    let tail_rows = u64::from(stride)
        .checked_mul(u64::from(height - 1))
        .context("DMA-BUF size overflow")?;
    u64::from(offset)
        .checked_add(tail_rows)
        .and_then(|v| v.checked_add(row_bytes))
        .context("DMA-BUF size overflow")
}

fn dmabuf_byte_size(fd: &File) -> Result<u64> {
    let mut file = fd;
    let size = match file.seek(SeekFrom::End(0)) {
        Ok(end) => {
            let _ = file.seek(SeekFrom::Start(0));
            end
        }
        Err(_) => file.metadata().context("query DMA-BUF size")?.len(),
    };
    ensure!(size > 0, "empty DMA-BUF backing object");
    Ok(size)
}

const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: c_ulong = 0xC008_6202;
const DMA_BUF_SYNC_READ: u32 = 1;
const POLLIN: c_short = 1;

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: c_int,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
}

fn wait_dmabuf_read(fd: RawFd) {
    let mut req = DmaBufExportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    unsafe {
        if ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut req) == 0 && req.fd >= 0 {
            let mut pfd = PollFd {
                fd: req.fd,
                events: POLLIN,
                revents: 0,
            };
            let _ = poll(&mut pfd, 1, 100);
            close(req.fd);
        }
    }
}

/// Persistent zero-copy CUDA view of a linear Linux DMA-BUF `wl_buffer`.
pub struct ImportedDmabuf {
    cuda: &'static Driver,
    fd: File,
    ext_mem: usize,
    base_ptr: u64,
    ptr: u64,
    pitch: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
}

unsafe impl Send for ImportedDmabuf {}
unsafe impl Sync for ImportedDmabuf {}

impl ImportedDmabuf {
    pub fn wait_ready(&self) {
        wait_dmabuf_read(self.fd.as_raw_fd());
    }

    pub fn is_bgra(&self) -> bool {
        matches!(self.fourcc, AR24 | XR24)
    }

    pub fn gpu_source(&self) -> GpuSource {
        GpuSource {
            ptr: self.ptr,
            pitch: self.pitch,
            width: self.width,
            height: self.height,
            bgra: self.is_bgra(),
        }
    }

    /// Direct 1-copy readback from the DMA-BUF's CUDA mapping into tightly packed BGRA host memory.
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        let row = self.width as usize * 4;
        let mut data = vec![0u8; row * self.height as usize];
        let _ctx = self.cuda.enter()?;
        let copy = Copy2D {
            src: CopySide {
                kind: 2,
                device: self.ptr,
                pitch: self.pitch as usize,
                ..Default::default()
            },
            dst: CopySide {
                kind: 1,
                host: data.as_mut_ptr() as usize,
                pitch: row,
                ..Default::default()
            },
            width: row,
            height: self.height as usize,
        };
        unsafe {
            ok((self.cuda.copy)(&copy), "DMA-BUF host readback")?;
            ok((self.cuda.sync)(), "DMA-BUF host readback sync")?;
        }
        let opaque = matches!(self.fourcc, XR24 | XB24);
        if !self.is_bgra() || opaque {
            let swizzle = !self.is_bgra();
            for px in data.chunks_exact_mut(4) {
                if swizzle {
                    px.swap(0, 2);
                }
                if opaque {
                    px[3] = 255;
                }
            }
        }
        Ok(data)
    }
}

impl Drop for ImportedDmabuf {
    fn drop(&mut self) {
        if let Ok(_ctx) = self.cuda.enter() {
            unsafe {
                // Mapped external buffers use cuMemFree_v2 directly without affecting alloc_stats().
                (self.cuda.free)(self.base_ptr);
                (self.cuda.destroy_ext_mem)(self.ext_mem);
            }
        }
    }
}

fn import_direct_cuda(
    cuda: &'static Driver,
    raw_fd: RawFd,
    dmabuf_size: u64,
    offset: u32,
) -> Result<(usize, u64, u64)> {
    let _ctx = cuda.enter()?;
    let mut ext_mem = 0usize;
    let hdesc = ExternalMemoryHandleDesc {
        handle_type: CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD,
        fd: raw_fd,
        size: dmabuf_size,
        flags: 0,
        ..Default::default()
    };
    unsafe {
        ok(
            (cuda.import_ext_mem)(&mut ext_mem, &hdesc),
            "import DMA-BUF fd into CUDA",
        )?;
    }
    let mut base_ptr = 0u64;
    let bdesc = ExternalMemoryBufferDesc {
        offset: 0,
        size: dmabuf_size,
        flags: 0,
        ..Default::default()
    };
    if let Err(err) = unsafe {
        ok(
            (cuda.ext_mem_map_buf)(&mut base_ptr, ext_mem, &bdesc),
            "map imported DMA-BUF external memory",
        )
    } {
        unsafe { (cuda.destroy_ext_mem)(ext_mem) };
        return Err(err);
    }
    let Some(ptr) = base_ptr.checked_add(u64::from(offset)) else {
        unsafe {
            (cuda.free)(base_ptr);
            (cuda.destroy_ext_mem)(ext_mem);
        }
        bail!("DMA-BUF offset overflow");
    };
    Ok((ext_mem, base_ptr, ptr))
}

/// Caches direct CUDA external-memory mappings per buffer ID.
pub struct DmabufImporter {
    cuda: &'static Driver,
    buffers: HashMap<u64, Arc<ImportedDmabuf>>,
}

impl DmabufImporter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            cuda: driver()?,
            buffers: HashMap::new(),
        })
    }

    pub fn import(
        &mut self,
        id: u64,
        fd: File,
        width: u32,
        height: u32,
        fourcc: u32,
        stride: u32,
        offset: u32,
        modifier: u64,
    ) -> Result<Arc<ImportedDmabuf>> {
        ensure!(
            matches!(fourcc, AB24 | XB24 | AR24 | XR24),
            "unsupported DMA-BUF fourcc {fourcc:#x}"
        );
        ensure!(
            (1..=8192).contains(&width) && (1..=8192).contains(&height),
            "invalid DMA-BUF size {width}x{height}"
        );
        ensure!(
            is_linear_modifier(modifier),
            "unsupported non-linear DMA-BUF modifier {modifier:#x} (only linear DMA-BUFs are supported)"
        );

        let required = required_linear_bytes(width, height, stride, offset)?;
        let dmabuf_size = dmabuf_byte_size(&fd)?;
        ensure!(
            dmabuf_size >= required,
            "DMA-BUF size {dmabuf_size} < required {required} for {width}x{height} stride={stride} offset={offset}"
        );
        let (ext_mem, base_ptr, ptr) =
            import_direct_cuda(self.cuda, fd.as_raw_fd(), dmabuf_size, offset)?;

        let imported = Arc::new(ImportedDmabuf {
            cuda: self.cuda,
            fd,
            ext_mem,
            base_ptr,
            ptr,
            pitch: stride,
            width,
            height,
            fourcc,
        });
        self.buffers.insert(id, imported.clone());
        Ok(imported)
    }

    pub fn get(&self, id: u64) -> Option<Arc<ImportedDmabuf>> {
        self.buffers.get(&id).cloned()
    }

    pub fn remove(&mut self, id: u64) {
        self.buffers.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_linear_and_implicit_modifiers() {
        assert!(is_linear_modifier(DRM_FORMAT_MOD_LINEAR));
        assert!(is_linear_modifier(DRM_FORMAT_MOD_INVALID));
        assert!(!is_linear_modifier(0x0300_0000_0000_0001));
    }

    #[test]
    fn calculates_and_validates_linear_dmabuf_bytes() {
        assert_eq!(required_linear_bytes(64, 1, 256, 0).unwrap(), 256);
        assert_eq!(required_linear_bytes(10, 4, 64, 128).unwrap(), 128 + 64 * 3 + 40);
        assert!(required_linear_bytes(10, 4, 36, 0).is_err());
        assert!(required_linear_bytes(0, 4, 64, 0).is_err());
        assert!(required_linear_bytes(10, 0, 64, 0).is_err());
        assert!(required_linear_bytes(u32::MAX, 2, u32::MAX, u32::MAX).is_err());
    }
}
