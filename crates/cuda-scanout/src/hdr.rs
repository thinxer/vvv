//! Full-range BT.2020 (D65) RGB, SMPTE ST 2084, 10 bits per component.
//! Use Apple Screen Sharing's 100 cd/m² desktop white.
pub(crate) mod canvas;
mod scroll;
pub use canvas::{GridCompositor, LinuxPqScale};
pub use scroll::ScrollHints;

use crate::{
    GpuSource, GpuSourceData,
    buffer::DmabufBuffer,
    driver::{Driver, driver, ok},
    overlay::Stamp,
};
use anyhow::{Context, Result, ensure};
use std::{borrow::Cow, sync::LazyLock};

use vvv_bridge_proto::hdr::{SDR_NITS, linear, pq10};

static LINEAR: LazyLock<[f64; 256]> =
    LazyLock::new(|| std::array::from_fn(|i| linear(i as f64 / 255.)));
static PQ: LazyLock<[u32; 4096]> =
    LazyLock::new(|| std::array::from_fn(|i| pq10(SDR_NITS * i as f64 / 4095.)));

pub fn from_bgrx(px: &[u8]) -> u32 {
    let (r, g, b) = (
        LINEAR[px[2] as usize],
        LINEAR[px[1] as usize],
        LINEAR[px[0] as usize],
    );
    let code = |v: f64| PQ[(v.clamp(0., 1.) * 4095.).round() as usize];
    code(0.627404 * r + 0.329283 * g + 0.043313 * b)
        | code(0.069097 * r + 0.919540 * g + 0.011363 * b) << 10
        | code(0.016391 * r + 0.088013 * g + 0.895596 * b) << 20
}

/// Delay host conversion until a CPU fallback actually needs it. Cache it
/// across all strips so even the fallback reads back a GPU frame only once.
pub struct PqFrame<'a> {
    buffer: &'a DmabufBuffer,
    packed: Option<Cow<'a, [u32]>>,
}

impl<'a> PqFrame<'a> {
    pub fn new(buffer: &'a DmabufBuffer) -> Self {
        Self {
            buffer,
            packed: None,
        }
    }

    pub fn requires_cuda(&self) -> bool {
        self.buffer.device_pq().is_some()
    }

    pub fn packed_strip(&mut self, top: u32, rows: u32) -> Result<&[u32]> {
        let range = self.strip_range(top, rows)?;
        if self.packed.is_none() {
            self.packed = Some(self.buffer.bt2020_pq10()?);
        }
        self.packed
            .as_deref()
            .and_then(|pixels| pixels.get(range))
            .context("invalid packed PQ strip")
    }

    fn strip_range(&self, top: u32, rows: u32) -> Result<std::ops::Range<usize>> {
        ensure!(
            rows > 0 && rows <= self.buffer.height && top <= self.buffer.height - rows,
            "invalid HDR source rows"
        );
        let w = self.buffer.width as usize;
        Ok(top as usize * w..(top + rows) as usize * w)
    }
}

// Kernel argument layout in pq.cu. The badge coordinates are strip-relative.
#[repr(C)]
#[derive(Default)]
struct SdrSource {
    source: u64,
    linear: u64,
    pq: u64,
    badge: u64,
    pitch: u32,
    top: u32,
    bgra: u32,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    badge_stride: i32,
}
const _: () = assert!(size_of::<SdrSource>() == 64);

#[derive(Clone, Copy)]
struct Kernels {
    yuv: usize,
    sdr: usize,
    tile: usize,
    fade: usize,
    display: usize,
    linux: usize,
    scroll_rows: usize,
    scroll_hints: usize,
}

fn kernels() -> Result<Kernels> {
    static KERNELS: LazyLock<Result<Kernels, String>> =
        LazyLock::new(|| load_kernels().map_err(|e| e.to_string()));
    KERNELS
        .as_ref()
        .copied()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn load_kernels() -> Result<Kernels> {
    let d = driver()?;
    let _ctx = d.enter()?;
    let mut module = 0;
    let mut kernels = Kernels {
        yuv: 0,
        sdr: 0,
        tile: 0,
        fade: 0,
        display: 0,
        linux: 0,
        scroll_rows: 0,
        scroll_hints: 0,
    };
    unsafe {
        ok(
            (d.load_module)(&mut module, concat!(include_str!("pq.ptx"), "\0").as_ptr()),
            "load PQ kernel",
        )?;
        for (function, name) in [
            (&mut kernels.yuv, c"pq_to_yuv"),
            (&mut kernels.sdr, c"sdr_to_pq"),
            (&mut kernels.tile, c"grid_tile"),
            (&mut kernels.fade, c"pq_fade"),
            (&mut kernels.display, c"pq_display"),
            (&mut kernels.linux, c"linux_scanout"),
            (&mut kernels.scroll_rows, c"scroll_rows"),
            (&mut kernels.scroll_hints, c"scroll_hints"),
        ] {
            ok(
                (d.function)(function, module, name.as_ptr().cast()),
                "find PQ kernel",
            )?;
        }
    }
    Ok(kernels)
}

/// Reusable 10-bit NVENC input, followed in the same allocation by tightly
/// packed RGB10 scratch space. Only YUV is registered.
pub struct PqSurface {
    yuv: u64,
    rgb: u64,
    width: u32,
    height: u32,
    pitch: u32,
    full_chroma: bool,
    kernels: Kernels,
    linear: u64,
    pq: u64,
}

impl PqSurface {
    pub fn new(width: u32, height: u32, full_chroma: bool) -> Result<Self> {
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (width | height).is_multiple_of(2),
            "invalid PQ surface size {width}x{height}"
        );
        let kernels = kernels()?;
        let pitch = (width * 2).next_multiple_of(256);
        let rows = if full_chroma {
            3 * height
        } else {
            height + height / 2
        };
        let yuv_bytes = pitch * rows;
        let d = driver()?;
        let _ctx = d.enter()?;
        let image_bytes = (yuv_bytes + width * height * 4) as usize;
        let (linear, pq) = canvas::encode_tables()?;
        let yuv = d.alloc_mem(image_bytes)?;
        Ok(Self {
            yuv,
            rgb: yuv + u64::from(yuv_bytes),
            width,
            height,
            pitch,
            full_chroma,
            kernels,
            linear,
            pq,
        })
    }

    pub fn device_ptr(&self) -> u64 {
        self.yuv
    }

    /// Byte stride, including padding, for every YUV plane.
    pub fn pitch(&self) -> u32 {
        self.pitch
    }

    /// Convert one strip of either native PQ or SDR without passing GPU
    /// images through a host bitmap. The source stays locked through sync.
    pub fn convert_frame(&mut self, frame: &mut PqFrame<'_>, top: u32, rows: u32) -> Result<()> {
        let buffer = frame.buffer;
        let range = frame.strip_range(top, rows)?;
        ensure!(
            buffer.width == self.width && rows <= self.height && rows.is_multiple_of(2),
            "invalid HDR strip"
        );
        if let Some(canvas) = buffer.device_pq() {
            let image = canvas.lock().unwrap();
            ensure!(
                u32::from(image.width) == self.width && top + rows <= u32::from(image.height),
                "invalid CUDA PQ image"
            );
            let stride = (image.pitch / 4) as u32;
            let ptr = image.device_ptr() + u64::from(top) * image.pitch as u64;
            let d = driver()?;
            let _ctx = d.enter()?;
            self.launch_yuv(d, ptr, stride, rows)?;
            return unsafe { ok((d.sync)(), "finish HDR canvas conversion") };
        }
        if let Some(result) =
            buffer.with_gpu_source(|src, badge| self.convert_sdr(src, top, rows, badge, None))
        {
            return result;
        }
        if let Some((bytes, badge)) = buffer.bgra_for_pq() {
            // The packed upload area doubles as in-place BGRA input. One
            // thread reads and replaces one pixel before the YUV pass.
            let src = GpuSource::linear(self.rgb, self.width * 4, self.width, buffer.height, true);
            return self.convert_sdr(
                src,
                top,
                rows,
                badge,
                Some(&bytes[range.start * 4..range.end * 4]),
            );
        }
        self.convert(frame.packed_strip(top, rows)?, rows)
    }

    fn convert_sdr(
        &mut self,
        src: GpuSource,
        top: u32,
        mut rows: u32,
        badge: Option<&Stamp>,
        upload: Option<&[u8]>,
    ) -> Result<()> {
        ensure!(
            src.width == self.width
                && rows > 0
                && rows <= self.height
                && rows.is_multiple_of(2)
                && top.checked_add(rows).is_some_and(|end| end <= src.height),
            "invalid SDR conversion region"
        );
        let mut input = SdrSource {
            linear: self.linear,
            pq: self.pq,
            bgra: src.is_bgra().into(),
            top,
            ..Default::default()
        };
        match src.data {
            GpuSourceData::Linear { ptr, pitch } => {
                ensure!(pitch >= self.width * 4, "invalid SDR pitch");
                input.source = ptr;
                input.pitch = pitch;
            }
            GpuSourceData::Texture { tex } => input.source = tex,
        }
        if let Some(stamp) = badge {
            let (x, y, w, h) = stamp.rect(src.width as usize, src.height as usize, true);
            input.badge = stamp.gpu_ptr()?;
            input.bx = x as i32;
            input.by = y as i32 - top as i32;
            input.bw = w as i32;
            input.bh = h as i32;
            input.badge_stride = stamp.width() as i32;
        }
        let d = driver()?;
        let _ctx = d.enter()?;
        if let Some(bytes) = upload {
            ensure!(
                bytes.len() == (rows * self.width * 4) as usize,
                "invalid SDR upload length"
            );
            input.top = 0;
            unsafe {
                ok(
                    (d.htod)(self.rgb, bytes.as_ptr().cast(), bytes.len()),
                    "upload SDR pixels",
                )?;
            }
        }
        let mut args = [
            (&raw mut input).cast(),
            (&raw mut self.rgb).cast(),
            (&raw mut self.width).cast(),
            (&raw mut rows).cast(),
        ];
        unsafe {
            ok(
                (d.launch)(
                    self.kernels.sdr,
                    self.width.div_ceil(32),
                    rows.div_ceil(8),
                    1,
                    32,
                    8,
                    1,
                    0,
                    0,
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                ),
                "convert SDR to PQ",
            )?;
        }
        // Keep the source and badge alive through both launches, even if
        // launching the second kernel fails. Synchronize only once.
        let converted = self.launch_yuv(d, self.rgb, self.width, rows);
        let synced = unsafe { ok((d.sync)(), "finish SDR to YUV conversion") };
        converted.and(synced)
    }

    /// Upload only the real rows of a strip. The kernel pads to the coded height.
    fn convert(&mut self, pixels: &[u32], rows: u32) -> Result<()> {
        ensure!(
            (2..=self.height).contains(&rows)
                && rows.is_multiple_of(2)
                && pixels.len() == (self.width * rows) as usize,
            "invalid PQ strip"
        );
        let d = driver()?;
        let _ctx = d.enter()?;
        unsafe {
            ok(
                (d.htod)(self.rgb, pixels.as_ptr().cast(), size_of_val(pixels)),
                "upload PQ strip",
            )?;
        }
        self.launch_yuv(d, self.rgb, self.width, rows)?;
        unsafe { ok((d.sync)(), "finish PQ conversion") }
    }

    fn launch_yuv(
        &mut self,
        d: &Driver,
        mut rgb: u64,
        mut src_stride: u32,
        mut rows: u32,
    ) -> Result<()> {
        let mut stride = self.pitch / 2;
        let mut full_chroma = u32::from(self.full_chroma);
        let mut args = [
            (&raw mut rgb).cast(),
            (&raw mut self.yuv).cast(),
            (&raw mut self.width).cast(),
            (&raw mut rows).cast(),
            (&raw mut self.height).cast(),
            (&raw mut src_stride).cast(),
            (&raw mut stride).cast(),
            (&raw mut full_chroma).cast(),
        ];
        // Each 16x8 block writes 32x16 pixels, bounded by the even,
        // validated surface size. The last row pads the final strip.
        unsafe {
            ok(
                (d.launch)(
                    self.kernels.yuv,
                    self.width.div_ceil(32),
                    self.height.div_ceil(16),
                    1,
                    16,
                    8,
                    1,
                    0,
                    0,
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                ),
                "convert PQ to 10-bit YUV",
            )
        }
    }
}

impl Drop for PqSurface {
    fn drop(&mut self) {
        if let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.yuv);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::driver::{Copy2D, CopySide};

    // Reuse the CUarray and pitched linear fixtures from nv12::tests.
    pub(crate) fn check_sdr_sources(
        srcs: [GpuSource; 2],
        bgra: &[u8],
        badge: &Stamp,
    ) -> Result<()> {
        let (w, h) = (srcs[0].width, srcs[0].height);
        let mut marked = bgra.to_vec();
        badge.draw_bitmap(&mut marked, w as usize, h as usize, true);
        let cpu = DmabufBuffer::from_bgrx(w, h, bgra.to_vec())?
            .with_badge(Some(std::sync::Arc::new(badge.clone())));
        let mut frame = PqFrame::new(&cpu);
        let mut surface = PqSurface::new(w, 128, true)?;
        // Split through the badge. The second strip starts partway through
        // its source and the coded surface extends below the frame.
        for (top, rows) in [(0, 96), (96, 72), (168, h - 168)] {
            let start = (top * w * 4) as usize;
            let expected: Vec<_> = marked[start..start + (w * rows * 4) as usize]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| from_bgrx(px))
                .collect();
            for src in srcs {
                surface.convert_sdr(src, top, rows, Some(badge), None)?;
                assert_eq!(read_packed(&surface, rows)?, expected);
            }
            surface.convert_frame(&mut frame, top, rows)?;
            assert!(frame.packed.is_none(), "unexpected host PQ conversion");
            assert_eq!(read_packed(&surface, rows)?, expected);
        }
        Ok(())
    }

    fn read_packed(surface: &PqSurface, rows: u32) -> Result<Vec<u32>> {
        let mut actual = vec![0; (surface.width * rows) as usize];
        let pitch = (surface.width * 4) as usize;
        let copy = Copy2D {
            src: CopySide {
                kind: 2,
                device: surface.rgb,
                pitch,
                ..Default::default()
            },
            dst: CopySide {
                kind: 1,
                host: actual.as_mut_ptr() as usize,
                pitch,
                ..Default::default()
            },
            width: pitch,
            height: rows as usize,
        };
        let d = driver()?;
        let _ctx = d.enter()?;
        unsafe { ok((d.copy)(&copy), "read packed PQ fixture")? };
        Ok(actual)
    }

    #[test]
    fn pq_rejects_unsupported_dimensions_before_loading_cuda() {
        for (width, height) in [(0, 2), (2, 0), (3, 2), (2, 3), (8194, 2), (2, 8194)] {
            assert!(PqSurface::new(width, height, true).is_err());
        }
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn pq_planes_have_full_range_and_repeat_the_last_row() -> Result<()> {
        let pixels = [0, 0x3fff_ffff, 1023, 1023 << 20]; // black, white, red, blue
        for full in [true, false] {
            let mut surface = PqSurface::new(2, 4, full)?;
            assert!(surface.convert(&pixels, 4).is_err());
            assert!(surface.convert(&pixels[..2], 1).is_err());
            surface.convert(&pixels, 2)?;
            let mut expected = vec![0, 1023, 269, 61, 269, 61, 269, 61];
            if full {
                expected.extend([512, 512, 369, 1023, 369, 1023, 369, 1023]); // U
                expected.extend([512, 512, 1023, 471, 1023, 471, 1023, 471]); // V
            } else {
                expected.extend([604, 630, 696, 747]); // UV averaged before quantization
            }
            let mut actual = vec![0u16; expected.len()];
            let copy = Copy2D {
                src: CopySide {
                    kind: 2,
                    device: surface.device_ptr(),
                    pitch: surface.pitch() as usize,
                    ..Default::default()
                },
                dst: CopySide {
                    kind: 1,
                    host: actual.as_mut_ptr() as usize,
                    pitch: 4,
                    ..Default::default()
                },
                width: 4,
                height: actual.len() / 2,
            };
            let d = driver()?;
            let _ctx = d.enter()?;
            unsafe { ok((d.copy)(&copy), "read PQ test surface")? };
            assert_eq!(
                actual,
                expected.into_iter().map(|v| v << 6).collect::<Vec<u16>>()
            );
        }
        Ok(())
    }

    #[test]
    fn sdr_grays_match_apple_desktop_pq_levels() {
        for (gray, code) in [(0, 0), (128, 372), (255, 520)] {
            assert_eq!(from_bgrx(&[gray, gray, gray, 255]), code * 0x100401);
        }
    }
}
