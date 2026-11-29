//! Zero-copy Linux DMA-BUF import via NVIDIA EGL and CUDA EGL interop.
use crate::{Frame, driver::*};
use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use std::{
    collections::HashMap,
    ffi::{CStr, c_char, c_int, c_short, c_uint, c_ulong, c_void},
    os::fd::RawFd,
    ptr,
    sync::OnceLock,
};

const AB24: u32 = u32::from_le_bytes(*b"AB24");
const XB24: u32 = u32::from_le_bytes(*b"XB24");
const AB30: u32 = u32::from_le_bytes(*b"AB30");
const XB30: u32 = u32::from_le_bytes(*b"XB30");
const AR30: u32 = u32::from_le_bytes(*b"AR30");
const XR30: u32 = u32::from_le_bytes(*b"XR30");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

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

struct Imported {
    fourcc: u32,
    egl_image: usize,
    resource: usize,
    width: u32,
    height: u32,
}

/// Caches `EGLImageKHR` and CUDA graphics registrations per Wayland DMA-BUF buffer ID.
pub struct DmabufImporter {
    egl: &'static Egl,
    cuda: &'static Driver,
    buffers: HashMap<u64, Imported>,
}

impl DmabufImporter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            egl: egl()?,
            cuda: driver()?,
            buffers: HashMap::new(),
        })
    }

    pub fn import(
        &mut self,
        id: u64,
        fd: RawFd,
        width: u32,
        height: u32,
        fourcc: u32,
        stride: u32,
        offset: u32,
        modifier: u64,
    ) -> Result<()> {
        ensure!(
            matches!(fourcc, AB24 | XB24)
                || (std::env::var_os("VVV_CUDA_P3_PQ").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
                    && matches!(fourcc, AB30 | XB30 | AR30 | XR30)),
            "unsupported DMA-BUF fourcc {fourcc:#x}"
        );
        ensure!(
            (1..=8192).contains(&width) && (1..=8192).contains(&height),
            "invalid DMA-BUF size {width}x{height}"
        );

        let mut attrs = Vec::with_capacity(17);
        attrs.extend_from_slice(&[
            EGL_WIDTH,
            width as c_int,
            EGL_HEIGHT,
            height as c_int,
            EGL_LINUX_DRM_FOURCC_EXT,
            fourcc as c_int,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            fd,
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
            (self.egl.create_image)(
                self.egl.display as *mut c_void,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        if egl_image.is_null() {
            let err = unsafe { (self.egl.get_error)() };
            bail!("eglCreateImageKHR(EGL_LINUX_DMA_BUF_EXT) failed ({err:#x})");
        }

        let _ctx = self.cuda.enter()?;
        let mut resource = 0;
        let reg = unsafe {
            ok(
                (self.cuda.egl_register)(
                    &mut resource,
                    egl_image,
                    CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
                ),
                "register EGL DMA-BUF image",
            )
        };
        if let Err(err) = reg {
            unsafe {
                (self.egl.destroy_image)(self.egl.display as *mut c_void, egl_image);
            }
            return Err(err);
        }

        if let Some(old) = self.buffers.insert(
            id,
            Imported {
                fourcc,
                egl_image: egl_image as usize,
                resource,
                width,
                height,
            },
        ) {
            self.release(old);
        }
        Ok(())
    }

    pub fn capture(&self, id: u64, fd: RawFd) -> Result<Frame> {
        let imported = self
            .buffers
            .get(&id)
            .context("unknown imported DMA-BUF buffer")?;
        ensure!(
            matches!(imported.fourcc, AB24 | XB24),
            "RGBA8 capture requires an 8-bit scanout"
        );
        self.copy_frame(imported, fd)
    }

    pub fn capture_buffer(&self, id: u64, fd: RawFd) -> Result<crate::buffer::DmabufBuffer> {
        let imported = self
            .buffers
            .get(&id)
            .context("unknown imported DMA-BUF buffer")?;
        let frame = self.copy_frame(imported, fd)?;
        use crate::buffer::DmabufBuffer;
        if matches!(imported.fourcc, AB24 | XB24) {
            return Ok(DmabufBuffer::from_cuda(frame));
        }
        let pixels = frame
            .read_pixels()?
            .chunks_exact(4)
            .map(|bytes| {
                let p = u32::from_le_bytes(bytes.try_into().unwrap());
                if matches!(imported.fourcc, AR30 | XR30) {
                    (p & 0xc00ffc00) | ((p & 0x3ff) << 20) | ((p >> 20) & 0x3ff)
                } else {
                    p
                }
            })
            .collect();
        DmabufBuffer::from_p3_pq10(imported.width, imported.height, pixels)
    }

    fn copy_frame(&self, imported: &Imported, fd: RawFd) -> Result<Frame> {
        wait_dmabuf_read(fd);
        let frame = Frame::allocate(imported.width, imported.height)?;
        let _ctx = self.cuda.enter()?;
        let mut mapped = EglFrame::default();
        unsafe {
            ok(
                (self.cuda.egl_frame)(&mut mapped, imported.resource, 0, 0),
                "map EGL DMA-BUF frame",
            )?;
            let src = match mapped.frame_type {
                CU_EGL_FRAME_TYPE_ARRAY => CopySide {
                    kind: 3,
                    array: mapped.array[0],
                    ..Default::default()
                },
                CU_EGL_FRAME_TYPE_PITCH => CopySide {
                    kind: 2,
                    device: mapped.array[0] as u64,
                    pitch: mapped.pitch as usize,
                    ..Default::default()
                },
                other => bail!("unsupported EGL CUDA frame type {other}"),
            };
            let copy = Copy2D {
                src,
                dst: CopySide {
                    kind: 2,
                    device: frame.ptr,
                    pitch: frame.pitch,
                    ..Default::default()
                },
                width: imported.width as usize * 4,
                height: imported.height as usize,
            };
            ok((self.cuda.copy)(&copy), "DMA-BUF scanout blit")?;
            ok((self.cuda.sync)(), "DMA-BUF blit completion")?;
        }
        Ok(frame)
    }

    pub fn remove(&mut self, id: u64) {
        if let Some(imported) = self.buffers.remove(&id) {
            self.release(imported);
        }
    }

    fn release(&self, imported: Imported) {
        if let Ok(_ctx) = self.cuda.enter() {
            unsafe {
                (self.cuda.unregister)(imported.resource);
            }
        }
        unsafe {
            (self.egl.destroy_image)(
                self.egl.display as *mut c_void,
                imported.egl_image as *mut c_void,
            );
        }
    }
}

impl Drop for DmabufImporter {
    fn drop(&mut self) {
        let entries: Vec<_> = self.buffers.drain().map(|(_, v)| v).collect();
        for imported in entries {
            self.release(imported);
        }
    }
}
