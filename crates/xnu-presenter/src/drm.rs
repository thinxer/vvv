//! Present `/dev/xnu-fb` pixels on virtio-gpu KMS (`/dev/dri/card0`) for `vvv serve`.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_env = "gnu")]
type IoctlReq = libc::c_ulong;
#[cfg(not(target_env = "gnu"))]
type IoctlReq = libc::c_int;

pub const FKI_FB_GET_INFO: IoctlReq = 0x8020_5801 as IoctlReq;
pub const DRM_IOCTL_SET_MASTER: IoctlReq = 0x0000_641e as IoctlReq;
pub const DRM_IOCTL_DROP_MASTER: IoctlReq = 0x0000_641f as IoctlReq;
pub const DRM_IOCTL_MODE_GETRESOURCES: IoctlReq = 0xc040_64a0 as IoctlReq;
pub const DRM_IOCTL_MODE_SETCRTC: IoctlReq = 0xc068_64a2 as IoctlReq;
pub const DRM_IOCTL_MODE_GETENCODER: IoctlReq = 0xc014_64a6 as IoctlReq;
pub const DRM_IOCTL_MODE_GETCONNECTOR: IoctlReq = 0xc050_64a7 as IoctlReq;
pub const DRM_IOCTL_MODE_ADDFB: IoctlReq = 0xc01c_64ae as IoctlReq;
pub const DRM_IOCTL_MODE_RMFB: IoctlReq = 0xc004_64af as IoctlReq;
pub const DRM_IOCTL_MODE_DIRTYFB: IoctlReq = 0xc018_64b1 as IoctlReq;
pub const DRM_IOCTL_MODE_CREATE_DUMB: IoctlReq = 0xc020_64b2 as IoctlReq;
pub const DRM_IOCTL_MODE_MAP_DUMB: IoctlReq = 0xc010_64b3 as IoctlReq;
pub const DRM_IOCTL_MODE_DESTROY_DUMB: IoctlReq = 0xc004_64b4 as IoctlReq;

pub const DRM_MODE_CONNECTED: u32 = 1;
pub const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
pub const DRM_MODE_TYPE_USERDEF: u32 = 1 << 5;
pub const DRM_MODE_FLAG_PHSYNC: u32 = 1 << 0;
pub const DRM_MODE_FLAG_NVSYNC: u32 = 1 << 3;

#[repr(C)]
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct FkiFbInfo {
    pub phys_addr: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bpp: u32,
    pub active: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct DrmModeModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub type_: u32,
    pub name: [u8; 32],
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeCardRes {
    pub fb_id_ptr: u64,
    pub crtc_id_ptr: u64,
    pub connector_id_ptr: u64,
    pub encoder_id_ptr: u64,
    pub count_fbs: u32,
    pub count_crtcs: u32,
    pub count_connectors: u32,
    pub count_encoders: u32,
    pub min_width: u32,
    pub max_width: u32,
    pub min_height: u32,
    pub max_height: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeGetConnector {
    pub encoders_ptr: u64,
    pub modes_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub count_modes: u32,
    pub count_props: u32,
    pub count_encoders: u32,
    pub encoder_id: u32,
    pub connector_id: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: u32,
    pub mm_width: u32,
    pub mm_height: u32,
    pub subpixel: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeGetEncoder {
    pub encoder_id: u32,
    pub encoder_type: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeCrtc {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeFbCmd {
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub depth: u32,
    pub handle: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmClipRect {
    pub x1: u16,
    pub y1: u16,
    pub x2: u16,
    pub y2: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeFbDirtyCmd {
    pub fb_id: u32,
    pub flags: u32,
    pub color: u32,
    pub num_clips: u32,
    pub clips_ptr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeCreateDumb {
    pub height: u32,
    pub width: u32,
    pub bpp: u32,
    pub flags: u32,
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeMapDumb {
    pub handle: u32,
    pub pad: u32,
    pub offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug)]
pub struct DrmModeDestroyDumb {
    pub handle: u32,
}

const _: () = {
    assert!(std::mem::size_of::<FkiFbInfo>() == 32);
    assert!(std::mem::size_of::<DrmModeModeInfo>() == 68);
    assert!(std::mem::size_of::<DrmModeCardRes>() == 64);
    assert!(std::mem::size_of::<DrmModeGetConnector>() == 80);
    assert!(std::mem::size_of::<DrmModeGetEncoder>() == 20);
    assert!(std::mem::size_of::<DrmModeCrtc>() == 104);
    assert!(std::mem::size_of::<DrmModeFbCmd>() == 28);
    assert!(std::mem::size_of::<DrmModeFbDirtyCmd>() == 24);
    assert!(std::mem::size_of::<DrmModeCreateDumb>() == 32);
    assert!(std::mem::size_of::<DrmModeMapDumb>() == 16);
    assert!(std::mem::size_of::<DrmModeDestroyDumb>() == 4);
};

fn drm_ioctl<T>(fd: &File, req: IoctlReq, arg: &mut T) -> Result<(), i32> {
    loop {
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), req, arg as *mut T) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL);
        if err != libc::EINTR {
            return Err(err);
        }
    }
}

pub fn get_fb_info(fd: &File) -> Result<FkiFbInfo, i32> {
    let mut info = FkiFbInfo::default();
    drm_ioctl(fd, FKI_FB_GET_INFO, &mut info)?;
    Ok(info)
}

/// Choose a connector mode matching `width x height`, or synthesize a 60 Hz mode
/// when EDID does not list that exact resolution.
pub fn select_or_synth_mode(
    modes: &[DrmModeModeInfo],
    width: u32,
    height: u32,
) -> DrmModeModeInfo {
    if let Some(m) = modes
        .iter()
        .filter(|m| m.hdisplay as u32 == width && m.vdisplay as u32 == height)
        .max_by_key(|m| ((m.type_ & DRM_MODE_TYPE_PREFERRED) != 0, m.vrefresh))
    {
        return *m;
    }

    let w = width.min(u16::MAX as u32) as u16;
    let h = height.min(u16::MAX as u32) as u16;
    let hsync_start = w.saturating_add(48);
    let hsync_end = hsync_start.saturating_add(32);
    let htotal = hsync_end.saturating_add(80);
    let vsync_start = h.saturating_add(3);
    let vsync_end = vsync_start.saturating_add(6);
    let vtotal = vsync_end.saturating_add(23);
    let clock = ((htotal as u64 * vtotal as u64 * 60) / 1000) as u32;

    let mut name = [0u8; 32];
    let label = format!("{w}x{h}");
    let n = label.len().min(31);
    name[..n].copy_from_slice(&label.as_bytes()[..n]);

    DrmModeModeInfo {
        clock,
        hdisplay: w,
        hsync_start,
        hsync_end,
        htotal,
        hskew: 0,
        vdisplay: h,
        vsync_start,
        vsync_end,
        vtotal,
        vscan: 0,
        vrefresh: 60,
        flags: DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_NVSYNC,
        type_: DRM_MODE_TYPE_USERDEF | DRM_MODE_TYPE_PREFERRED,
        name,
    }
}

/// Compare source rows against `shadow`; if `force_copy` or any pixel differs,
/// update `shadow` and write rows into `dst` (respecting `src_stride` vs `dst_pitch`).
pub fn copy_fb_rows_if_changed(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_pitch: usize,
    shadow: &mut [u8],
    row_bytes: usize,
    height: usize,
    force_copy: bool,
) -> bool {
    if !force_copy {
        let mut changed = false;
        for y in 0..height {
            let s_off = y * src_stride;
            let sh_off = y * row_bytes;
            if src[s_off..s_off + row_bytes] != shadow[sh_off..sh_off + row_bytes] {
                changed = true;
                break;
            }
        }
        if !changed {
            return false;
        }
    }

    for y in 0..height {
        let s_off = y * src_stride;
        let sh_off = y * row_bytes;
        let d_off = y * dst_pitch;
        let row = &src[s_off..s_off + row_bytes];
        shadow[sh_off..sh_off + row_bytes].copy_from_slice(row);
        dst[d_off..d_off + row_bytes].copy_from_slice(row);
    }
    true
}

struct MmapGuard {
    ptr: *mut u8,
    len: usize,
}

impl MmapGuard {
    fn map_ro(fd: &File, len: usize) -> Result<Self, i32> {
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        Ok(Self {
            ptr: ptr.cast::<u8>(),
            len,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for MmapGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast::<libc::c_void>(), self.len);
            }
        }
    }
}

struct DumbBuffer {
    drm_fd: i32,
    handle: u32,
    fb_id: u32,
    pitch: u32,
    map_ptr: *mut u8,
    map_len: usize,
}

impl DumbBuffer {
    fn create(drm_file: &File, width: u32, height: u32) -> Result<Self, i32> {
        let drm_fd = drm_file.as_raw_fd();
        let mut create = DrmModeCreateDumb {
            height,
            width,
            bpp: 32,
            flags: 0,
            handle: 0,
            pitch: 0,
            size: 0,
        };
        drm_ioctl(drm_file, DRM_IOCTL_MODE_CREATE_DUMB, &mut create)?;

        let mut fb_cmd = DrmModeFbCmd {
            fb_id: 0,
            width,
            height,
            pitch: create.pitch,
            bpp: 32,
            depth: 24,
            handle: create.handle,
        };
        if let Err(err) = drm_ioctl(drm_file, DRM_IOCTL_MODE_ADDFB, &mut fb_cmd) {
            let mut destroy = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(drm_file, DRM_IOCTL_MODE_DESTROY_DUMB, &mut destroy);
            return Err(err);
        }

        let mut map_req = DrmModeMapDumb {
            handle: create.handle,
            pad: 0,
            offset: 0,
        };
        if let Err(err) = drm_ioctl(drm_file, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) {
            let mut rm = fb_cmd.fb_id;
            let _ = drm_ioctl(drm_file, DRM_IOCTL_MODE_RMFB, &mut rm);
            let mut destroy = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(drm_file, DRM_IOCTL_MODE_DESTROY_DUMB, &mut destroy);
            return Err(err);
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                create.size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                drm_fd,
                map_req.offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            let mut rm = fb_cmd.fb_id;
            let _ = drm_ioctl(drm_file, DRM_IOCTL_MODE_RMFB, &mut rm);
            let mut destroy = DrmModeDestroyDumb {
                handle: create.handle,
            };
            let _ = drm_ioctl(drm_file, DRM_IOCTL_MODE_DESTROY_DUMB, &mut destroy);
            return Err(err);
        }

        Ok(Self {
            drm_fd,
            handle: create.handle,
            fb_id: fb_cmd.fb_id,
            pitch: create.pitch,
            map_ptr: ptr.cast::<u8>(),
            map_len: create.size as usize,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.map_ptr, self.map_len) }
    }
}

impl Drop for DumbBuffer {
    fn drop(&mut self) {
        unsafe {
            if !self.map_ptr.is_null() && self.map_len > 0 {
                libc::munmap(self.map_ptr.cast::<libc::c_void>(), self.map_len);
            }
            if self.fb_id != 0 {
                let mut fb = self.fb_id;
                libc::ioctl(self.drm_fd, DRM_IOCTL_MODE_RMFB, &mut fb);
            }
            if self.handle != 0 {
                let mut d = DrmModeDestroyDumb {
                    handle: self.handle,
                };
                libc::ioctl(self.drm_fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            }
        }
    }
}

struct KmsTarget {
    drm_file: File,
    connector_id: u32,
    crtc_id: u32,
    mode: DrmModeModeInfo,
}

impl Drop for KmsTarget {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.drm_file.as_raw_fd(), DRM_IOCTL_DROP_MASTER, 0);
        }
    }
}

fn open_kms_target(drm_dev: &str, width: u32, height: u32) -> Result<KmsTarget, String> {
    let drm_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(drm_dev)
        .map_err(|e| format!("open {drm_dev}: {e}"))?;

    unsafe {
        libc::ioctl(drm_file.as_raw_fd(), DRM_IOCTL_SET_MASTER, 0);
    }

    let mut res = DrmModeCardRes::default();
    drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
        .map_err(|e| format!("GETRESOURCES count failed ({e})"))?;

    let mut crtcs = vec![0u32; res.count_crtcs as usize];
    let mut conns = vec![0u32; res.count_connectors as usize];
    res.fb_id_ptr = 0;
    res.count_fbs = 0;
    res.encoder_id_ptr = 0;
    res.count_encoders = 0;
    res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
    res.connector_id_ptr = conns.as_mut_ptr() as u64;
    drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
        .map_err(|e| format!("GETRESOURCES list failed ({e})"))?;

    for &conn_id in &conns {
        let mut probe_mode = DrmModeModeInfo::default();
        let mut conn = DrmModeGetConnector {
            connector_id: conn_id,
            count_modes: 1,
            modes_ptr: (&mut probe_mode as *mut DrmModeModeInfo) as u64,
            ..Default::default()
        };
        if drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn).is_err() {
            continue;
        }
        if conn.connection != DRM_MODE_CONNECTED {
            continue;
        }

        let mut modes = vec![DrmModeModeInfo::default(); conn.count_modes as usize];
        let mut encoders = vec![0u32; conn.count_encoders as usize];
        conn.modes_ptr = if modes.is_empty() {
            0
        } else {
            modes.as_mut_ptr() as u64
        };
        conn.encoders_ptr = if encoders.is_empty() {
            0
        } else {
            encoders.as_mut_ptr() as u64
        };
        conn.props_ptr = 0;
        conn.prop_values_ptr = 0;
        conn.count_props = 0;
        if drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn).is_err() {
            continue;
        }
        modes.truncate(conn.count_modes as usize);

        let mut crtc_id = None;
        if conn.encoder_id != 0 {
            let mut enc = DrmModeGetEncoder {
                encoder_id: conn.encoder_id,
                ..Default::default()
            };
            if drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETENCODER, &mut enc).is_ok()
                && enc.crtc_id != 0
            {
                crtc_id = Some(enc.crtc_id);
            }
        }
        if crtc_id.is_none() {
            for &enc_id in &encoders {
                let mut enc = DrmModeGetEncoder {
                    encoder_id: enc_id,
                    ..Default::default()
                };
                if drm_ioctl(&drm_file, DRM_IOCTL_MODE_GETENCODER, &mut enc).is_ok() {
                    for (idx, &cid) in crtcs.iter().enumerate() {
                        if idx < 32 && (enc.possible_crtcs & (1u32 << idx)) != 0 {
                            crtc_id = Some(cid);
                            break;
                        }
                    }
                    if crtc_id.is_some() {
                        break;
                    }
                }
            }
        }
        if crtc_id.is_none() {
            crtc_id = crtcs.first().copied();
        }

        if let Some(cid) = crtc_id {
            let mode = select_or_synth_mode(&modes, width, height);
            return Ok(KmsTarget {
                drm_file,
                connector_id: conn_id,
                crtc_id: cid,
                mode,
            });
        }
    }

    Err(format!("no connected KMS connector with CRTC on {drm_dev}"))
}

fn align_up(n: usize, align: usize) -> usize {
    (n + align - 1) & !(align - 1)
}

fn page_size() -> usize {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 { ps as usize } else { 4096 }
}

fn sleep_with_shutdown(total: Duration, shutdown: &AtomicBool) {
    let deadline = Instant::now() + total;
    while !shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

pub fn run_presenter_loop(fb_dev: &str, drm_dev: &str, fps: u32, shutdown: &AtomicBool) {
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
    let mut logged_wait = false;

    while !shutdown.load(Ordering::Relaxed) {
        let Ok(fb_file) = OpenOptions::new().read(true).open(fb_dev) else {
            if !logged_wait {
                eprintln!("xnu-presenter: waiting for {fb_dev}");
                logged_wait = true;
            }
            sleep_with_shutdown(Duration::from_millis(200), shutdown);
            continue;
        };

        let info = match get_fb_info(&fb_file) {
            Ok(i) if i.active != 0 && i.width > 0 && i.height > 0 && i.stride >= i.width * 4 => i,
            _ => {
                if !logged_wait {
                    eprintln!("xnu-presenter: waiting for active XNU framebuffer on {fb_dev}");
                    logged_wait = true;
                }
                sleep_with_shutdown(Duration::from_millis(200), shutdown);
                continue;
            }
        };
        logged_wait = false;

        let map_len = align_up(info.stride as usize * info.height as usize, page_size());
        let fb_map = match MmapGuard::map_ro(&fb_file, map_len) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("xnu-presenter: mmap {fb_dev} failed (errno {e})");
                sleep_with_shutdown(Duration::from_millis(250), shutdown);
                continue;
            }
        };

        let target = match open_kms_target(drm_dev, info.width, info.height) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("xnu-presenter: KMS init error: {e}");
                sleep_with_shutdown(Duration::from_millis(500), shutdown);
                continue;
            }
        };

        let buf0 = match DumbBuffer::create(&target.drm_file, info.width, info.height) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("xnu-presenter: create dumb buffer 0 failed (errno {e})");
                sleep_with_shutdown(Duration::from_millis(500), shutdown);
                continue;
            }
        };
        let buf1 = match DumbBuffer::create(&target.drm_file, info.width, info.height) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("xnu-presenter: create dumb buffer 1 failed (errno {e})");
                sleep_with_shutdown(Duration::from_millis(500), shutdown);
                continue;
            }
        };

        let row_bytes = info.width as usize * 4;
        let height = info.height as usize;
        let src_stride = info.stride as usize;
        if buf0.pitch as usize >= row_bytes && buf1.pitch as usize >= row_bytes {
            eprintln!(
                "xnu-presenter: presenting {}x{} (stride={}, pitch={}/{}) via {}",
                info.width, info.height, info.stride, buf0.pitch, buf1.pitch, drm_dev
            );
            let mut bufs = [buf0, buf1];
            let mut shadow = vec![0u8; row_bytes * height];
            let mut active_idx = 0usize;
            let mut presented_once = false;

            while !shutdown.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                match get_fb_info(&fb_file) {
                    Ok(cur)
                        if cur.active != 0
                            && cur.phys_addr == info.phys_addr
                            && cur.width == info.width
                            && cur.height == info.height
                            && cur.stride == info.stride => {}
                    _ => {
                        eprintln!("xnu-presenter: XNU framebuffer inactive or changed; detaching");
                        break;
                    }
                }

                let back_idx = if presented_once { 1 - active_idx } else { 0 };
                let dst_pitch = bufs[back_idx].pitch as usize;
                let src = &fb_map.as_slice()[..src_stride * height];
                let dst = bufs[back_idx].as_mut_slice();
                if copy_fb_rows_if_changed(
                    src,
                    src_stride,
                    dst,
                    dst_pitch,
                    &mut shadow,
                    row_bytes,
                    height,
                    !presented_once,
                ) {
                    let fb_id = bufs[back_idx].fb_id;
                    let mut conn_id = target.connector_id;
                    let mut crtc = DrmModeCrtc {
                        set_connectors_ptr: (&mut conn_id as *mut u32) as u64,
                        count_connectors: 1,
                        crtc_id: target.crtc_id,
                        fb_id,
                        x: 0,
                        y: 0,
                        gamma_size: 0,
                        mode_valid: 1,
                        mode: target.mode,
                    };
                    if let Err(e) = drm_ioctl(&target.drm_file, DRM_IOCTL_MODE_SETCRTC, &mut crtc) {
                        eprintln!("xnu-presenter: SETCRTC failed (errno {e})");
                        break;
                    }
                    let clip = DrmClipRect {
                        x1: 0,
                        y1: 0,
                        x2: info.width as u16,
                        y2: info.height as u16,
                    };
                    let mut dirty = DrmModeFbDirtyCmd {
                        fb_id,
                        flags: 0,
                        color: 0,
                        num_clips: 1,
                        clips_ptr: (&clip as *const DrmClipRect) as u64,
                    };
                    let _ = drm_ioctl(&target.drm_file, DRM_IOCTL_MODE_DIRTYFB, &mut dirty);
                    active_idx = back_idx;
                    presented_once = true;
                }

                let elapsed = tick_start.elapsed();
                if elapsed < frame_period {
                    thread::sleep(frame_period - elapsed);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> IoctlReq {
        ((dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as IoctlReq
    }

    #[test]
    fn ioctl_numbers_match_linux_uapi() {
        assert_eq!(FKI_FB_GET_INFO, ioc(2, b'X', 1, std::mem::size_of::<FkiFbInfo>()));
        assert_eq!(
            DRM_IOCTL_MODE_GETRESOURCES,
            ioc(3, b'd', 0xa0, std::mem::size_of::<DrmModeCardRes>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_SETCRTC,
            ioc(3, b'd', 0xa2, std::mem::size_of::<DrmModeCrtc>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_GETENCODER,
            ioc(3, b'd', 0xa6, std::mem::size_of::<DrmModeGetEncoder>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_GETCONNECTOR,
            ioc(3, b'd', 0xa7, std::mem::size_of::<DrmModeGetConnector>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_ADDFB,
            ioc(3, b'd', 0xae, std::mem::size_of::<DrmModeFbCmd>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_RMFB,
            ioc(3, b'd', 0xaf, std::mem::size_of::<u32>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_DIRTYFB,
            ioc(3, b'd', 0xb1, std::mem::size_of::<DrmModeFbDirtyCmd>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_CREATE_DUMB,
            ioc(3, b'd', 0xb2, std::mem::size_of::<DrmModeCreateDumb>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_MAP_DUMB,
            ioc(3, b'd', 0xb3, std::mem::size_of::<DrmModeMapDumb>())
        );
        assert_eq!(
            DRM_IOCTL_MODE_DESTROY_DUMB,
            ioc(3, b'd', 0xb4, std::mem::size_of::<DrmModeDestroyDumb>())
        );
    }

    #[test]
    fn copy_fb_rows_detects_changes_and_handles_differing_strides() {
        let src = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, // row 0 (8 valid bytes, stride 12)
            9, 10, 11, 12, 13, 14, 15, 16, 88, 88, 88, 88, // row 1
        ];
        let mut dst = vec![0u8; 32]; // pitch 16
        let mut shadow = vec![0u8; 16];

        assert!(copy_fb_rows_if_changed(
            &src, 12, &mut dst, 16, &mut shadow, 8, 2, false
        ));
        assert_eq!(&dst[0..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&dst[16..24], &[9, 10, 11, 12, 13, 14, 15, 16]);

        // Same pixels again -> no-op returns false even if dst was cleared.
        dst.fill(0);
        assert!(!copy_fb_rows_if_changed(
            &src, 12, &mut dst, 16, &mut shadow, 8, 2, false
        ));
        assert!(dst.iter().all(|&b| b == 0));

        // Force copy writes even when unchanged.
        assert!(copy_fb_rows_if_changed(
            &src, 12, &mut dst, 16, &mut shadow, 8, 2, true
        ));
        assert_eq!(&dst[0..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn mode_selection_prefers_matching_connector_mode_or_synthesizes() {
        let m1 = DrmModeModeInfo {
            hdisplay: 1440,
            vdisplay: 900,
            vrefresh: 60,
            type_: DRM_MODE_TYPE_PREFERRED,
            clock: 106500,
            ..Default::default()
        };
        let m2 = DrmModeModeInfo {
            hdisplay: 1920,
            vdisplay: 1200,
            vrefresh: 60,
            clock: 154000,
            ..Default::default()
        };
        assert_eq!(select_or_synth_mode(&[m1, m2], 1440, 900).clock, 106500);

        let synth = select_or_synth_mode(&[m1, m2], 1280, 800);
        assert_eq!(synth.hdisplay, 1280);
        assert_eq!(synth.vdisplay, 800);
        assert_eq!(synth.vrefresh, 60);
        assert!(synth.htotal > synth.hdisplay);
        assert!(synth.vtotal > synth.vdisplay);
        assert_eq!(&synth.name[..8], b"1280x800");
    }
}
