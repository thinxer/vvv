// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
use std::sync::Arc;

pub type FrameSourceFactory = Arc<dyn Fn() -> anyhow::Result<Box<dyn FrameSource>> + Send + Sync>;
pub type CursorSourceFactory = Arc<dyn Fn() -> Box<dyn CursorSource> + Send + Sync>;
pub type FrameUpdates = tokio::sync::watch::Receiver<u64>;

/// Pixels are `0x00RRGGBB`, row-major, `width * height` long.
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
}

pub trait FrameSource: Send {
    fn size(&self) -> (u16, u16);
    /// Advance to the next frame. Returns false if nothing changed.
    fn advance(&mut self) -> bool;
    fn frame(&self) -> &Frame;
    /// Optional change notification channel used for event-driven RFB updates.
    fn frame_updates(&self) -> Option<FrameUpdates> {
        None
    }
    /// Regions changed by the last `advance` that returned true, as (x, y, w, h).
    fn damage(&self) -> Vec<(u16, u16, u16, u16)> {
        let (w, h) = self.size();
        vec![(0, 0, w, h)]
    }
}

pub struct BlankFrame {
    frame: Frame,
}

impl BlankFrame {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            frame: Frame {
                width,
                height,
                pixels: vec![0; width as usize * height as usize],
            },
        }
    }
}

impl FrameSource for BlankFrame {
    fn size(&self) -> (u16, u16) {
        (self.frame.width, self.frame.height)
    }

    fn advance(&mut self) -> bool {
        false
    }

    fn frame(&self) -> &Frame {
        &self.frame
    }
}

/// Cursor pixels are `0xAARRGGBB`, straight (not premultiplied) alpha.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImage {
    /// Changes whenever the image changes.
    pub serial: u64,
    pub width: u16,
    pub height: u16,
    pub hotspot: (u16, u16),
    pub pixels: Vec<u32>,
}

pub trait CursorSource: Send + Sync {
    fn refresh(&mut self) {}
    fn image(&self) -> Option<&CursorImage>;
    /// Server-driven position, if the server moved the cursor itself.
    fn position(&self) -> Option<(u16, u16)>;
}

/// A black arrow with a white outline.
pub struct TestCursor {
    image: CursorImage,
}

impl Default for TestCursor {
    fn default() -> Self {
        const W: usize = 12;
        const H: usize = 19;
        let mut pixels = vec![0u32; W * H];
        for y in 0..H {
            let len = if y < 12 { y + 1 } else { 0 };
            for x in 0..len.min(W) {
                let edge = x == 0 || x + 1 == len || y == 11;
                pixels[y * W + x] = if edge { 0xffffffff } else { 0xff000000 };
            }
        }
        for y in 12..H {
            let x0 = 4 + (y - 12) / 2;
            for x in x0..(x0 + 3).min(W) {
                let edge = x == x0 || x == x0 + 2 || y + 1 == H;
                pixels[y * W + x] = if edge { 0xffffffff } else { 0xff000000 };
            }
        }
        Self {
            image: CursorImage {
                serial: 1,
                width: W as u16,
                height: H as u16,
                hotspot: (0, 0),
                pixels,
            },
        }
    }
}

impl CursorSource for TestCursor {
    fn image(&self) -> Option<&CursorImage> {
        Some(&self.image)
    }

    fn position(&self) -> Option<(u16, u16)> {
        None
    }
}
