//! Narrow Venus renderer backend trait (Phase 2 boundary) and dynamic
//! `libvirglrenderer.so.1` (`-Dvrend=false -Dvenus=true`) implementation.

use libc::{c_char, c_int, c_uint, c_void, iovec};
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, Mutex};

pub const VIRGL_RENDERER_FENCE_FLAG_MERGEABLE: u32 = 1 << 0;

// virgl_renderer_init flags from virglrenderer.h
const VIRGL_RENDERER_THREAD_SYNC: c_int = 1 << 1;
const VIRGL_RENDERER_USE_EXTERNAL_BLOB: c_int = 1 << 5;
const VIRGL_RENDERER_VENUS: c_int = 1 << 6;
const VIRGL_RENDERER_NO_VIRGL: c_int = 1 << 7;
const VIRGL_RENDERER_ASYNC_FENCE_CB: c_int = 1 << 8;
const VIRGL_RENDERER_RENDER_SERVER: c_int = 1 << 9;

const VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF: u32 = 1;
const VIRGL_RENDERER_BLOB_FD_TYPE_OPAQUE: u32 = 2;
const VIRGL_RENDERER_BLOB_FD_TYPE_SHM: u32 = 3;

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

/// Phase-2 swappable interface covering everything VirtIO-GPU needs from Venus.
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

#[repr(C)]
struct VirglRendererCallbacks {
    version: c_int,
    write_fence: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    create_gl_context: *const c_void,
    destroy_gl_context: *const c_void,
    make_current: *const c_void,
    get_drm_fd: *const c_void,
    write_context_fence: Option<unsafe extern "C" fn(*mut c_void, u32, u32, u64)>,
    get_server_fd: *const c_void,
    get_egl_display: *const c_void,
}

struct FenceChannel {
    event_fd: OwnedFd,
    retired: Mutex<Vec<RetiredFence>>,
}

impl FenceChannel {
    fn new() -> Result<Self, String> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!("eventfd failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self {
            event_fd: unsafe { OwnedFd::from_raw_fd(fd) },
            retired: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, fence: RetiredFence) {
        self.retired.lock().unwrap().push(fence);
        let one: u64 = 1;
        unsafe {
            libc::write(self.event_fd.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
    }

    fn drain(&self) -> Vec<RetiredFence> {
        let mut val = 0u64;
        loop {
            let n = unsafe {
                libc::read(
                    self.event_fd.as_raw_fd(),
                    (&mut val as *mut u64).cast(),
                    8,
                )
            };
            if n <= 0 {
                break;
            }
        }
        let mut guard = self.retired.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

unsafe extern "C" fn noop_write_fence(_cookie: *mut c_void, _fence: u32) {}

unsafe extern "C" fn trampoline_write_context_fence(
    cookie: *mut c_void,
    ctx_id: u32,
    ring_idx: u32,
    fence_id: u64,
) {
    if cookie.is_null() {
        return;
    }
    let ch = unsafe { &*cookie.cast::<Arc<FenceChannel>>() };
    ch.push(RetiredFence {
        ctx_id,
        ring_idx,
        fence_id,
    });
}

unsafe extern "C" fn virgl_log_cb(
    log_level: c_int,
    message: *const c_char,
    _user_data: *mut c_void,
) {
    if log_level >= 2 && !message.is_null() {
        let msg = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        eprintln!("virglrenderer[{log_level}]: {msg}");
    }
}

type FnInit = unsafe extern "C" fn(*mut c_void, c_int, *mut VirglRendererCallbacks) -> c_int;
type FnCleanup = unsafe extern "C" fn(*mut c_void);
type FnReset = unsafe extern "C" fn();
type FnGetCapSet = unsafe extern "C" fn(u32, *mut u32, *mut u32);
type FnFillCaps = unsafe extern "C" fn(u32, u32, *mut c_void);
type FnCtxCreateWithFlags = unsafe extern "C" fn(u32, u32, u32, *const c_char) -> c_int;
type FnCtxDestroy = unsafe extern "C" fn(u32);
type FnCtxAttach = unsafe extern "C" fn(c_int, c_int);
type FnCtxDetach = unsafe extern "C" fn(c_int, c_int);
type FnSubmitCmd = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
type FnCreateBlob = unsafe extern "C" fn(*const CreateBlobArgs) -> c_int;
type FnResourceUnref = unsafe extern "C" fn(u32);
type FnAttachIov = unsafe extern "C" fn(c_int, *const iovec, c_int) -> c_int;
type FnDetachIov = unsafe extern "C" fn(c_int, *mut *mut iovec, *mut c_int);
type FnTransferWrite =
    unsafe extern "C" fn(u32, u32, c_int, u32, u32, *const VirglBox, u64, *const iovec, c_uint) -> c_int;
type FnTransferRead =
    unsafe extern "C" fn(u32, u32, u32, u32, u32, *const VirglBox, u64, *const iovec, c_int) -> c_int;
type FnExportBlob = unsafe extern "C" fn(u32, *mut u32, *mut c_int) -> c_int;
type FnGetMapInfo = unsafe extern "C" fn(u32, *mut u32) -> c_int;
type FnCtxCreateFence = unsafe extern "C" fn(u32, u32, u32, u64) -> c_int;
type FnSetLogCallback = unsafe extern "C" fn(
    Option<unsafe extern "C" fn(c_int, *const c_char, *mut c_void)>,
    *mut c_void,
    *const c_void,
);

pub struct VirglVenusBackend {
    lib_handle: *mut c_void,
    cookie_raw: *mut Arc<FenceChannel>,
    fences: Arc<FenceChannel>,
    cbs: Box<VirglRendererCallbacks>,
    cleanup: FnCleanup,
    reset: FnReset,
    get_cap_set: FnGetCapSet,
    fill_caps: FnFillCaps,
    ctx_create_with_flags: FnCtxCreateWithFlags,
    ctx_destroy: FnCtxDestroy,
    ctx_attach: FnCtxAttach,
    ctx_detach: FnCtxDetach,
    submit_cmd: FnSubmitCmd,
    create_blob: FnCreateBlob,
    resource_unref: FnResourceUnref,
    attach_iov: FnAttachIov,
    detach_iov: FnDetachIov,
    transfer_write: FnTransferWrite,
    transfer_read: FnTransferRead,
    export_blob: FnExportBlob,
    get_map_info: FnGetMapInfo,
    ctx_create_fence: FnCtxCreateFence,
}

// SAFETY: VirglVenusBackend is owned exclusively by the vhost-user event loop thread;
// fence notifications arrive via lock-protected `FenceChannel`.
unsafe impl Send for VirglVenusBackend {}

fn candidate_lib_paths() -> Vec<CString> {
    let mut paths = Vec::new();
    if let Some(p) = std::env::var_os("VVV_VIRGLRENDERER_LIB")
        && let Ok(cs) = CString::new(p.to_string_lossy().as_bytes())
    {
        paths.push(cs);
    }
    paths.push(c"libvirglrenderer.so.1".to_owned());
    if let Ok(exe) = std::env::current_exe()
        && let Some(candidate) = exe
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.parent())
            .map(|root| root.join("runtime/lib/libvirglrenderer.so.1"))
        && candidate.exists()
        && let Ok(cs) = CString::new(candidate.to_string_lossy().as_bytes())
    {
        paths.push(cs);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let candidate: PathBuf = cwd.join("runtime/lib/libvirglrenderer.so.1");
        if candidate.exists()
            && let Ok(cs) = CString::new(candidate.to_string_lossy().as_bytes())
        {
            paths.push(cs);
        }
    }
    paths
}

unsafe fn sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    let p = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("missing symbol {}", name.to_string_lossy()));
    }
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

impl VirglVenusBackend {
    pub fn new() -> Result<Self, String> {
        let mut lib_handle = ptr::null_mut();
        let mut last_err = String::from("no candidates");
        for cand in candidate_lib_paths() {
            let h = unsafe { libc::dlopen(cand.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !h.is_null() {
                lib_handle = h;
                break;
            }
            let msg = unsafe { libc::dlerror() };
            if !msg.is_null() {
                last_err = unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned();
            }
        }
        if lib_handle.is_null() {
            return Err(format!("failed to load libvirglrenderer.so.1: {last_err}"));
        }

        let load_res = (|| -> Result<Self, String> {
            unsafe {
                let init: FnInit = sym(lib_handle, c"virgl_renderer_init")?;
                let cleanup: FnCleanup = sym(lib_handle, c"virgl_renderer_cleanup")?;
                let reset: FnReset = sym(lib_handle, c"virgl_renderer_reset")?;
                let get_cap_set: FnGetCapSet = sym(lib_handle, c"virgl_renderer_get_cap_set")?;
                let fill_caps: FnFillCaps = sym(lib_handle, c"virgl_renderer_fill_caps")?;
                let ctx_create_with_flags: FnCtxCreateWithFlags =
                    sym(lib_handle, c"virgl_renderer_context_create_with_flags")?;
                let ctx_destroy: FnCtxDestroy =
                    sym(lib_handle, c"virgl_renderer_context_destroy")?;
                let ctx_attach: FnCtxAttach =
                    sym(lib_handle, c"virgl_renderer_ctx_attach_resource")?;
                let ctx_detach: FnCtxDetach =
                    sym(lib_handle, c"virgl_renderer_ctx_detach_resource")?;
                let submit_cmd: FnSubmitCmd = sym(lib_handle, c"virgl_renderer_submit_cmd")?;
                let create_blob: FnCreateBlob =
                    sym(lib_handle, c"virgl_renderer_resource_create_blob")?;
                let resource_unref: FnResourceUnref =
                    sym(lib_handle, c"virgl_renderer_resource_unref")?;
                let attach_iov: FnAttachIov =
                    sym(lib_handle, c"virgl_renderer_resource_attach_iov")?;
                let detach_iov: FnDetachIov =
                    sym(lib_handle, c"virgl_renderer_resource_detach_iov")?;
                let transfer_write: FnTransferWrite =
                    sym(lib_handle, c"virgl_renderer_transfer_write_iov")?;
                let transfer_read: FnTransferRead =
                    sym(lib_handle, c"virgl_renderer_transfer_read_iov")?;
                let export_blob: FnExportBlob =
                    sym(lib_handle, c"virgl_renderer_resource_export_blob")?;
                let get_map_info: FnGetMapInfo =
                    sym(lib_handle, c"virgl_renderer_resource_get_map_info")?;
                let ctx_create_fence: FnCtxCreateFence =
                    sym(lib_handle, c"virgl_renderer_context_create_fence")?;

                if let Ok(set_log) =
                    sym::<FnSetLogCallback>(lib_handle, c"virgl_set_log_callback")
                {
                    set_log(Some(virgl_log_cb), ptr::null_mut(), ptr::null());
                }

                let fences = Arc::new(FenceChannel::new()?);
                let cookie_raw = Box::into_raw(Box::new(fences.clone()));
                let mut cbs = Box::new(VirglRendererCallbacks {
                    version: 3,
                    write_fence: Some(noop_write_fence),
                    create_gl_context: ptr::null(),
                    destroy_gl_context: ptr::null(),
                    make_current: ptr::null(),
                    get_drm_fd: ptr::null(),
                    write_context_fence: Some(trampoline_write_context_fence),
                    get_server_fd: ptr::null(),
                    get_egl_display: ptr::null(),
                });

                let flags = VIRGL_RENDERER_THREAD_SYNC
                    | VIRGL_RENDERER_USE_EXTERNAL_BLOB
                    | VIRGL_RENDERER_VENUS
                    | VIRGL_RENDERER_NO_VIRGL
                    | VIRGL_RENDERER_ASYNC_FENCE_CB
                    | VIRGL_RENDERER_RENDER_SERVER;

                let rc = init(cookie_raw.cast(), flags, &mut *cbs);
                if rc != 0 {
                    drop(Box::from_raw(cookie_raw));
                    return Err(format!("virgl_renderer_init failed with {rc}"));
                }

                Ok(Self {
                    lib_handle,
                    cookie_raw,
                    fences,
                    cbs,
                    cleanup,
                    reset,
                    get_cap_set,
                    fill_caps,
                    ctx_create_with_flags,
                    ctx_destroy,
                    ctx_attach,
                    ctx_detach,
                    submit_cmd,
                    create_blob,
                    resource_unref,
                    attach_iov,
                    detach_iov,
                    transfer_write,
                    transfer_read,
                    export_blob,
                    get_map_info,
                    ctx_create_fence,
                })
            }
        })();

        if load_res.is_err() {
            unsafe { libc::dlclose(lib_handle) };
        }
        load_res
    }
}

impl Drop for VirglVenusBackend {
    fn drop(&mut self) {
        unsafe {
            (self.cleanup)(self.cookie_raw.cast());
            drop(Box::from_raw(self.cookie_raw));
            libc::dlclose(self.lib_handle);
        }
        let _ = &self.cbs;
    }
}

impl VenusBackend for VirglVenusBackend {
    fn fence_fd(&self) -> Option<&OwnedFd> {
        Some(&self.fences.event_fd)
    }

    fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
        self.fences.drain()
    }

    fn get_capset_info(&self, capset_id: u32) -> (u32, u32) {
        let mut max_ver = 0u32;
        let mut max_size = 0u32;
        unsafe {
            (self.get_cap_set)(capset_id, &mut max_ver, &mut max_size);
        }
        (max_ver, max_size)
    }

    fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]) {
        out.fill(0);
        unsafe {
            (self.fill_caps)(capset_id, version, out.as_mut_ptr().cast());
        }
    }

    fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32> {
        let name_ptr = if name.is_empty() {
            ptr::null()
        } else {
            name.as_ptr().cast()
        };
        let rc = unsafe {
            (self.ctx_create_with_flags)(ctx_id, ctx_flags, name.len() as u32, name_ptr)
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn ctx_destroy(&mut self, ctx_id: u32) {
        unsafe { (self.ctx_destroy)(ctx_id) };
    }

    fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32) {
        unsafe { (self.ctx_attach)(ctx_id as c_int, res_id as c_int) };
    }

    fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32) {
        unsafe { (self.ctx_detach)(ctx_id as c_int, res_id as c_int) };
    }

    fn submit_cmd(
        &mut self,
        ctx_id: u32,
        cmd_words: &[u32],
        _in_fences: &[u64],
    ) -> Result<(), i32> {
        // virglrenderer recommends 8-byte alignment to avoid an internal copy in Venus.
        let nwords = cmd_words.len();
        let mut aligned = vec![0u64; nwords.div_ceil(2)];
        unsafe {
            ptr::copy_nonoverlapping(
                cmd_words.as_ptr().cast::<u8>(),
                aligned.as_mut_ptr().cast::<u8>(),
                nwords * 4,
            );
        }
        let rc = unsafe {
            (self.submit_cmd)(aligned.as_mut_ptr().cast(), ctx_id as c_int, nwords as c_int)
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32> {
        let rc = unsafe { (self.create_blob)(args) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn resource_unref(&mut self, res_id: u32) {
        unsafe { (self.resource_unref)(res_id) };
    }

    fn attach_backing(
        &mut self,
        res_id: u32,
        iovecs: *const iovec,
        num_iovs: u32,
    ) -> Result<(), i32> {
        let rc = unsafe { (self.attach_iov)(res_id as c_int, iovecs, num_iovs as c_int) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn detach_backing(&mut self, res_id: u32) {
        unsafe { (self.detach_iov)(res_id as c_int, ptr::null_mut(), ptr::null_mut()) };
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
        let rc = unsafe {
            (self.transfer_write)(
                res_id,
                ctx_id,
                level as c_int,
                stride,
                layer_stride,
                box_,
                offset,
                ptr::null(),
                0,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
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
        let rc = unsafe {
            (self.transfer_read)(
                res_id,
                ctx_id,
                level,
                stride,
                layer_stride,
                box_,
                offset,
                ptr::null(),
                0,
            )
        };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
        let mut fd_type = 0u32;
        let mut raw_fd: c_int = -1;
        let rc = unsafe { (self.export_blob)(res_id, &mut fd_type, &mut raw_fd) };
        if rc != 0 || raw_fd < 0 {
            return Err(if rc != 0 { rc } else { -libc::EINVAL });
        }
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let ty = match fd_type {
            VIRGL_RENDERER_BLOB_FD_TYPE_DMABUF => BlobFdType::Dmabuf,
            VIRGL_RENDERER_BLOB_FD_TYPE_OPAQUE => BlobFdType::Opaque,
            VIRGL_RENDERER_BLOB_FD_TYPE_SHM => BlobFdType::Shm,
            _ => return Err(-libc::EINVAL),
        };
        Ok((ty, owned))
    }

    fn get_map_info(&self, res_id: u32) -> Result<u32, i32> {
        let mut info = 0u32;
        let rc = unsafe { (self.get_map_info)(res_id, &mut info) };
        if rc == 0 { Ok(info) } else { Err(rc) }
    }

    fn create_context_fence(
        &mut self,
        ctx_id: u32,
        flags: u32,
        ring_idx: u32,
        fence_id: u64,
    ) -> Result<(), i32> {
        let rc = unsafe { (self.ctx_create_fence)(ctx_id, flags, ring_idx, fence_id) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn reset(&mut self) {
        unsafe { (self.reset)() };
        let _ = self.fences.drain();
    }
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
