//! Shared geometry and pixels for the GPU and bitmap display paths.
use super::{Frame, GpuSource, GpuSourceData, driver::*};
use anyhow::Result;
use std::{
    ffi::c_void,
    sync::{Arc, Mutex, OnceLock},
};

use vvv_desktop::take_control::{BUTTON_X, BUTTON_Y, HEIGHT, LABEL, label_width};

#[derive(Clone, Copy)]
enum Corner {
    LowerLeft,
    UpperLeft,
    UpperRight,
    LowerRight,
}

impl Corner {
    fn clockwise(self) -> Self {
        match self {
            Self::LowerLeft => Self::UpperLeft,
            Self::UpperLeft => Self::UpperRight,
            Self::UpperRight => Self::LowerRight,
            Self::LowerRight => Self::LowerLeft,
        }
    }
}

struct GpuBitmap {
    ptr: u64,
}

impl Drop for GpuBitmap {
    fn drop(&mut self) {
        if let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.ptr);
        }
    }
}

/// Straight-alpha RGBA pixels with a lazy, reusable device copy.
pub struct OverlayBitmap {
    width: usize,
    pixels: Box<[u8]>,
    gpu: OnceLock<Result<GpuBitmap, String>>,
}

#[derive(Clone)]
pub struct Stamp {
    corner: Corner,
    data: Arc<OverlayBitmap>,
}

impl Stamp {
    fn label(text: &str, background: [u8; 4]) -> Self {
        let width = label_width(text);
        let mut pixels = background.repeat(width * HEIGHT);
        for (i, c) in text.bytes().enumerate() {
            for (col, bits) in glyph(c).iter().enumerate() {
                for row in 0..7 {
                    if bits & (1 << row) == 0 {
                        continue;
                    }
                    for dy in 0..2 {
                        let j = ((9 + row * 2 + dy) * width + 10 + i * 12 + col * 2) * 4;
                        pixels[j..j + 8].fill(255);
                    }
                }
            }
        }
        Self {
            corner: Corner::LowerLeft,
            data: Arc::new(OverlayBitmap::new(width, pixels)),
        }
    }

    pub fn status(protocol: &str, count: usize) -> Self {
        Self::label(
            &format!(
                "{} IN CONTROL | {} VIEWERS",
                protocol.to_ascii_uppercase(),
                count
            ),
            [38, 46, 58, 184],
        )
    }

    pub fn button() -> &'static Self {
        static BUTTON: OnceLock<Stamp> = OnceLock::new();
        BUTTON.get_or_init(|| Self::label(LABEL, [25, 94, 177, 255]))
    }

    pub fn hit(x: i32, y: i32) -> bool {
        vvv_desktop::take_control::hit(x, y)
    }

    pub fn avoids(&self, w: usize, h: usize, pointer: Option<(i32, i32)>) -> bool {
        let Some((px, py)) = pointer else { return true };
        let (x, y, rw, rh) = self.rect(w, h, true);
        let margin = 20;
        !(px >= x as i32 - margin
            && px < (x + rw) as i32 + margin
            && py >= y as i32 - margin
            && py < (y + rh) as i32 + margin)
    }

    pub fn next_clear_corner(&self, w: usize, h: usize, pointer: Option<(i32, i32)>) -> Self {
        self.next_corner(w, h, pointer, false)
    }

    /// A composed observer frame already contains the Take Control button.
    /// Keep the status badge clear of it, including on narrow displays.
    pub fn place_status(
        self: Arc<Self>,
        w: usize,
        h: usize,
        pointer: Option<(i32, i32)>,
        observer: bool,
    ) -> Arc<Self> {
        if self.avoids(w, h, pointer) && (!observer || self.clears_button(w, h)) {
            self
        } else {
            Arc::new(self.next_corner(w, h, pointer, observer))
        }
    }

    fn clears_button(&self, w: usize, h: usize) -> bool {
        let (x, y, _, _) = self.rect(w, h, true);
        x >= BUTTON_X + label_width(LABEL) || y >= BUTTON_Y + HEIGHT
    }

    fn next_corner(&self, w: usize, h: usize, pointer: Option<(i32, i32)>, observer: bool) -> Self {
        let mut next = self.clone();
        let mut fallback = self.clone();
        for _ in 0..3 {
            next.corner = next.corner.clockwise();
            if observer && !next.clears_button(w, h) {
                continue;
            }
            if next.avoids(w, h, pointer) {
                return next;
            }
            if observer && !fallback.clears_button(w, h) {
                fallback.corner = next.corner;
            }
        }
        fallback
    }

    pub(crate) fn width(&self) -> usize {
        self.data.width
    }

    pub(crate) fn rect(&self, w: usize, h: usize, status: bool) -> (usize, usize, usize, usize) {
        let left = BUTTON_X.min(w);
        let top = BUTTON_Y.min(h);
        let right = w.saturating_sub(self.data.width + 12);
        let bottom = h.saturating_sub(HEIGHT + 12);
        let (x, y) = if status {
            match self.corner {
                Corner::LowerLeft => (left, bottom),
                Corner::UpperLeft => (left, top),
                Corner::UpperRight => (right, top),
                Corner::LowerRight => (right, bottom),
            }
        } else {
            (left, top)
        };
        (x, y, self.data.width.min(w - x), HEIGHT.min(h - y))
    }

    pub(crate) fn gpu_ptr(&self) -> Result<u64> {
        self.data.gpu_ptr()
    }
}

impl OverlayBitmap {
    pub fn new(width: usize, pixels: Vec<u8>) -> Self {
        assert!(width > 0 && !pixels.is_empty() && pixels.len().is_multiple_of(width * 4));
        Self {
            width,
            pixels: pixels.into(),
            gpu: OnceLock::new(),
        }
    }

    fn height(&self) -> usize {
        self.pixels.len() / (self.width * 4)
    }

    /// Blend over the last rows of a tightly packed, same-width RGBA preview.
    pub fn blend_bottom(&self, tile: &mut [u8]) {
        let offset = tile.len() - self.pixels.len();
        for (dst, src) in tile[offset..]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.pixels.as_chunks::<4>().0)
        {
            let a = u32::from(src[3]);
            for k in 0..3 {
                dst[k] =
                    ((u32::from(src[k]) * a + u32::from(dst[k]) * (255 - a) + 127) / 255) as u8;
            }
            dst[3] = 255;
        }
    }

    fn gpu_ptr(&self) -> Result<u64> {
        let res = self.gpu.get_or_init(|| {
            (|| -> Result<GpuBitmap> {
                let d = driver()?;
                let _ctx = d.enter()?;
                let ptr = d.alloc_mem(self.pixels.len())?;
                let upload = unsafe {
                    ok(
                        (d.htod)(ptr, self.pixels.as_ptr().cast(), self.pixels.len()),
                        "upload stamp bitmap",
                    )
                    .and_then(|_| ok((d.sync)(), "finish stamp upload"))
                };
                if let Err(err) = upload {
                    d.free_mem(ptr);
                    return Err(err);
                }
                Ok(GpuBitmap { ptr })
            })()
            .map_err(|e| format!("{e:#}"))
        });
        res.as_ref()
            .map(|b| b.ptr)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

impl Stamp {
    pub fn draw_bitmap(&self, data: &mut [u8], w: usize, h: usize, status: bool) {
        let (x, y, rw, rh) = self.rect(w, h, status);
        for row in 0..rh {
            let start = ((y + row) * w + x) * 4;
            for (dst, src) in data[start..start + rw * 4]
                .chunks_exact_mut(4)
                .zip(self.data.pixels[row * self.data.width * 4..].chunks_exact(4))
            {
                let a = u32::from(src[3]);
                for k in 0..3 {
                    dst[k] = ((u32::from(src[2 - k]) * a + u32::from(dst[k]) * (255 - a) + 127)
                        / 255) as u8;
                }
                dst[3] = 255;
            }
        }
    }
}

// Five columns per glyph, low bit at the top. Full uppercase ASCII A-Z, 0-9, and basic punctuation.
pub fn glyph(c: u8) -> [u8; 5] {
    match c.to_ascii_uppercase() {
        b'A' => [126, 17, 17, 17, 126],
        b'B' => [127, 73, 73, 73, 54],
        b'C' => [62, 65, 65, 65, 34],
        b'D' => [127, 65, 65, 34, 28],
        b'E' => [127, 73, 73, 73, 65],
        b'F' => [127, 9, 9, 9, 1],
        b'G' => [62, 65, 73, 73, 122],
        b'H' => [127, 8, 8, 8, 127],
        b'I' => [0, 65, 127, 65, 0],
        b'J' => [32, 64, 65, 63, 1],
        b'K' => [127, 8, 20, 34, 65],
        b'L' => [127, 64, 64, 64, 64],
        b'M' => [127, 2, 12, 2, 127],
        b'N' => [127, 2, 4, 8, 127],
        b'O' => [62, 65, 65, 65, 62],
        b'P' => [127, 9, 9, 9, 6],
        b'Q' => [62, 65, 81, 33, 94],
        b'R' => [127, 9, 25, 41, 70],
        b'S' => [38, 73, 73, 73, 50],
        b'T' => [1, 1, 127, 1, 1],
        b'U' => [63, 64, 64, 64, 63],
        b'V' => [31, 32, 64, 32, 31],
        b'W' => [63, 64, 56, 64, 63],
        b'X' => [99, 20, 8, 20, 99],
        b'Y' => [7, 8, 112, 8, 7],
        b'Z' => [97, 81, 73, 69, 67],
        b'|' => [0, 0, 127, 0, 0],
        b'-' => [8, 8, 8, 8, 8],
        b'_' => [64; 5],
        b':' => [0, 54, 54, 0, 0],
        b'.' => [0, 96, 96, 0, 0],
        b'/' => [32, 16, 8, 4, 2],
        b'0' => [62, 81, 73, 69, 62],
        b'1' => [0, 66, 127, 64, 0],
        b'2' => [66, 97, 81, 73, 70],
        b'3' => [33, 65, 69, 75, 49],
        b'4' => [24, 20, 18, 127, 16],
        b'5' => [39, 69, 69, 69, 57],
        b'6' => [60, 74, 73, 73, 48],
        b'7' => [1, 113, 9, 5, 3],
        b'8' => [54, 73, 73, 73, 54],
        b'9' => [6, 73, 73, 41, 30],
        _ => [0; 5],
    }
}

pub fn viewport(sw: usize, sh: usize, w: usize, h: usize) -> (usize, usize, usize, usize) {
    let (fw, fh) = if sw * h > sh * w {
        (w, (sh * w / sw).max(1))
    } else {
        ((sw * h / sh).max(1), h)
    };
    ((w - fw) / 2, (h - fh) / 2, fw, fh)
}

pub use vvv_desktop::ObserverCursor;

#[cfg(test)]
fn fit_bitmap(src: &[u8], stride: usize, sw: usize, sh: usize, w: usize, h: usize) -> Vec<u8> {
    fit_bitmap_with_cursor(src, stride, sw, sh, w, h, None)
}
pub fn fit_bitmap_with_cursor(
    src: &[u8],
    stride: usize,
    sw: usize,
    sh: usize,
    w: usize,
    h: usize,
    cursor: Option<&ObserverCursor>,
) -> Vec<u8> {
    fit_bitmap_view(src, stride, (sw, sh), (w, h), cursor, true)
}

pub fn fit_bitmap_view(
    src: &[u8],
    stride: usize,
    (sw, sh): (usize, usize),
    (w, h): (usize, usize),
    cursor: Option<&ObserverCursor>,
    observer: bool,
) -> Vec<u8> {
    let cursor = cursor.filter(|c| c.valid());
    let mut dst = [24, 19, 16, 255].repeat(w * h);
    let (left, top, fw, fh) = viewport(sw, sh, w, h);
    for y in 0..fh {
        for x in 0..fw {
            let from = y * sh / fh * stride + x * sw / fw * 4;
            let to = ((top + y) * w + left + x) * 4;
            dst[to..to + 4].copy_from_slice(&src[from..from + 4]);
            if let Some(c) = cursor {
                let cx = (x * sw / fw) as i64 - i64::from(c.position.0) + i64::from(c.hotspot.0);
                let cy = (y * sh / fh) as i64 - i64::from(c.position.1) + i64::from(c.hotspot.1);
                if (0..i64::from(c.width)).contains(&cx) && (0..i64::from(c.height)).contains(&cy) {
                    let rgba = c.pixels[cy as usize * usize::from(c.width) + cx as usize];
                    let a = rgba >> 24;
                    for k in 0..3 {
                        let fg = (rgba >> (8 * k)) & 255;
                        dst[to + k] =
                            ((fg * a + u32::from(dst[to + k]) * (255 - a) + 127) / 255) as u8;
                    }
                }
            }
        }
    }
    if observer {
        Stamp::button().draw_bitmap(&mut dst, w, h, false);
    }
    dst
}

#[derive(Clone, Copy)]
struct FitKernels {
    linear: usize,
    tex: usize,
    fade: usize,
}

fn kernels() -> Result<FitKernels> {
    static KERNELS: OnceLock<Result<FitKernels, String>> = OnceLock::new();
    KERNELS
        .get_or_init(|| {
            (|| -> Result<_> {
                let d = driver()?;
                let _ctx = d.enter()?;
                let mut module = 0;
                let mut linear = 0;
                let mut tex = 0;
                let mut fade = 0;
                unsafe {
                    ok(
                        (d.load_module)(
                            &mut module,
                            concat!(include_str!("fit.ptx"), "\0").as_ptr(),
                        ),
                        "load presentation kernels",
                    )?;
                    ok(
                        (d.function)(&mut linear, module, c"fit_linear".as_ptr().cast()),
                        "find fit_linear kernel",
                    )?;
                    ok(
                        (d.function)(&mut tex, module, c"fit_tex".as_ptr().cast()),
                        "find fit_tex kernel",
                    )?;
                    ok(
                        (d.function)(&mut fade, module, c"fade_grid".as_ptr().cast()),
                        "find fade_grid kernel",
                    )?;
                }
                Ok(FitKernels { linear, tex, fade })
            })()
            .map_err(|e| e.to_string())
        })
        .as_ref()
        .copied()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Recycle only unreferenced surfaces. A video encoder or RFB reader may still
/// be using the previous frame while the next one is being composed.
#[derive(Default)]
pub struct CanvasPool(Vec<ObserverCanvas>);

impl CanvasPool {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn acquire(&mut self, size: (u16, u16)) -> Result<(&mut ObserverCanvas, bool)> {
        if self.0.first().is_some_and(|c| c.size() != size) {
            self.clear();
        }
        if let Some(i) = self
            .0
            .iter()
            .position(|c| Arc::strong_count(c.frame()) == 1)
        {
            return Ok((&mut self.0[i], false));
        }
        if self.0.len() == 3 {
            self.0.remove(0);
        }
        self.0.push(ObserverCanvas::new(size.0, size.1)?);
        Ok((self.0.last_mut().unwrap(), true))
    }
}

/// Persistent reusable GPU canvas for observer composition (zero per-frame CUDA allocation).
pub struct ObserverCanvas {
    // The grid may recycle a different canvas on each render. Remember
    // exactly which immutable frames are painted here without holding leases.
    pub(crate) grid_tiles: Vec<(vvv_desktop::Rect, std::sync::Weak<crate::buffer::DmabufBuffer>)>,
    frame: Arc<Mutex<Frame>>,
    cursor_ptr: u64,
    cursor_cap: usize,
    cursor_serial: Option<u64>,
}

impl ObserverCanvas {
    pub fn new(w: u16, h: u16) -> Result<Self> {
        Ok(Self {
            grid_tiles: Vec::new(),
            frame: Arc::new(Mutex::new(Frame::allocate(w.into(), h.into())?)),
            cursor_ptr: 0,
            cursor_cap: 0,
            cursor_serial: None,
        })
    }

    pub fn size(&self) -> (u16, u16) {
        let frame = self.frame.lock().unwrap();
        (frame.width, frame.height)
    }

    pub fn frame(&self) -> &Arc<Mutex<Frame>> {
        &self.frame
    }

    #[cfg(test)]
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        self.frame.lock().unwrap().bgra()
    }

    pub fn fit(
        &mut self,
        src: GpuSource,
        badge: Option<&Stamp>,
        cursor: Option<&ObserverCursor>,
    ) -> Result<()> {
        self.draw(src, badge, cursor, None, None)
    }

    /// Replace a rectangular part of the canvas with an aspect-fitted preview.
    /// The existing fit kernels support a pitched subregion and null overlays.
    pub fn preview(&mut self, src: GpuSource, rect: vvv_desktop::Rect) -> Result<()> {
        self.preview_with_overlay(src, rect, None)
    }

    pub fn preview_with_overlay(
        &mut self,
        src: GpuSource,
        rect: vvv_desktop::Rect,
        overlay: Option<&OverlayBitmap>,
    ) -> Result<()> {
        self.draw(src, None, None, Some(rect), overlay)
    }

    /// Copy a linear picker canvas, dimming toward the letterbox color.
    pub fn fade_grid(&mut self, src: GpuSource, fade: u16) -> Result<()> {
        let GpuSourceData::Linear { mut ptr, pitch } = src.data else {
            anyhow::bail!("expected a linear picker canvas");
        };
        let frame = self.frame.lock().unwrap();
        let (mut w, mut h) = (u32::from(frame.width), u32::from(frame.height));
        anyhow::ensure!(
            !src.bgra && (src.width, src.height) == (w, h) && fade <= 256,
            "invalid picker canvas"
        );
        let mut src_pitch = pitch / 4;
        let mut dst = frame.device_ptr();
        let mut dst_pitch = (frame.pitch / 4) as u32;
        let mut fade = u32::from(fade);
        let mut args = [
            (&raw mut ptr).cast(),
            (&raw mut src_pitch).cast(),
            (&raw mut dst).cast(),
            (&raw mut dst_pitch).cast(),
            (&raw mut w).cast(),
            (&raw mut h).cast(),
            (&raw mut fade).cast(),
        ];
        let d = driver()?;
        let _ctx = d.enter()?;
        unsafe {
            ok(
                (d.launch)(
                    kernels()?.fade,
                    w.div_ceil(16),
                    h.div_ceil(16),
                    1,
                    16,
                    16,
                    1,
                    0,
                    0,
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                ),
                "fade picker",
            )?;
            ok((d.sync)(), "finish picker fade")
        }
    }

    fn draw(
        &mut self,
        src: GpuSource,
        badge: Option<&Stamp>,
        cursor: Option<&ObserverCursor>,
        preview: Option<vvv_desktop::Rect>,
        overlay: Option<&OverlayBitmap>,
    ) -> Result<()> {
        let d = driver()?;
        let _ctx = d.enter()?;
        let cursor = cursor.filter(|c| c.valid() && !c.pixels.is_empty());
        let (mut shape, mut cx, mut cy, mut cw, mut ch) = (0u64, 0i32, 0i32, 0i32, 0i32);
        if let Some(c) = cursor {
            let need = c.pixels.len() * 4;
            if need > self.cursor_cap {
                if self.cursor_ptr != 0 {
                    d.free_mem(self.cursor_ptr);
                    self.cursor_ptr = 0;
                    self.cursor_cap = 0;
                    self.cursor_serial = None;
                }
                self.cursor_ptr = d.alloc_mem(need)?;
                self.cursor_cap = need;
            }
            if self.cursor_serial != Some(c.serial) {
                unsafe {
                    ok(
                        (d.htod)(self.cursor_ptr, c.pixels.as_ptr().cast(), need),
                        "upload observer cursor",
                    )?;
                }
                self.cursor_serial = Some(c.serial);
            }
            shape = self.cursor_ptr;
            cx = c.position.0.saturating_sub(c.hotspot.0.into());
            cy = c.position.1.saturating_sub(c.hotspot.1.into());
            cw = c.width.into();
            ch = c.height.into();
        }

        let (sw, sh) = (src.width() as usize, src.height() as usize);
        let (mut badge_ptr, mut bx, mut by, mut bw, mut bh, mut badge_stride) =
            (0u64, 0i32, 0i32, 0i32, 0i32, 0i32);
        if let Some(stamp) = badge {
            let (rx, ry, rw, rh) = stamp.rect(sw, sh, true);
            if rw > 0 && rh > 0 {
                badge_ptr = stamp.gpu_ptr()?;
                bx = rx as i32;
                by = ry as i32;
                bw = rw as i32;
                bh = rh as i32;
                badge_stride = stamp.width() as i32;
            }
        }

        let frame = self.frame.lock().unwrap();
        let (offset, w, h) = if let Some(rect) = preview {
            frame.region(rect)?
        } else {
            (0, usize::from(frame.width), usize::from(frame.height))
        };
        // The button layer is in destination coordinates, after aspect fitting.
        let (btn_ptr, (btn_x, btn_y, btn_w, btn_h), stride) = if let Some(strip) = overlay {
            let rows = strip.height();
            anyhow::ensure!(strip.width == w && rows <= h, "invalid preview overlay");
            (strip.gpu_ptr()?, (0, h - rows, w, rows), w)
        } else if preview.is_some() {
            (0, (0, 0, 0, 0), 0)
        } else {
            let button = Stamp::button();
            let rect = button.rect(w, h, false);
            let ptr = if rect.2 > 0 && rect.3 > 0 {
                button.gpu_ptr()?
            } else {
                0
            };
            (ptr, rect, button.width())
        };
        let mut btn_x = btn_x as i32;
        let mut btn_y = btn_y as i32;
        let mut btn_w = btn_w as i32;
        let mut btn_h = btn_h as i32;
        let mut btn_stride = stride as i32;

        let (left, top, fw, fh) = viewport(sw, sh, w, h);
        let mut sw_i = sw as i32;
        let mut sh_i = sh as i32;
        let mut src_bgra = i32::from(src.is_bgra());
        let mut dst_ptr = frame.device_ptr() + offset as u64;
        let mut dst_pitch_px = (frame.pitch / 4) as i32;
        let mut w_i = w as i32;
        let mut h_i = h as i32;
        let mut left_i = left as i32;
        let mut top_i = top as i32;
        let mut fw_i = fw as i32;
        let mut fh_i = fh as i32;
        let mut btn_ptr = btn_ptr;

        let k = kernels()?;
        let arg = |p: *const c_void| p.cast_mut();
        unsafe {
            match src.data {
                GpuSourceData::Linear { ptr, pitch } => {
                    let mut src_ptr = ptr;
                    let mut src_stride_i = pitch as i32;
                    let mut args = [
                        arg((&raw mut src_ptr).cast()),
                        arg((&raw mut src_stride_i).cast()),
                        arg((&raw mut sw_i).cast()),
                        arg((&raw mut sh_i).cast()),
                        arg((&raw mut src_bgra).cast()),
                        arg((&raw mut dst_ptr).cast()),
                        arg((&raw mut dst_pitch_px).cast()),
                        arg((&raw mut w_i).cast()),
                        arg((&raw mut h_i).cast()),
                        arg((&raw mut left_i).cast()),
                        arg((&raw mut top_i).cast()),
                        arg((&raw mut fw_i).cast()),
                        arg((&raw mut fh_i).cast()),
                        arg((&raw mut badge_ptr).cast()),
                        arg((&raw mut bx).cast()),
                        arg((&raw mut by).cast()),
                        arg((&raw mut bw).cast()),
                        arg((&raw mut bh).cast()),
                        arg((&raw mut badge_stride).cast()),
                        arg((&raw mut shape).cast()),
                        arg((&raw mut cx).cast()),
                        arg((&raw mut cy).cast()),
                        arg((&raw mut cw).cast()),
                        arg((&raw mut ch).cast()),
                        arg((&raw mut btn_ptr).cast()),
                        arg((&raw mut btn_x).cast()),
                        arg((&raw mut btn_y).cast()),
                        arg((&raw mut btn_w).cast()),
                        arg((&raw mut btn_h).cast()),
                        arg((&raw mut btn_stride).cast()),
                    ];
                    ok(
                        (d.launch)(
                            k.linear,
                            (w as u32).div_ceil(16),
                            (h as u32).div_ceil(16),
                            1,
                            16,
                            16,
                            1,
                            0,
                            0,
                            args.as_mut_ptr(),
                            std::ptr::null_mut(),
                        ),
                        "fit linear view",
                    )?;
                }
                GpuSourceData::Texture { tex } => {
                    let mut src_tex = tex;
                    let mut args = [
                        arg((&raw mut src_tex).cast()),
                        arg((&raw mut sw_i).cast()),
                        arg((&raw mut sh_i).cast()),
                        arg((&raw mut src_bgra).cast()),
                        arg((&raw mut dst_ptr).cast()),
                        arg((&raw mut dst_pitch_px).cast()),
                        arg((&raw mut w_i).cast()),
                        arg((&raw mut h_i).cast()),
                        arg((&raw mut left_i).cast()),
                        arg((&raw mut top_i).cast()),
                        arg((&raw mut fw_i).cast()),
                        arg((&raw mut fh_i).cast()),
                        arg((&raw mut badge_ptr).cast()),
                        arg((&raw mut bx).cast()),
                        arg((&raw mut by).cast()),
                        arg((&raw mut bw).cast()),
                        arg((&raw mut bh).cast()),
                        arg((&raw mut badge_stride).cast()),
                        arg((&raw mut shape).cast()),
                        arg((&raw mut cx).cast()),
                        arg((&raw mut cy).cast()),
                        arg((&raw mut cw).cast()),
                        arg((&raw mut ch).cast()),
                        arg((&raw mut btn_ptr).cast()),
                        arg((&raw mut btn_x).cast()),
                        arg((&raw mut btn_y).cast()),
                        arg((&raw mut btn_w).cast()),
                        arg((&raw mut btn_h).cast()),
                        arg((&raw mut btn_stride).cast()),
                    ];
                    ok(
                        (d.launch)(
                            k.tex,
                            (w as u32).div_ceil(16),
                            (h as u32).div_ceil(16),
                            1,
                            16,
                            16,
                            1,
                            0,
                            0,
                            args.as_mut_ptr(),
                            std::ptr::null_mut(),
                        ),
                        "fit texture view",
                    )?;
                }
            }
            ok((d.sync)(), "finish fit view")
        }
    }
}

impl Drop for ObserverCanvas {
    fn drop(&mut self) {
        if self.cursor_ptr != 0
            && let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.cursor_ptr);
        }
    }
}

/// Shared observer fit cache (GPU `ObserverCanvas` with CPU `fitted_cpu` fallback),
/// deduplicated across Apple and RDP observer views.
#[derive(Default)]
pub struct ObserverFitCache {
    canvas: Option<ObserverCanvas>,
    last: Option<(
        u64,
        (u16, u16),
        Option<(u64, (i32, i32))>,
        Arc<crate::buffer::DmabufBuffer>,
    )>,
}

impl ObserverFitCache {
    pub fn clear(&mut self) {
        self.canvas = None;
        self.last = None;
    }

    pub fn fit_buffer(
        &mut self,
        seq: u64,
        source: &crate::buffer::DmabufBuffer,
        canvas_size: (u16, u16),
        cursor: Option<&ObserverCursor>,
    ) -> Result<Arc<crate::buffer::DmabufBuffer>> {
        let cursor_key = cursor.map(|c| c.key());
        if let Some((prev_seq, prev_size, prev_cursor, cached)) = &self.last
            && (*prev_seq, *prev_size, *prev_cursor) == (seq, canvas_size, cursor_key)
        {
            return Ok(cached.clone());
        }
        let fitted = if source.is_gpu() {
            let need_new = self.canvas.as_ref().is_none_or(|c| c.size() != canvas_size);
            if need_new {
                self.canvas = Some(ObserverCanvas::new(canvas_size.0, canvas_size.1)?);
            }
            let canvas = self.canvas.as_mut().unwrap();
            source
                .with_gpu_source(|src, badge| canvas.fit(src, badge, cursor))
                .transpose()?;
            Arc::new(crate::buffer::DmabufBuffer::from_fitted(
                canvas.frame().clone(),
            ))
        } else {
            self.canvas = None;
            Arc::new(source.fitted_cpu(canvas_size.0, canvas_size.1, cursor)?)
        };
        self.last = Some((seq, canvas_size, cursor_key, fitted.clone()));
        Ok(fitted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observer_marker() -> ObserverCursor {
        ObserverCursor {
            position: (12, 24),
            hotspot: (2, 2),
            width: 4,
            height: 4,
            serial: 10,
            pixels: vec![0x80ff0000; 16].into(),
        }
    }

    #[test]
    fn observer_cursor_follows_fit_and_clips_at_guest_edge() {
        let src = [0, 0, 0, 255].repeat(640 * 360);
        let mut cursor = observer_marker();
        let fitted =
            |c: &ObserverCursor| fit_bitmap_with_cursor(&src, 2560, 640, 360, 320, 480, Some(c));
        let pixel = |frame: &[u8], x: usize, y: usize| -> [u8; 3] {
            frame[(y * 320 + x) * 4..(y * 320 + x) * 4 + 3]
                .try_into()
                .unwrap()
        };
        let first = fitted(&cursor);
        assert_eq!(pixel(&first, 5, 161), [0, 0, 128]);
        cursor.position = (0, 0);
        let second = fitted(&cursor);
        assert_eq!(pixel(&second, 5, 161), [0, 0, 0]);
        assert_eq!(pixel(&second, 0, 150), [0, 0, 128]);
        assert_eq!(pixel(&second, 0, 149), [24, 19, 16]);
    }

    #[test]
    fn overlapping_corners_skip_past_the_pointer() {
        let status = Stamp::status("Apple", 2);
        let upper_left = status.next_clear_corner(320, 240, Some((40, 210)));
        assert_eq!(upper_left.rect(320, 240, true).1, 12);
        let pointer = Some((40, 16));
        assert!(!upper_left.avoids(320, 240, pointer));
        let next = upper_left.next_clear_corner(320, 240, pointer);
        assert!(matches!(next.corner, Corner::LowerRight));
        assert!(next.avoids(320, 240, pointer));
        let status = Arc::new(upper_left);
        for w in [320, 1024] {
            let placed = status.clone().place_status(w, 240, Some((40, 210)), true);
            assert!(placed.clears_button(w, 240));
        }
    }

    #[test]
    fn wide_guest_fits_portrait_and_button_is_in_view_coordinates() {
        let src = [30, 130, 230, 255].repeat(640 * 360);
        let dst = fit_bitmap(&src, 640 * 4, 640, 360, 320, 480);
        let pixel = |x: usize, y: usize| &dst[(y * 320 + x) * 4..(y * 320 + x) * 4 + 4];
        assert_eq!(pixel(150, 149), [24, 19, 16, 255]);
        assert_eq!(pixel(150, 150), [30, 130, 230, 255]);
        assert_eq!(pixel(150, 329), [30, 130, 230, 255]);
        assert_eq!(pixel(150, 330), [24, 19, 16, 255]);
        assert_eq!(pixel(12, 12), [177, 94, 25, 255]);
        assert!(Stamp::hit(12, 12));
        assert!(!Stamp::hit(12, 44));
    }

    #[test]
    #[ignore = "requires CUDA"]
    fn observer_canvas_fits_badge_cursor_button_with_zero_reallocation() -> Result<()> {
        let (w, h) = (640u32, 360u32);
        let src = Frame::allocate(w, h)?;
        let d = driver()?;
        let _ctx = d.enter()?;
        let zeros = vec![0u8; src.pitch * h as usize];
        unsafe {
            ok(
                (d.htod)(src.device_ptr(), zeros.as_ptr().cast(), zeros.len()),
                "clear src frame",
            )?;
        }
        let status = Stamp::status("Apple", 2);
        let mut cursor = observer_marker();
        let mut canvas = ObserverCanvas::new(320, 480)?;
        // First fit allocates button and cursor GPU buffers.
        canvas.fit(src.gpu_source(), Some(&status), Some(&cursor))?;

        let (allocs_before, frees_before) = crate::alloc_stats();
        cursor.position = (12, 24);
        canvas.fit(src.gpu_source(), Some(&status), Some(&cursor))?;
        // Moving the badge corner or cursor position must perform zero CUDA allocations.
        let moved_badge = status.next_clear_corner(w as usize, h as usize, Some((20, 340)));
        canvas.fit(src.gpu_source(), Some(&moved_badge), Some(&cursor))?;
        let (allocs_after, frees_after) = crate::alloc_stats();
        assert_eq!((allocs_after, frees_after), (allocs_before, frees_before));

        let fitted = canvas.read_bgra()?;
        let mut expected_src = vec![0u8; (w * h * 4) as usize];
        moved_badge.draw_bitmap(&mut expected_src, w as usize, h as usize, true);
        let expected = fit_bitmap_with_cursor(
            &expected_src,
            w as usize * 4,
            w as usize,
            h as usize,
            320,
            480,
            Some(&cursor),
        );
        let at = |buf: &[u8], x: usize, y: usize| -> [u8; 3] {
            buf[(y * 320 + x) * 4..(y * 320 + x) * 4 + 3]
                .try_into()
                .unwrap()
        };
        assert_eq!(at(&fitted, 12, 12), [177, 94, 25]);
        assert_eq!(at(&fitted, 5, 161), [0, 0, 128]);
        assert_eq!(at(&fitted, 160, 140), [24, 19, 16]);
        assert_eq!(at(&fitted, 160, 220), [0, 0, 0]);
        assert_eq!(at(&fitted, 12, 12), at(&expected, 12, 12));
        assert_eq!(at(&fitted, 5, 161), at(&expected, 5, 161));
        assert_eq!(at(&fitted, 160, 140), at(&expected, 160, 140));
        Ok(())
    }
}
