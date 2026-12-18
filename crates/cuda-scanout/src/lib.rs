pub mod buffer;
pub mod dmabuf;
mod driver;
pub mod hdr;
mod nv12;
pub mod overlay;
use anyhow::{Result, ensure};
pub use driver::alloc_stats;
use driver::*;
pub use nv12::{ColorSpace, Nv12Surface, Yuv444Surface};

/// Backing storage for a GPU-resident source image accepted by `to_nv12` and `fit` kernels.
#[derive(Clone, Copy, Debug)]
pub enum GpuSourceData {
    Linear { ptr: u64, pitch: u32 },
    Texture { tex: u64 },
}

/// GPU-resident source image (pitch-linear device memory or block-linear `CUtexObject`)
/// accepted by `to_nv12` and `fit` kernels.
#[derive(Clone, Copy, Debug)]
pub struct GpuSource {
    pub data: GpuSourceData,
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
}

impl GpuSource {
    pub fn linear(ptr: u64, pitch: u32, width: u32, height: u32, bgra: bool) -> Self {
        Self {
            data: GpuSourceData::Linear { ptr, pitch },
            width,
            height,
            bgra,
        }
    }

    pub fn texture(tex: u64, width: u32, height: u32, bgra: bool) -> Self {
        Self {
            data: GpuSourceData::Texture { tex },
            width,
            height,
            bgra,
        }
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }

    pub fn is_bgra(self) -> bool {
        self.bgra
    }
}

/// Device-local RGBA scanout/canvas surface owned by the receiver.
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pitch: usize,
    ptr: u64,
}
impl Frame {
    fn region(&self, rect: vvv_desktop::Rect) -> Result<(usize, usize, usize)> {
        ensure!(
            rect.width > 0
                && rect.height > 0
                && rect.x.saturating_add(rect.width) <= u32::from(self.width)
                && rect.y.saturating_add(rect.height) <= u32::from(self.height),
            "invalid canvas region"
        );
        Ok((
            rect.y as usize * self.pitch + rect.x as usize * 4,
            rect.width as usize,
            rect.height as usize,
        ))
    }

    /// Upload tightly packed RGBA pixels into a pitched device canvas.
    pub fn upload_rgba(&mut self, rect: vvv_desktop::Rect, pixels: &[u8]) -> Result<()> {
        let (offset, width, height) = self.region(rect)?;
        ensure!(pixels.len() == width * height * 4, "wrong RGBA length");
        let d = driver()?;
        let _ctx = d.enter()?;
        let copy = Copy2D {
            src: CopySide {
                kind: 1,
                host: pixels.as_ptr() as usize,
                pitch: width * 4,
                ..Default::default()
            },
            dst: CopySide {
                kind: 2,
                device: self.ptr + offset as u64,
                pitch: self.pitch,
                ..Default::default()
            },
            width: width * 4,
            height,
        };
        unsafe { ok((d.copy)(&copy), "upload canvas") }
    }

    pub fn device_ptr(&self) -> u64 {
        self.ptr
    }

    pub fn gpu_source(&self) -> GpuSource {
        GpuSource::linear(
            self.ptr,
            self.pitch as u32,
            self.width.into(),
            self.height.into(),
            false,
        )
    }

    pub fn allocate(w: u32, h: u32) -> Result<Self> {
        ensure!(
            (1..=8192).contains(&w) && (1..=8192).contains(&h),
            "invalid scanout size"
        );
        let pitch = (w as usize * 4).next_multiple_of(256);
        let bytes = pitch * h as usize;
        let d = driver()?;
        let _ctx = d.enter()?;
        let ptr = d.alloc_mem(bytes)?;
        Ok(Self {
            width: w as u16,
            height: h as u16,
            pitch,
            ptr,
        })
    }

    fn read_pixels(&self) -> Result<Vec<u8>> {
        let row = self.width as usize * 4;
        let mut data = vec![0; row * self.height as usize];
        let d = driver()?;
        let _ctx = d.enter()?;
        let copy = Copy2D {
            src: CopySide {
                kind: 2,
                device: self.ptr,
                pitch: self.pitch,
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
            ok((d.copy)(&copy), "bitmap readback")?;
        }
        Ok(data)
    }

    pub fn bgra(&self) -> Result<Vec<u8>> {
        let mut data = self.read_pixels()?;
        for px in data.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Ok(data)
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        if let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.ptr);
        }
    }
}
