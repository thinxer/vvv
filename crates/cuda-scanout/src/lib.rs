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
use driver::*;
pub use nv12::Nv12Tile;

/// Immutable device-local RGBA scanout frame owned by the receiver.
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
    fn allocate(w: u32, h: u32) -> Result<Self> {
        Self::allocate_with_scratch(w, h, overlay::SHADOW_BYTES)
    }
    fn allocate_with_scratch(w: u32, h: u32, scratch: usize) -> Result<Self> {
        ensure!(
            (1..=8192).contains(&w) && (1..=8192).contains(&h),
            "invalid scanout size"
        );
        let pitch = (w as usize * 4).next_multiple_of(256);
        let bytes = pitch * (h as usize).next_multiple_of(16) + scratch.max(overlay::SHADOW_BYTES);
        let d = driver()?;
        let _ctx = d.enter()?;
        let mut ptr = 0;
        unsafe {
            ok((d.alloc)(&mut ptr, bytes), "allocate")?;
        }
        let frame = Self {
            width: w as u16,
            height: h as u16,
            pitch,
            ptr,
        };
        unsafe {
            ok((d.zero)(ptr, 0, bytes), "clear padding")?;
            ok((d.sync)(), "clear completion")?;
        }
        Ok(frame)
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
        if let Ok(d) = driver() {
            if let Ok(_ctx) = d.enter() {
                unsafe {
                    (d.free)(self.ptr);
                }
            }
        }
    }
}
