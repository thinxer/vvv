// SPDX-License-Identifier: MIT
//! Pitched RGBA and packed BT.2020 PQ canvases for the picker and its zoom transitions.
use super::{LINEAR, PQ, from_bgrx, kernels};
use crate::{
    Frame,
    buffer::{DmabufBuffer, Format},
    driver::{driver, ok},
    overlay::{CanvasPool, ObserverCanvas, viewport},
};
use anyhow::{Context, Result, ensure};
use std::sync::{Arc, LazyLock, Weak};
use vvv_desktop::Rect;

#[derive(Default)]
struct Upload {
    ptr: u64,
    capacity: usize,
}

impl Upload {
    // Only used with tightly packed primitive pixel and lookup-table types.
    fn write<T: Copy>(&mut self, data: &[T]) -> Result<()> {
        let bytes = size_of_val(data);
        let d = driver()?;
        let _ctx = d.enter()?;
        if bytes > self.capacity {
            let ptr = d.alloc_mem(bytes)?;
            d.free_mem(self.ptr);
            self.ptr = ptr;
            self.capacity = bytes;
        }
        unsafe {
            ok(
                (d.htod)(self.ptr, data.as_ptr().cast(), bytes),
                "upload canvas data",
            )
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.ptr != 0
            && let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.ptr);
        }
    }
}

// Like the PTX module, these read-only tables belong to the shared CUDA context.
type Tables = Result<(Upload, Upload), String>;

fn upload_tables<T: Copy, U: Copy>(a: &[T], b: &[U]) -> Tables {
    let (mut first, mut second) = (Upload::default(), Upload::default());
    first
        .write(a)
        .and_then(|_| second.write(b))
        .map_err(|e| e.to_string())?;
    Ok((first, second))
}

pub(super) fn encode_tables() -> Result<(u64, u64)> {
    static TABLES: LazyLock<Tables> = LazyLock::new(|| upload_tables(&*LINEAR, &*PQ));
    let (a, b) = TABLES.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((a.ptr, b.ptr))
}

// Matches CanvasParams in pq.cu. Both strides are measured in pixels.
#[repr(C)]
#[derive(Default)]
struct CanvasParams {
    src: u64,
    dst: u64,
    linear: u64,
    pq: u64,
    sw: u32,
    sh: u32,
    src_stride: u32,
    dst_stride: u32,
    w: u32,
    h: u32,
    left: u32,
    top: u32,
    fw: u32,
    fh: u32,
    format: u32,
    fade: u32,
    bar: u32,
    output_pq: u32,
}
const _: () = assert!(size_of::<CanvasParams>() == 88);

fn whole(frame: &Frame) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: frame.width.into(),
        height: frame.height.into(),
    }
}

impl CanvasParams {
    fn target(frame: &Frame, rect: Rect) -> Result<Self> {
        let (offset, _, _) = frame.region(rect)?;
        Ok(Self {
            dst: frame.device_ptr() + offset as u64,
            dst_stride: (frame.pitch / 4) as u32,
            w: rect.width,
            h: rect.height,
            bar: from_bgrx(&[24, 19, 16, 255]),
            ..Self::default()
        })
    }

    fn source(&mut self, frame: &Frame) {
        self.src = frame.device_ptr();
        self.src_stride = (frame.pitch / 4) as u32;
        self.sw = frame.width.into();
        self.sh = frame.height.into();
        self.format = Format::Bt2020Pq10 as u32;
    }

    fn tile(&mut self, pq: bool) -> Result<()> {
        let (x, y, w, h) = viewport(
            self.sw as usize,
            self.sh as usize,
            self.w as usize,
            self.h as usize,
        );
        (self.left, self.top, self.fw, self.fh) = (x as u32, y as u32, w as u32, h as u32);
        self.output_pq = u32::from(pq);
        if !pq {
            self.bar = u32::from_le_bytes([16, 19, 24, 255]);
        }
        if self.format == Format::Bt2020Pq10 as u32 {
            (self.linear, self.pq) = display_tables()?;
        } else if pq {
            (self.linear, self.pq) = encode_tables()?;
        }
        self.launch(kernels()?.tile)
    }

    // Only use in place at 1:1 scale. Each thread owns a single u32.
    fn pack_rgba(mut self) -> Result<()> {
        self.src = self.dst;
        self.src_stride = self.dst_stride;
        (self.sw, self.sh) = (self.w, self.h);
        self.tile(true)
    }

    fn launch(&mut self, kernel: usize) -> Result<()> {
        let d = driver()?;
        let _ctx = d.enter()?;
        let mut args = [std::ptr::from_mut(self).cast()];
        unsafe {
            ok(
                (d.launch)(
                    kernel,
                    self.w.div_ceil(16),
                    self.h.div_ceil(16),
                    1,
                    16,
                    16,
                    1,
                    0,
                    0,
                    args.as_mut_ptr(),
                    std::ptr::null_mut(),
                ),
                "launch canvas kernel",
            )?;
            ok((d.sync)(), "finish canvas kernel")
        }
    }
}

/// Optional per-output PQ remap. Build a 4 KiB table only on calibration
/// changes. The existing scanout kernel applies it before composition.
pub struct LinuxPqScale(Upload);

impl LinuxPqScale {
    pub fn new(white_nits: u16) -> Result<Option<Self>> {
        use vvv_bridge_proto::hdr::{SDR_NITS, pq10, sdr_tables};
        if white_nits == 0 || f64::from(white_nits) == SDR_NITS {
            return Ok(None);
        }
        ensure!(white_nits <= 10_000, "invalid Linux HDR reference white");
        let gain = SDR_NITS / f64::from(white_nits);
        let codes = sdr_tables()
            .0
            .map(|linear| pq10(f64::from(linear) * SDR_NITS * gain));
        let mut table = Upload::default();
        table.write(&codes)?;
        Ok(Some(Self(table)))
    }
}

/// Resolve packed Linux scanouts on the GPU before sharing the frame with
/// encoders and previews. XR30 and AR30 can also be an ordinary SDR desktop.
pub(crate) fn linux_scanout(
    src: crate::GpuSource,
    rgb10: bool,
    color: vvv_bridge_proto::ScanoutColor,
    scale: Option<&LinuxPqScale>,
) -> Result<DmabufBuffer> {
    use crate::GpuSourceData;
    use vvv_bridge_proto::ScanoutColor;
    let dst = Frame::allocate(src.width, src.height)?;
    let mut p = CanvasParams::target(&dst, whole(&dst))?;
    match src.data {
        GpuSourceData::Linear { ptr, pitch } => {
            ensure!(
                pitch >= src.width * 4 && pitch % 4 == 0 && ptr % 4 == 0,
                "invalid packed RGB layout"
            );
            p.src = ptr;
            p.src_stride = pitch / 4;
        }
        GpuSourceData::Texture { tex } => p.src = tex,
    }
    p.format = color as u32 | (u32::from(rgb10) << 2);
    if color == ScanoutColor::Bt2020Pq
        && let Some(scale) = scale
    {
        p.pq = scale.0.ptr;
    }
    p.launch(kernels()?.linux)?;
    let frame = Arc::new(std::sync::Mutex::new(dst));
    Ok(if color == ScanoutColor::Bt2020Pq {
        DmabufBuffer::from_device_pq(frame)
    } else {
        DmabufBuffer::from_fitted(frame)
    })
}

fn display_tables() -> Result<(u64, u64)> {
    static TABLES: LazyLock<Tables> = LazyLock::new(|| {
        let (decode, encode) = vvv_bridge_proto::hdr::sdr_tables();
        upload_tables(decode, encode)
    });
    let (decode, encode) = TABLES.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((decode.ptr, encode.ptr))
}

/// Produce RGBA only for an SDR reader of an existing HDR canvas.
pub(crate) fn display(src: &Frame) -> Result<Frame> {
    let dst = Frame::allocate(src.width.into(), src.height.into())?;
    let mut p = CanvasParams::target(&dst, whole(&dst))?;
    p.source(src);
    (p.linear, p.pq) = display_tables()?;
    p.launch(kernels()?.display)?;
    Ok(dst)
}

#[derive(Default)]
struct Staging {
    upload: Upload,
    // Reuse an immutable lease during zooms without extending its lifetime.
    last: Weak<DmabufBuffer>,
}

impl Staging {
    fn draw(
        &mut self,
        canvas: &mut ObserverCanvas,
        buffer: &Arc<DmabufBuffer>,
        rect: Rect,
        pq: bool,
        fade: u16,
    ) -> Result<()> {
        let mut p = CanvasParams::target(&canvas.frame().lock().unwrap(), rect)?;
        p.fade = fade.into();
        if let Some(device) = buffer.device_pq() {
            let src = device.lock().unwrap();
            p.source(&src);
            return p.tile(pq);
        }
        if let Some(result) = buffer.with_gpu_source(|gpu, _| {
            (p.sw, p.sh) = (gpu.width, gpu.height);
            p.format = u32::from(gpu.bgra);
            match gpu.data {
                crate::GpuSourceData::Linear { ptr, pitch } => {
                    ensure!(pitch % 4 == 0 && ptr % 4 == 0, "unaligned RGB preview");
                    p.src = ptr;
                    p.src_stride = pitch / 4;
                }
                crate::GpuSourceData::Texture { .. } => p.src = buffer.grid_texture()?,
            }
            p.tile(pq)
        }) {
            return result;
        }
        let raw = buffer.without_badge();
        (p.sw, p.sh, p.src_stride) = (raw.width, raw.height, raw.width);
        ensure!(
            (1..=8192).contains(&p.sw) && (1..=8192).contains(&p.sh),
            "invalid preview size"
        );
        let pixels = p.sw as usize * p.sh as usize;
        let format = if let Some(words) = raw.pq_canvas() {
            ensure!(words.len() == pixels, "invalid packed preview");
            self.last = Weak::new();
            self.upload.write(words)?;
            Format::Bt2020Pq10
        } else {
            let (format, bytes) = raw.preview_planes().context("missing preview planes")?;
            if self.last.as_ptr() != Arc::as_ptr(buffer) {
                let len = if format == Format::Bgra {
                    Some(pixels * 4)
                } else {
                    format.len(p.sw, p.sh)
                };
                ensure!(len == Some(bytes.len()), "invalid preview planes");
                let lease = raw.lease_mapping();
                // A first GPU read faults in thousands of pages on GB10.
                // Stage each new mapping once, then sample the live lease
                // in place. tile() synchronizes before the lease can drop.
                if lease.is_some_and(|m| m.was_staged()) && driver()?.direct_host_reads() {
                    p.src = bytes.as_ptr() as u64;
                    p.format = format as u32;
                    return p.tile(pq);
                }
                self.last = Weak::new();
                self.upload.write(bytes)?;
                if let Some(lease) = lease {
                    lease.mark_staged();
                    self.last = Arc::downgrade(buffer);
                }
            }
            format
        };
        p.src = self.upload.ptr;
        p.format = format as u32;
        p.tile(pq)
    }
}

/// Use separate pools for the static grid and zoom output. An outstanding
/// frame keeps its own allocation alive until the last encoder lets go.
#[derive(Default)]
pub struct GridCompositor {
    pool: CanvasPool,
    staging: Staging,
    grid_pq: Option<bool>,
}

impl GridCompositor {
    pub fn available() -> bool {
        driver().is_ok()
    }

    /// Invalidate cached background pixels after a layout or chrome change.
    pub fn clear(&mut self) {
        self.pool.clear();
    }

    /// Freeze a receding preview at its initial size, including the fit bars.
    pub fn thumbnail(
        &mut self,
        buffer: &Arc<DmabufBuffer>,
        rect: Rect,
        pq: bool,
    ) -> Result<DmabufBuffer> {
        let mut canvas = ObserverCanvas::new(rect.width.try_into()?, rect.height.try_into()?)?;
        let target = whole(&canvas.frame().lock().unwrap());
        self.staging.draw(&mut canvas, buffer, target, pq, 0)?;
        Ok(Self::output(&canvas, pq))
    }

    fn background(canvas: &ObserverCanvas, rgba: &[u8], pq: bool) -> Result<()> {
        let mut frame = canvas.frame().lock().unwrap();
        let rect = whole(&frame);
        frame.upload_rgba(rect, rgba)?;
        if pq {
            CanvasParams::target(&frame, rect)?.pack_rgba()?;
        }
        Ok(())
    }

    /// The geometry and chrome change every step, but the allocation can be
    /// reused as soon as the encoder releases it. Fade into the painted card.
    pub fn expansion<'a>(
        &mut self,
        pq: bool,
        size: (u16, u16),
        rgba: &[u8],
        tiles: impl IntoIterator<Item = (&'a Arc<DmabufBuffer>, Rect, u16)>,
    ) -> Result<DmabufBuffer> {
        self.grid_pq = None;
        let (canvas, _) = self.pool.acquire(size)?;
        Self::background(canvas, rgba, pq)?;
        for (buffer, rect, fade) in tiles {
            if fade < 256 {
                self.staging.draw(canvas, buffer, rect, pq, fade)?;
            }
        }
        Ok(Self::output(canvas, pq))
    }

    /// Tiles are disjoint. Call clear when the background or layout changes.
    pub fn grid<'a>(
        &mut self,
        pq: bool,
        size: (u16, u16),
        rgba: &[u8],
        tiles: impl IntoIterator<Item = (&'a Arc<DmabufBuffer>, Rect)>,
    ) -> Result<DmabufBuffer> {
        if self.grid_pq != Some(pq) {
            self.pool.clear();
            self.grid_pq = Some(pq);
        }
        let (canvas, fresh) = self.pool.acquire(size)?;
        if fresh && let Err(e) = Self::background(canvas, rgba, pq) {
            // An uninitialized canvas must never be reused as a cached grid.
            self.pool.clear();
            return Err(e);
        }
        for (i, (buffer, rect)) in tiles.into_iter().enumerate() {
            if canvas
                .grid_tiles
                .get(i)
                .is_some_and(|(r, old)| *r == rect && old.as_ptr() == Arc::as_ptr(buffer))
            {
                continue;
            }
            if let Err(err) = self.staging.draw(canvas, buffer, rect, pq, 0) {
                canvas.grid_tiles.clear();
                return Err(err);
            }
            let entry = (rect, Arc::downgrade(buffer));
            if let Some(old) = canvas.grid_tiles.get_mut(i) {
                *old = entry;
            } else {
                canvas.grid_tiles.push(entry);
            }
        }
        Ok(Self::output(canvas, pq))
    }

    pub fn zoom(
        &mut self,
        background: &DmabufBuffer,
        desktop: &Arc<DmabufBuffer>,
        rect: Rect,
        fade: u16,
    ) -> Result<DmabufBuffer> {
        ensure!(fade <= 256, "invalid grid fade");
        self.grid_pq = None;
        let size = (background.width as u16, background.height as u16);
        let (canvas, _) = self.pool.acquire(size)?;
        let pq = background.is_pq_canvas();
        if let Some(source) = background.device_pq() {
            let src = source.lock().unwrap();
            let frame = canvas.frame().lock().unwrap();
            let mut p = CanvasParams::target(&frame, whole(&frame))?;
            p.source(&src);
            p.fade = fade.into();
            p.launch(kernels()?.fade)?;
        } else {
            background
                .with_gpu_source(|gpu, _| canvas.fade_grid(gpu, fade))
                .context("expected a CUDA backdrop")??;
        }
        self.staging.draw(canvas, desktop, rect, pq, 0)?;
        Ok(Self::output(canvas, pq))
    }

    fn output(canvas: &ObserverCanvas, pq: bool) -> DmabufBuffer {
        if pq {
            DmabufBuffer::from_device_pq(canvas.frame().clone())
        } else {
            DmabufBuffer::from_fitted(canvas.frame().clone())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use vvv_bridge_proto::shm::{LeasePool, Mapping, MappingCache, Preference};

    // Test-only raw readback, bypassing the SDR compatibility view.
    fn words(frame: &DmabufBuffer) -> Result<Vec<u32>> {
        let image = frame.device_pq().unwrap().lock().unwrap();
        Ok(image
            .read_pixels()?
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect())
    }

    // Reuse the CUDA array in the encoder's texture test, including its BGRA
    // swizzle. The texture unit rounds subpixel coordinates to 8 fractional bits.
    pub(crate) fn check_grid_texture(array: usize, linear: &Frame) -> Result<()> {
        let d = driver()?;
        let texture = crate::dmabuf::grid_texture(d, array)?;
        // At a 255 -> 0 discontinuity, rounding both interpolation
        // coordinates and the resulting channel can cost two codes.
        for (w, h, tolerance) in [(49, 35, 1), (160, 100, 1), (320, 200, 0), (481, 301, 2)] {
            let out = Frame::allocate(w, h)?;
            let mut p = CanvasParams::target(&out, whole(&out))?;
            p.sw = linear.width.into();
            p.sh = linear.height.into();
            p.format = Format::Bgra as u32;
            p.src = linear.device_ptr();
            p.src_stride = (linear.pitch / 4) as u32;
            p.tile(false)?;
            let expected = out.read_pixels()?;
            p.src = texture;
            p.src_stride = 0;
            p.tile(false)?;
            let actual = out.read_pixels()?;
            let delta = expected
                .iter()
                .zip(actual)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!(delta <= tolerance, "{w}x{h} max delta {delta}");
        }
        unsafe { ok((d.tex_destroy)(texture), "destroy grid test texture") }
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn expansion_fades_into_chrome_and_preserves_published_frames() -> Result<()> {
        let mut pool = GridCompositor::default();
        let rect = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let bg = [32, 48, 64, 255].repeat(4);
        let sdr = Arc::new(DmabufBuffer::from_bgrx(
            2,
            2,
            [200, 140, 80, 255].repeat(4),
        )?);
        let first = pool.expansion(false, (2, 2), &bg, [(&sdr, rect, 0)])?;
        for (fade, rgb) in [(128, [132, 94, 56]), (256, [64, 48, 32])] {
            let out = pool.expansion(false, (2, 2), &bg, [(&sdr, rect, fade)])?;
            out.with_read(|r| assert_eq!(&r.bytes()[..3], &rgb))?;
        }
        first.with_read(|r| assert_eq!(&r.bytes()[..3], &[200, 140, 80]))?;
        drop(first);

        let src = 123 | (456 << 10) | (789 << 20);
        let hdr = Arc::new(DmabufBuffer::from_bt2020_pq10(2, 2, vec![src; 4])?);
        let dst = from_bgrx(&[64, 48, 32, 255]);
        let mut half = 0;
        for shift in [0, 10, 20] {
            half |= (((src >> shift & 1023) + (dst >> shift & 1023) + 1) >> 1) << shift;
        }
        for (fade, expected) in [(0, src), (128, half), (256, dst)] {
            let out = pool.expansion(true, (2, 2), &bg, [(&hdr, rect, fade)])?;
            assert_eq!(words(&out)?, vec![expected; 4]);
        }
        // A static grid must initialize its own background after the animation.
        let grid = pool.grid(true, (2, 2), &[0; 16], [])?;
        assert_eq!(words(&grid)?, vec![from_bgrx(&[0; 4]); 4]);
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn grid_weights_fractional_edges_and_preserves_thin_lines() -> Result<()> {
        let mut grid = GridCompositor::default();
        let rect = Rect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        // Each of the four 2.5 x 2.5 footprints gets half the central
        // column and half the central row. Only the upper left gets blue.
        let pixels: Vec<_> = (0..25)
            .flat_map(|i| {
                [
                    if i == 0 { 250 } else { 0 },
                    if i / 5 == 2 { 100 } else { 0 },
                    if i % 5 == 2 { 200 } else { 0 },
                    0,
                ]
            })
            .collect();
        let src = Arc::new(DmabufBuffer::from_bgrx(5, 5, pixels)?);
        let frame = grid.grid(false, (4, 4), &[17; 64], [(&src, rect)])?;
        frame.with_read(|guard| {
            let px = guard.bytes().as_chunks::<4>().0;
            assert_eq!(&px[5][..3], &[40, 20, 40]);
            for i in [6, 9, 10] {
                assert_eq!(&px[i][..3], &[0, 20, 40]);
            }
            assert_eq!(&px[4][..3], &[17; 3]);
        })?;
        drop(frame);

        // At 6:1 the line must cover 1/6 of every output pixel at any
        // phase, even if it misses all four taps of a bilinear sampler.
        for phase in 0..6 {
            let mut src = Frame::allocate(12, 12)?;
            let pixels: Vec<_> = (0..144)
                .flat_map(|i| [if i % 6 == phase { 240 } else { 0 }, 0, 0, 255])
                .collect();
            src.upload_rgba(whole(&src), &pixels)?;
            let src = Arc::new(DmabufBuffer::from_fitted(Arc::new(std::sync::Mutex::new(
                src,
            ))));
            let frame = grid.grid(false, (4, 4), &[17; 64], [(&src, rect)])?;
            frame.with_read(|guard| {
                for i in [5, 6, 9, 10] {
                    assert_eq!(&guard.bytes()[4 * i..4 * i + 3], &[0, 0, 40]);
                }
            })?;
            assert_eq!(Arc::strong_count(&src), 1);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn grid_filters_hdr_in_linear_light_before_tone_mapping() -> Result<()> {
        use vvv_bridge_proto::hdr::{pq10, sdr_bgr, sdr_tables};
        let white = pq10(100.);
        let src = Arc::new(DmabufBuffer::from_bt2020_pq10(
            6,
            6,
            [white * 0x100401, 0].repeat(18),
        )?);
        let rect = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut grid = GridCompositor::default();
        let gray = sdr_tables().0[white as usize] / 2.;
        let hdr = grid.grid(true, (1, 1), &[0; 4], [(&src, rect)])?;
        assert_eq!(words(&hdr)?, [pq10(f64::from(gray) * 100.) * 0x100401]);
        let sdr = grid.grid(false, (1, 1), &[0; 4], [(&src, rect)])?;
        sdr.with_read(|g| assert_eq!(&g.bytes()[..3], &sdr_bgr([gray; 3])))?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn linux_white_scales_in_linear_light() -> Result<()> {
        use vvv_bridge_proto::{ScanoutColor, hdr::pq10};
        let mut src = Frame::allocate(8, 2)?;
        let codes = [0u32, 520, 555, 594, 692, 769, 1023];
        let mut pixels = codes.map(|v| v * 0x100401).to_vec();
        pixels.push((594 << 20) | (520 << 10) | 769);
        let bytes = pixels
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect::<Vec<_>>();
        src.upload_rgba(whole(&src), &bytes.repeat(2))?;
        for white in [0, 100, 203, 186] {
            let scale = LinuxPqScale::new(white)?;
            assert_eq!(scale.is_none(), white == 0 || white == 100);
            let frame = linux_scanout(
                src.gpu_source(),
                true,
                ScanoutColor::Bt2020Pq,
                scale.as_ref(),
            )?;
            for row in words(&frame)?.chunks_exact(8) {
                if white == 0 || white == 100 {
                    assert_eq!(&row[..7], &pixels[..7]);
                    continue;
                }
                let expected = [0., 100., 140., 203., 500., 1000., 10000.]
                    .map(|v| pq10(v * 100. / f64::from(white)));
                for (pixel, want) in row.iter().zip(expected) {
                    for shift in [0, 10, 20] {
                        assert!(
                            ((pixel >> shift) & 1023u32).abs_diff(want) <= 1,
                            "{white} {row:?} {expected:?}"
                        );
                    }
                }
                assert_eq!(row[7] & 1023, row[3] & 1023);
                assert_eq!((row[7] >> 10) & 1023, row[1] & 1023);
                assert_eq!(row[7] >> 20, row[5] & 1023);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn linux_xr30_sdr_and_bt2020_pq() -> Result<()> {
        use vvv_bridge_proto::ScanoutColor;
        let mut src = Frame::allocate(6, 2)?;
        let codes = [0u32, 520, 592, 692, 769];
        let mut row = codes.map(|v| v * 0x100401).to_vec();
        row.push(769 << 20);
        let bytes: Vec<_> = row
            .iter()
            .flat_map(|v| (v | 0xc0000000).to_le_bytes())
            .collect();
        src.upload_rgba(whole(&src), &bytes.repeat(2))?;
        let pq = linux_scanout(src.gpu_source(), true, ScanoutColor::Bt2020Pq, None)?;
        assert!(pq.is_gpu() && pq.is_pq_canvas());
        for line in words(&pq)?.chunks_exact(6) {
            assert_eq!(&line[..5], &row[..5]);
            assert_eq!(line[5], 769); // Repack red without changing its PQ code.
        }
        let scale = LinuxPqScale::new(203)?;
        let sdr = linux_scanout(src.gpu_source(), true, ScanoutColor::Srgb, scale.as_ref())?;
        assert!(sdr.is_gpu() && !sdr.is_pq_canvas());
        sdr.with_read(|p| {
            assert_eq!(&p.bytes()[4..8], &[130, 130, 130, 255]);
            assert_eq!(&p.bytes()[20..24], &[0, 0, 192, 255]);
        })?;
        pq.with_read(|p| {
            let luma = [4, 8, 12, 16].map(|i| p.bytes()[i]);
            assert!(luma.windows(2).all(|v| v[0] < v[1]), "{luma:?}");
        })?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn mixed_grid_and_zoom_preserve_raw_pq_and_lease_preferences() -> Result<()> {
        let codes = [520u32, 592, 769].map(|x| x * 0x100401);
        let bytes: Vec<_> = codes.iter().flat_map(|x| x.to_le_bytes()).collect();
        let mut leases = LeasePool::default();
        let fd = leases.publish(&bytes)?.unwrap();
        // SAFETY: the immutable mapping remains leased for the life of the frame.
        let pixels = unsafe { Mapping::with_format(fd, 3, 1, Format::Bt2020Pq10)? };
        let pref = Arc::new(Preference::default());
        pref.set(Format::Nv12);
        let hdr = Arc::new(DmabufBuffer::from_lease(
            3,
            1,
            pixels,
            Format::Bt2020Pq10,
            Some(pref.clone()),
        )?);
        let mut red = Frame::allocate(3, 3)?;
        let rect = whole(&red);
        red.upload_rgba(rect, &[255, 0, 0, 255].repeat(9))?;
        let sdr = Arc::new(DmabufBuffer::from_fitted(Arc::new(std::sync::Mutex::new(
            red,
        ))));
        let mut grid = GridCompositor::default();
        let tile = Rect {
            x: 1,
            y: 1,
            width: 9,
            height: 5,
        };
        let side = Rect {
            x: 11,
            y: 2,
            width: 3,
            height: 3,
        };
        let backdrop = grid.grid(
            true,
            (16, 8),
            &[17, 38, 109, 255].repeat(16 * 8),
            [(&hdr, tile), (&sdr, side)],
        )?;
        assert!(backdrop.bt2020_pq10().is_err());
        let bg = from_bgrx(&[109, 38, 17, 255]);
        let bar = from_bgrx(&[24, 19, 16, 255]);
        let red = from_bgrx(&[0, 0, 255, 255]);
        let pixels = words(&backdrop)?;
        assert_eq!(pixels[0], bg);
        assert_eq!(pixels[16 + 1], bar);
        assert_eq!(pixels[5 * 16 + 9], bar);
        assert_eq!(pixels[2 * 16 + 11], red);
        // Upscaling interpolates between texel centers in linear light.
        let row = &pixels[2 * 16 + 1..2 * 16 + 10];
        assert_eq!([row[1], row[4], row[7]], codes);
        assert_eq!(row[0], codes[0]);
        assert_eq!(row[8], codes[2]);
        assert!(row[1..8].windows(2).all(|v| v[0] < v[1]));
        let mut zoom = GridCompositor::default();
        let mut held = vec![];
        for fade in [0, 128, 256, 55] {
            let frame = zoom.zoom(&backdrop, &hdr, tile, fade)?;
            let actual = words(&frame)?;
            let channel = |shift: u32| {
                let a = (bg >> shift) & 1023;
                let b = (bar >> shift) & 1023;
                (a * (256 - u32::from(fade)) + b * u32::from(fade) + 128) >> 8
            };
            assert_eq!(
                actual[0],
                channel(0) | channel(10) << 10 | channel(20) << 20
            );
            assert_eq!(actual[3 * 16 + 9], codes[2]);
            held.push(frame);
        }
        assert_eq!(words(&held[0])?, pixels);
        assert_eq!(words(&backdrop)?, pixels);
        assert_eq!(pref.get(), Format::Nv12);
        assert_eq!(Arc::strong_count(&hdr), 1);
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn reused_preview_mappings_match_staging_after_republication() -> Result<()> {
        let direct = driver()?.direct_host_reads();
        let (w, h) = (68, 38);
        for format in [
            Format::Bgra,
            Format::Bt2020Pq10,
            Format::Yuv444,
            Format::Nv12,
            Format::Nv12Avc,
        ] {
            let mut leases = LeasePool::default();
            let mut cache = MappingCache::default();
            for generation in 0..3 {
                let bytes: Vec<_> = (0..format.len(w, h).unwrap())
                    .map(|i| (i * 53 + (i >> 7) + generation * 41) as u8)
                    .collect();
                let fd = leases.publish(&bytes)?.unwrap();
                assert_eq!(leases.allocated_bytes(), bytes.len());
                // SAFETY: both mappings own a descriptor for the current
                // publication. The producer waits until both have closed.
                let (fresh, cached) = unsafe {
                    (
                        Mapping::with_format(fd.try_clone()?, w, h, format)?,
                        cache.map(fd, w, h, format)?,
                    )
                };
                let source = |m| DmabufBuffer::from_lease(w, h, m, format, None).map(Arc::new);
                let fresh = source(fresh)?;
                let cached = source(cached)?;
                let mut reference = Staging::default();
                let mut actual = Staging::default();
                for (width, height) in [(68, 38), (17, 11)] {
                    let mut baseline = ObserverCanvas::new(width, height)?;
                    let mut canvas = ObserverCanvas::new(width, height)?;
                    let rect = whole(&canvas.frame().lock().unwrap());
                    for pq in [false, true] {
                        reference.draw(&mut baseline, &fresh, rect, pq, 0)?;
                        let expected = baseline.frame().lock().unwrap().read_pixels()?;
                        actual.draw(&mut canvas, &cached, rect, pq, 0)?;
                        let result = canvas.frame().lock().unwrap().read_pixels()?;
                        assert_eq!(result, expected, "{format:?} {generation} {width} {pq}");
                        assert_eq!(actual.upload.ptr == 0, direct && generation > 0);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn canvas_samples_all_sdr_leases_and_tone_maps_on_device() -> Result<()> {
        let mut grid = GridCompositor::default();
        let mut leases = LeasePool::default();
        for format in [Format::Bgra, Format::Yuv444, Format::Nv12, Format::Nv12Avc] {
            let bytes: Vec<_> = (0..format.len(8, 4).unwrap())
                .map(|i| (i * 53 + 14) as u8)
                .collect();
            let fd = leases.publish(&bytes)?.unwrap();
            // SAFETY: the mapping retains the immutable lease.
            let pixels = unsafe { Mapping::with_format(fd, 8, 4, format)? };
            let src = Arc::new(DmabufBuffer::from_lease(8, 4, pixels, format, None)?);
            let rect = Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 4,
            };
            let frame = grid.grid(true, (8, 4), &[0; 128], [(&src, rect)])?;
            let expected: Vec<_> = (0..32)
                .map(|i| from_bgrx(&format.bgr(&bytes, 8, 32, i)))
                .collect();
            assert_eq!(words(&frame)?, expected, "{format:?}");
            // Downscale the same planes for an SDR viewer. Each 4x4 block
            // contributes all 16 RGB samples, including shared NV12 chroma.
            let small = Rect {
                width: 2,
                height: 1,
                ..rect
            };
            let thumb = grid.grid(false, (2, 1), &[0; 8], [(&src, small)])?;
            thumb.with_read(|guard| {
                for x in 0..2 {
                    let mut sum = [0u32; 3];
                    for i in 0..16 {
                        let index = (i / 4) * 8 + x * 4 + i % 4;
                        let bgr = format.bgr(&bytes, 8, 32, index);
                        for c in 0..3 {
                            sum[c] += u32::from(bgr[c]);
                        }
                    }
                    let expected = sum.map(|v| (v as f32 / 16.).round_ties_even() as u8);
                    assert_eq!(guard.bytes()[4 * x..4 * x + 3], expected, "{format:?}");
                }
            })?;
            frame.with_read(|g| {
                for (pixel, word) in g.bytes().as_chunks::<4>().0.iter().zip(&expected) {
                    assert_eq!(pixel[..3], vvv_bridge_proto::hdr::bgr(*word));
                }
            })?;
        }
        Ok(())
    }
}
