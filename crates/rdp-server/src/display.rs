use core::fmt;
use core::future::Future;
use core::num::{NonZeroU16, NonZeroUsize};

use bytes::Bytes;
pub use ironrdp_graphics::image_processing::PixelFormat;
pub use ironrdp_pdu::pointer::PointerPositionAttribute;

use crate::acceptor::DesktopSize;
use crate::error::Result;

/// 32bpp/24bpp rectangular region sent over slow/Fast-Path bitmap output.
#[derive(Clone)]
pub struct BitmapUpdate {
    pub x: u16,
    pub y: u16,
    pub width: NonZeroU16,
    pub height: NonZeroU16,
    pub format: PixelFormat,
    pub data: Bytes,
    pub stride: NonZeroUsize,
}

impl BitmapUpdate {
    /// Extract a sub-rectangle if it fits inside this bitmap update.
    #[must_use]
    pub fn sub(&self, x: u16, y: u16, width: NonZeroU16, height: NonZeroU16) -> Option<Self> {
        if x.checked_add(width.get())? > self.width.get()
            || y.checked_add(height.get())? > self.height.get()
        {
            return None;
        }
        let bpp = usize::from(self.format.bytes_per_pixel());
        let start = usize::from(y) * self.stride.get() + usize::from(x) * bpp;
        let end =
            start + usize::from(height.get() - 1) * self.stride.get() + usize::from(width.get()) * bpp;
        Some(Self {
            x: self.x + x,
            y: self.y + y,
            width,
            height,
            format: self.format,
            data: self.data.slice(start..end),
            stride: self.stride,
        })
    }
}

impl fmt::Debug for BitmapUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitmapUpdate")
            .field("x", &self.x)
            .field("y", &self.y)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("stride", &self.stride)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// 24bpp masked pointer sprite (AND/XOR masks).
#[derive(Debug, Clone)]
pub struct ColorPointer {
    pub cache_index: u16,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub and_mask: Vec<u8>,
    pub xor_mask: Vec<u8>,
}

/// 32bpp RGBA pointer sprite up to 96x96 (or 32x32 without LargePointer).
#[derive(Clone)]
pub struct RgbaPointer {
    pub cache_index: u16,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub data: Vec<u8>,
}

impl fmt::Debug for RgbaPointer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RgbaPointer")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("hot_x", &self.hot_x)
            .field("hot_y", &self.hot_y)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// 32bpp RGBA pointer sprite up to 384x384.
#[derive(Clone)]
pub struct LargePointer {
    pub cache_index: u16,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub data: Vec<u8>,
}

impl fmt::Debug for LargePointer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LargePointer")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("hot_x", &self.hot_x)
            .field("hot_y", &self.hot_y)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Outbound desktop or pointer update yielded by [`DisplayUpdates`].
#[derive(Debug, Clone)]
pub enum DisplayUpdate {
    Resize(DesktopSize),
    Bitmap(BitmapUpdate),
    PointerPosition(PointerPositionAttribute),
    ColorPointer(ColorPointer),
    RgbaPointer(RgbaPointer),
    LargePointer(LargePointer),
    HidePointer,
    DefaultPointer,
    CachedPointer(u16),
}

/// Async stream of display/pointer updates for a connected peer.
pub trait DisplayUpdates: Send {
    fn next_update(&mut self) -> impl Future<Output = Result<Option<DisplayUpdate>>> + Send;
}

/// Server-side desktop state and per-connection update stream factory.
pub trait DisplayHandler: Send {
    type Updates: DisplayUpdates;

    fn size(&mut self) -> impl Future<Output = DesktopSize> + Send;

    fn request_initial_size(
        &mut self,
        _size: DesktopSize,
    ) -> impl Future<Output = DesktopSize> + Send {
        self.size()
    }

    fn updates(&mut self) -> impl Future<Output = Result<Self::Updates>> + Send;
}
