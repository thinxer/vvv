use std::num::NonZeroU32;

pub const DEFAULT_AVG_BITRATE: NonZeroU32 = NonZeroU32::new(8_000_000).unwrap();

pub mod buffer;
pub mod display;
pub mod dmabuf;
mod driver;
pub mod hdr;
mod nv12;
pub mod overlay;
use anyhow::{Result, ensure};
pub use driver::alloc_stats;
use driver::*;
pub use nv12::{ColorSpace, Nv12Surface, Nv12Tile};

/// GPU-resident source image accepted by `to_nv12` and `fit` kernels.
#[derive(Clone, Copy, Debug)]
pub enum GpuSource {
    Linear {
        ptr: u64,
        pitch: u32,
        width: u32,
        height: u32,
        bgra: bool,
    },
    Texture {
        tex_obj: u64,
        width: u32,
        height: u32,
        bgra: bool,
    },
}

impl GpuSource {
    pub fn width(self) -> u32 {
        match self {
            Self::Linear { width, .. } | Self::Texture { width, .. } => width,
        }
    }

    pub fn height(self) -> u32 {
        match self {
            Self::Linear { height, .. } | Self::Texture { height, .. } => height,
        }
    }

    pub fn is_bgra(self) -> bool {
        match self {
            Self::Linear { bgra, .. } | Self::Texture { bgra, .. } => bgra,
        }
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
    pub fn device_ptr(&self) -> u64 {
        self.ptr
    }

    pub fn gpu_source(&self) -> GpuSource {
        GpuSource::Linear {
            ptr: self.ptr,
            pitch: self.pitch as u32,
            width: self.width.into(),
            height: self.height.into(),
            bgra: false,
        }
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
