//! Zero-copy Linux DMA-BUF import via direct CUDA external memory (with lazy NVIDIA EGL fallback).
use crate::{GpuSource, driver::*};
use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_int, c_short, c_uint, c_ulong, c_void},
    fs::File,
    io::{Seek, SeekFrom},
    os::fd::{AsRawFd, RawFd},
    ptr,
    sync::{Arc, OnceLock},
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

/// NVIDIA CUDA EGL interop (`cuGraphicsEGLRegisterImage`) rejects opaque
/// XRGB/XBGR fourccs (`XR24`/`XB24`) with `CUDA_ERROR_INVALID_VALUE`, while
/// accepting their identical-layout alpha counterparts (`AR24`/`AB24`).
fn egl_fourcc_for_cuda(fourcc: u32) -> u32 {
    match fourcc {
        XR24 => AR24,
        XB24 => AB24,
        other => other,
    }
}

const EGL_NONE: c_int = 0x3038;
const EGL_VENDOR: c_int = 0x3053;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_WIDTH: c_int = 0x3057;
const EGL_PLATFORM_DEVICE_EXT: c_uint = 0x313F;
const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: c_int = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: c_int = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: c_int = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: c_int = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: c_int = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: c_int = 0x3444;

const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: u32 = 1;
const CU_EGL_FRAME_TYPE_ARRAY: i32 = 0;
const CU_EGL_FRAME_TYPE_PITCH: i32 = 1;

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

type EglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
type EglInitialize = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint;
type EglQueryString = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type EglGetError = unsafe extern "C" fn() -> c_int;
type EglQueryDevices = unsafe extern "C" fn(c_int, *mut *mut c_void, *mut c_int) -> c_uint;
type EglGetPlatformDisplay = unsafe extern "C" fn(c_uint, *mut c_void, *const c_int) -> *mut c_void;
type EglCreateImage = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    c_uint,
    *mut c_void,
    *const c_int,
) -> *mut c_void;
type EglDestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;

struct Egl {
    _library: Library,
    display: usize,
    get_error: EglGetError,
    create_image: EglCreateImage,
    destroy_image: EglDestroyImage,
}

impl Egl {
    fn load() -> Result<Self> {
        unsafe {
            let lib = Library::new("libEGL.so.1").context("load libEGL.so.1")?;
            let get_proc: EglGetProcAddress = *lib.get(b"eglGetProcAddress")?;
            let initialize: EglInitialize = *lib.get(b"eglInitialize")?;
            let query_string: EglQueryString = *lib.get(b"eglQueryString")?;
            let get_error: EglGetError = *lib.get(b"eglGetError")?;

            let proc = |name: &CStr| -> Result<*const c_void> {
                let p = get_proc(name.as_ptr());
                ensure!(
                    !p.is_null(),
                    "missing EGL symbol {}",
                    name.to_string_lossy()
                );
                Ok(p)
            };

            let query_devices: EglQueryDevices = std::mem::transmute(proc(c"eglQueryDevicesEXT")?);
            let get_platform_display: EglGetPlatformDisplay =
                std::mem::transmute(proc(c"eglGetPlatformDisplayEXT")?);
            let create_image: EglCreateImage = std::mem::transmute(proc(c"eglCreateImageKHR")?);
            let destroy_image: EglDestroyImage = std::mem::transmute(proc(c"eglDestroyImageKHR")?);

            let mut devices = [ptr::null_mut(); 16];
            let mut count = 0;
            ensure!(
                query_devices(devices.len() as c_int, devices.as_mut_ptr(), &mut count) != 0
                    && count > 0,
                "eglQueryDevicesEXT returned no devices"
            );

            for &dev in &devices[..count as usize] {
                let disp = get_platform_display(EGL_PLATFORM_DEVICE_EXT, dev, ptr::null());
                if disp.is_null() || initialize(disp, ptr::null_mut(), ptr::null_mut()) == 0 {
                    continue;
                }
                let vendor = query_string(disp, EGL_VENDOR);
                if !vendor.is_null() && CStr::from_ptr(vendor).to_bytes() == b"NVIDIA" {
                    return Ok(Self {
                        _library: lib,
                        display: disp as usize,
                        get_error,
                        create_image,
                        destroy_image,
                    });
                }
            }
            bail!("no NVIDIA EGL device display found")
        }
    }
}

fn egl() -> Result<&'static Egl> {
    static INSTANCE: OnceLock<Result<Egl, String>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Egl::load().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))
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

enum DmabufSource {
    Linear { ptr: u64, pitch: u32 },
    Texture { tex_obj: u64, array: usize },
}

enum DmabufBacking {
    ExternalMemory {
        ext_mem: usize,
        base_ptr: u64,
    },
    Egl {
        egl: &'static Egl,
        egl_image: usize,
        resource: usize,
    },
}

/// Persistent zero-copy CUDA view of a Linux DMA-BUF `wl_buffer`.
pub struct ImportedDmabuf {
    backing: DmabufBacking,
    cuda: &'static Driver,
    fd: File,
    source: DmabufSource,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
}

unsafe impl Send for ImportedDmabuf {}
unsafe impl Sync for ImportedDmabuf {}

impl ImportedDmabuf {
    pub fn import_path(&self) -> &'static str {
        match self.backing {
            DmabufBacking::ExternalMemory { .. } => "cuda-dmabuf",
            DmabufBacking::Egl { .. } => "egl-cuda",
        }
    }

    pub fn wait_ready(&self) {
        wait_dmabuf_read(self.fd.as_raw_fd());
    }

    pub fn is_bgra(&self) -> bool {
        matches!(self.fourcc, AR24 | XR24)
    }

    pub fn gpu_source(&self) -> GpuSource {
        let bgra = self.is_bgra();
        match self.source {
            DmabufSource::Linear { ptr, pitch } => GpuSource::Linear {
                ptr,
                pitch,
                width: self.width,
                height: self.height,
                bgra,
            },
            DmabufSource::Texture { tex_obj, .. } => GpuSource::Texture {
                tex_obj,
                width: self.width,
                height: self.height,
                bgra,
            },
        }
    }

    /// Direct 1-copy readback from the DMA-BUF's CUDA mapping into tightly packed BGRA host memory.
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        let row = self.width as usize * 4;
        let mut data = vec![0u8; row * self.height as usize];
        let _ctx = self.cuda.enter()?;
        let src = match self.source {
            DmabufSource::Linear { ptr, pitch } => CopySide {
                kind: 2,
                device: ptr,
                pitch: pitch as usize,
                ..Default::default()
            },
            DmabufSource::Texture { array, .. } => CopySide {
                kind: 3,
                array,
                ..Default::default()
            },
        };
        let copy = Copy2D {
            src,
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
                if let DmabufSource::Texture { tex_obj, .. } = self.source {
                    (self.cuda.tex_destroy)(tex_obj);
                }
                match self.backing {
                    DmabufBacking::ExternalMemory { ext_mem, base_ptr } => {
                        // Mapped external buffers use cuMemFree_v2 directly without affecting alloc_stats().
                        (self.cuda.free)(base_ptr);
                        (self.cuda.destroy_ext_mem)(ext_mem);
                    }
                    DmabufBacking::Egl { resource, .. } => {
                        (self.cuda.unregister)(resource);
                    }
                }
            }
        }
        if let DmabufBacking::Egl { egl, egl_image, .. } = self.backing {
            unsafe {
                (egl.destroy_image)(egl.display as *mut c_void, egl_image as *mut c_void);
            }
        }
    }
}

fn import_direct_cuda(
    cuda: &'static Driver,
    raw_fd: RawFd,
    dmabuf_size: u64,
    stride: u32,
    offset: u32,
) -> Result<(DmabufBacking, DmabufSource)> {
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
    Ok((
        DmabufBacking::ExternalMemory { ext_mem, base_ptr },
        DmabufSource::Linear { ptr, pitch: stride },
    ))
}

fn import_via_egl(
    cuda: &'static Driver,
    raw_fd: RawFd,
    width: u32,
    height: u32,
    fourcc: u32,
    stride: u32,
    offset: u32,
    modifier: u64,
) -> Result<(DmabufBacking, DmabufSource)> {
    let egl = egl()?;
    let mut attrs = Vec::with_capacity(17);
    attrs.extend_from_slice(&[
        EGL_WIDTH,
        width as c_int,
        EGL_HEIGHT,
        height as c_int,
        EGL_LINUX_DRM_FOURCC_EXT,
        egl_fourcc_for_cuda(fourcc) as c_int,
        EGL_DMA_BUF_PLANE0_FD_EXT,
        raw_fd,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        offset as c_int,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        stride as c_int,
    ]);
    if modifier != DRM_FORMAT_MOD_INVALID {
        attrs.extend_from_slice(&[
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            (modifier & 0xffff_ffff) as u32 as c_int,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            (modifier >> 32) as u32 as c_int,
        ]);
    }
    attrs.push(EGL_NONE);

    let egl_image = unsafe {
        (egl.create_image)(
            egl.display as *mut c_void,
            ptr::null_mut(),
            EGL_LINUX_DMA_BUF_EXT,
            ptr::null_mut(),
            attrs.as_ptr(),
        )
    };
    if egl_image.is_null() {
        let err = unsafe { (egl.get_error)() };
        bail!("eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT) failed ({err:#x})");
    }

    let (resource, source) = {
        let _ctx = cuda.enter()?;
        let mut resource = 0;
        let reg = unsafe {
            ok(
                (cuda.egl_register)(
                    &mut resource,
                    egl_image,
                    CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
                ),
                "register EGL DMA-BUF image",
            )
        };
        if let Err(err) = reg {
            drop(_ctx);
            unsafe {
                (egl.destroy_image)(egl.display as *mut c_void, egl_image);
            }
            return Err(err);
        }

        let mut mapped = EglFrame::default();
        let map_res = unsafe {
            ok(
                (cuda.egl_frame)(&mut mapped, resource, 0, 0),
                "map EGL DMA-BUF frame",
            )
        };
        if let Err(err) = map_res {
            unsafe { (cuda.unregister)(resource) };
            drop(_ctx);
            unsafe {
                (egl.destroy_image)(egl.display as *mut c_void, egl_image);
            }
            return Err(err);
        }

        let source = match mapped.frame_type {
            CU_EGL_FRAME_TYPE_ARRAY => {
                let mut res_desc = ResourceDesc {
                    res_type: CU_RESOURCE_TYPE_ARRAY,
                    res: [0; 16],
                    flags: 0,
                };
                res_desc.res[0] = mapped.array[0];
                let tex_desc = TextureDesc {
                    address_mode: [CU_TR_ADDRESS_MODE_CLAMP; 3],
                    filter_mode: CU_TR_FILTER_MODE_POINT,
                    flags: CU_TRSF_READ_AS_INTEGER,
                    ..Default::default()
                };
                let mut tex_obj = 0u64;
                if let Err(err) = unsafe {
                    ok(
                        (cuda.tex_create)(&mut tex_obj, &res_desc, &tex_desc, ptr::null()),
                        "create CUDA texture object for EGL array",
                    )
                } {
                    unsafe { (cuda.unregister)(resource) };
                    drop(_ctx);
                    unsafe {
                        (egl.destroy_image)(egl.display as *mut c_void, egl_image);
                    }
                    return Err(err);
                }
                DmabufSource::Texture {
                    tex_obj,
                    array: mapped.array[0],
                }
            }
            CU_EGL_FRAME_TYPE_PITCH => DmabufSource::Linear {
                ptr: mapped.array[0] as u64,
                pitch: if mapped.pitch != 0 {
                    mapped.pitch
                } else {
                    stride
                },
            },
            other => {
                unsafe { (cuda.unregister)(resource) };
                drop(_ctx);
                unsafe {
                    (egl.destroy_image)(egl.display as *mut c_void, egl_image);
                }
                bail!("unsupported EGL CUDA frame type {other}");
            }
        };
        (resource, source)
    };

    Ok((
        DmabufBacking::Egl {
            egl,
            egl_image: egl_image as usize,
            resource,
        },
        source,
    ))
}

/// Caches CUDA external-memory / EGL interop mappings and texture objects per buffer ID.
pub struct DmabufImporter {
    cuda: &'static Driver,
    dmabuf_fd_supported: bool,
    buffers: HashMap<u64, Arc<ImportedDmabuf>>,
}

impl DmabufImporter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            cuda: driver()?,
            dmabuf_fd_supported: true,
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

        let (backing, source) = if is_linear_modifier(modifier) && self.dmabuf_fd_supported {
            let required = required_linear_bytes(width, height, stride, offset)?;
            let dmabuf_size = dmabuf_byte_size(&fd)?;
            ensure!(
                dmabuf_size >= required,
                "DMA-BUF size {dmabuf_size} < required {required} for {width}x{height} stride={stride} offset={offset}"
            );
            match import_direct_cuda(self.cuda, fd.as_raw_fd(), dmabuf_size, stride, offset) {
                Ok(res) => res,
                Err(direct_err) => {
                    self.dmabuf_fd_supported = false;
                    import_via_egl(
                        self.cuda,
                        fd.as_raw_fd(),
                        width,
                        height,
                        fourcc,
                        stride,
                        offset,
                        modifier,
                    )
                    .with_context(|| {
                        format!(
                            "EGL fallback failed after direct CUDA DMA-BUF import failed: {direct_err:#}"
                        )
                    })?
                }
            }
        } else {
            import_via_egl(
                self.cuda,
                fd.as_raw_fd(),
                width,
                height,
                fourcc,
                stride,
                offset,
                modifier,
            )?
        };

        let imported = Arc::new(ImportedDmabuf {
            backing,
            cuda: self.cuda,
            fd,
            source,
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
    fn remaps_opaque_fourcc_for_cuda_egl_interop() {
        assert_eq!(egl_fourcc_for_cuda(XR24), AR24);
        assert_eq!(egl_fourcc_for_cuda(XB24), AB24);
        assert_eq!(egl_fourcc_for_cuda(AR24), AR24);
        assert_eq!(egl_fourcc_for_cuda(AB24), AB24);
    }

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
