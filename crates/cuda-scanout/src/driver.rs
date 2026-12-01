// Linux CUDA driver ABI. Load lazily so bitmap-only receivers need no CUDA installation.
use anyhow::{Result, ensure};
use libloading::Library;
use std::{
    ffi::{OsStr, c_void},
    mem::{offset_of, size_of},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

pub const CU_RESOURCE_TYPE_ARRAY: u32 = 0;
pub const CU_TR_ADDRESS_MODE_CLAMP: u32 = 1;
pub const CU_TR_FILTER_MODE_POINT: u32 = 0;
pub const CU_TRSF_READ_AS_INTEGER: u32 = 1;
pub const CU_EXTERNAL_MEMORY_HANDLE_TYPE_DMABUF_FD: u32 = 9;

#[repr(C)]
#[derive(Default)]
pub struct CopySide {
    pub x: usize,
    pub y: usize,
    pub kind: u32,
    pub host: usize,
    pub device: u64,
    pub array: usize,
    pub pitch: usize,
}
#[repr(C)]
pub struct Copy2D {
    pub src: CopySide,
    pub dst: CopySide,
    pub width: usize,
    pub height: usize,
}
#[repr(C)]
#[derive(Default)]
pub struct EglFrame {
    pub array: [usize; 3],
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub pitch: u32,
    pub plane_count: u32,
    pub num_channels: u32,
    pub frame_type: i32,
    pub egl_color_format: i32,
    pub cu_format: i32,
}
#[repr(C)]
pub struct ResourceDesc {
    pub res_type: u32,
    pub res: [usize; 16],
    pub flags: u32,
}
impl Default for ResourceDesc {
    fn default() -> Self {
        Self {
            res_type: 0,
            res: [0; 16],
            flags: 0,
        }
    }
}
#[repr(C)]
#[derive(Default)]
pub struct TextureDesc {
    pub address_mode: [u32; 3],
    pub filter_mode: u32,
    pub flags: u32,
    pub max_anisotropy: u32,
    pub mipmap_filter_mode: u32,
    pub mipmap_level_bias: f32,
    pub min_mipmap_level_clamp: f32,
    pub max_mipmap_level_clamp: f32,
    pub border_color: [f32; 4],
    pub reserved: [i32; 12],
}

#[repr(C)]
#[derive(Default)]
pub struct ExternalMemoryHandleDesc {
    pub handle_type: u32,
    pub _pad0: u32,
    pub fd: i32,
    pub _pad1: i32,
    pub _pad2: u64,
    pub size: u64,
    pub flags: u32,
    pub reserved: [u32; 16],
}
#[repr(C)]
#[derive(Default)]
pub struct ExternalMemoryBufferDesc {
    pub offset: u64,
    pub size: u64,
    pub flags: u32,
    pub reserved: [u32; 16],
}

const _: () = {
    assert!(size_of::<ResourceDesc>() == 144);
    assert!(offset_of!(ResourceDesc, res) == 8);
    assert!(offset_of!(ResourceDesc, flags) == 136);
    assert!(size_of::<TextureDesc>() == 104);
    assert!(offset_of!(TextureDesc, filter_mode) == 12);
    assert!(offset_of!(TextureDesc, flags) == 16);
    assert!(size_of::<ExternalMemoryHandleDesc>() == 104);
    assert!(offset_of!(ExternalMemoryHandleDesc, fd) == 8);
    assert!(offset_of!(ExternalMemoryHandleDesc, size) == 24);
    assert!(offset_of!(ExternalMemoryHandleDesc, flags) == 32);
    assert!(offset_of!(ExternalMemoryHandleDesc, reserved) == 36);
    assert!(size_of::<ExternalMemoryBufferDesc>() == 88);
    assert!(offset_of!(ExternalMemoryBufferDesc, size) == 8);
    assert!(offset_of!(ExternalMemoryBufferDesc, flags) == 16);
    assert!(offset_of!(ExternalMemoryBufferDesc, reserved) == 20);
};

macro_rules! driver {
    ($($field:ident : $symbol:literal ($($arg:ty),*)),+ $(,)?) => {
        pub struct Driver {
            _library: Library, context: usize,
            $(pub $field: unsafe extern "C" fn($($arg),*) -> i32,)+
        }
        impl Driver {
            fn load() -> Result<Self> {
                unsafe {
                    let lib = Library::new("libcuda.so.1")?;
                    let init = lib.get::<unsafe extern "C" fn(u32)->i32>(b"cuInit")?;
                    ok(init(0), "init")?;
                    let mut driver = Driver {
                        $($field: *lib.get($symbol.as_bytes())?,)+
                        context: 0, _library: lib,
                    };
                    let retain = driver._library.get::<unsafe extern "C" fn(*mut usize,i32)->i32>(b"cuDevicePrimaryCtxRetain")?;
                    ok(retain(&mut driver.context,0), "retain primary context")?;
                    Ok(driver)
                }
            }
        }
    }
}
driver! {
    push:"cuCtxPushCurrent_v2"(usize), pop:"cuCtxPopCurrent_v2"(*mut usize),
    alloc:"cuMemAlloc_v2"(*mut u64,usize), free:"cuMemFree_v2"(u64),
    htod:"cuMemcpyHtoD_v2"(u64,*const c_void,usize),
    sync:"cuCtxSynchronize"(),
    import_ext_mem:"cuImportExternalMemory"(*mut usize,*const ExternalMemoryHandleDesc),
    ext_mem_map_buf:"cuExternalMemoryGetMappedBuffer"(*mut u64,usize,*const ExternalMemoryBufferDesc),
    destroy_ext_mem:"cuDestroyExternalMemory"(usize),
    unregister:"cuGraphicsUnregisterResource"(usize),
    egl_register:"cuGraphicsEGLRegisterImage"(*mut usize,*mut c_void,u32),
    egl_frame:"cuGraphicsResourceGetMappedEglFrame"(*mut EglFrame,usize,u32,u32),
    tex_create:"cuTexObjectCreate"(*mut u64,*const ResourceDesc,*const TextureDesc,*const c_void),
    tex_destroy:"cuTexObjectDestroy"(u64),
    load_module:"cuModuleLoadData"(*mut usize,*const u8),
    function:"cuModuleGetFunction"(*mut usize,usize,*const u8),
    launch:"cuLaunchKernel"(usize,u32,u32,u32,u32,u32,u32,u32,usize,*mut *mut c_void,*mut *mut c_void),
    copy:"cuMemcpy2D_v2"(*const Copy2D),
}

static ALLOC_COUNT: AtomicU64 = AtomicU64::new(0);
static FREE_COUNT: AtomicU64 = AtomicU64::new(0);

fn log_cuda_alloc() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("VVV_LOG_CUDA_ALLOC").as_deref() == Some(OsStr::new("1")))
}

/// Cumulative `(allocations, frees)` executed via `cuMemAlloc_v2` / `cuMemFree_v2`.
pub fn alloc_stats() -> (u64, u64) {
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        FREE_COUNT.load(Ordering::Relaxed),
    )
}

pub fn ok(code: i32, op: &str) -> Result<()> {
    ensure!(code == 0, "CUDA {op} returned {code}");
    Ok(())
}
pub fn driver() -> Result<&'static Driver> {
    static INSTANCE: OnceLock<Result<Driver, String>> = OnceLock::new();
    INSTANCE
        .get_or_init(|| Driver::load().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))
}
impl Driver {
    pub fn enter(&self) -> Result<Guard<'_>> {
        unsafe {
            ok((self.push)(self.context), "push context")?;
        }
        Ok(Guard(self))
    }

    pub fn alloc_mem(&self, bytes: usize) -> Result<u64> {
        let mut ptr = 0;
        unsafe {
            ok((self.alloc)(&mut ptr, bytes), "allocate")?;
        }
        let n = ALLOC_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if log_cuda_alloc() {
            eprintln!("cuda_alloc count={n} bytes={bytes}");
        }
        Ok(ptr)
    }

    pub fn free_mem(&self, ptr: u64) {
        if ptr == 0 {
            return;
        }
        unsafe {
            (self.free)(ptr);
        }
        let n = FREE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if log_cuda_alloc() {
            eprintln!("cuda_free count={n}");
        }
    }
}
pub struct Guard<'a>(&'a Driver);
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.0.pop)(&mut 0);
        }
    }
}
