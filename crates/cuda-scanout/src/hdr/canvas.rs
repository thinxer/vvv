// SPDX-License-Identifier: MIT
//! Pitched, packed P3 PQ canvases for the picker and its zoom transitions.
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
                "upload PQ data",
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
    _pad: u32,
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
        self.format = Format::P3Pq10 as u32;
    }

    fn tile(mut self) -> Result<()> {
        let (x, y, w, h) = viewport(
            self.sw as usize,
            self.sh as usize,
            self.w as usize,
            self.h as usize,
        );
        (self.left, self.top, self.fw, self.fh) = (x as u32, y as u32, w as u32, h as u32);
        (self.linear, self.pq) = encode_tables()?;
        self.launch(kernels()?.tile)
    }

    // Only use in place at 1:1 scale. Each thread owns a single u32.
    fn pack_rgba(mut self) -> Result<()> {
        self.src = self.dst;
        self.src_stride = self.dst_stride;
        (self.sw, self.sh) = (self.w, self.h);
        self.tile()
    }

    fn launch(mut self, kernel: usize) -> Result<()> {
        let d = driver()?;
        let _ctx = d.enter()?;
        let mut args = [(&raw mut self).cast()];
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
                "launch PQ canvas kernel",
            )?;
            ok((d.sync)(), "finish PQ canvas kernel")
        }
    }
}

/// Produce RGBA only for an SDR reader of an existing HDR canvas.
pub(crate) fn display(src: &Frame) -> Result<Frame> {
    static TABLES: LazyLock<Tables> = LazyLock::new(|| {
        let (decode, encode) = vvv_bridge_proto::hdr::sdr_tables();
        upload_tables(decode, encode)
    });
    let (decode, encode) = TABLES.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
    let dst = Frame::allocate(src.width.into(), src.height.into())?;
    let mut p = CanvasParams::target(&dst, whole(&dst))?;
    p.source(src);
    (p.linear, p.pq) = (decode.ptr, encode.ptr);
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
    ) -> Result<()> {
        if let Some(pq) = buffer.device_pq() {
            let src = pq.lock().unwrap();
            let mut p = CanvasParams::target(&canvas.frame().lock().unwrap(), rect)?;
            p.source(&src);
            return p.tile();
        }
        if let Some(result) = buffer.with_gpu_source(|gpu, _| canvas.preview(gpu, rect)) {
            result?;
            return CanvasParams::target(&canvas.frame().lock().unwrap(), rect)?.pack_rgba();
        }
        let mut p = CanvasParams::target(&canvas.frame().lock().unwrap(), rect)?;
        let raw = buffer.without_badge();
        (p.sw, p.sh, p.src_stride) = (raw.width, raw.height, raw.width);
        ensure!(
            (1..=8192).contains(&p.sw) && (1..=8192).contains(&p.sh),
            "invalid PQ preview size"
        );
        let pixels = p.sw as usize * p.sh as usize;
        let format = if let Some(words) = raw.pq_canvas() {
            ensure!(words.len() == pixels, "invalid packed preview");
            self.last = Weak::new();
            self.upload.write(words)?;
            Format::P3Pq10
        } else {
            let (format, bytes) = raw.preview_planes().context("missing PQ preview planes")?;
            if self.last.as_ptr() != Arc::as_ptr(buffer) {
                let len = if format == Format::Bgra {
                    Some(pixels * 4)
                } else {
                    format.len(p.sw, p.sh)
                };
                ensure!(len == Some(bytes.len()), "invalid preview planes");
                self.last = Weak::new();
                self.upload.write(bytes)?;
                if raw.lease_format().is_some() {
                    self.last = Arc::downgrade(buffer);
                }
            }
            format
        };
        p.src = self.upload.ptr;
        p.format = format as u32;
        p.tile()
    }
}

/// Use separate pools for the static grid and zoom output. An outstanding
/// frame keeps its own allocation alive until the last encoder lets go.
#[derive(Default)]
pub struct PqCompositor {
    pool: CanvasPool,
    staging: Staging,
}

impl PqCompositor {
    pub fn available() -> bool {
        driver().is_ok()
    }

    /// Invalidate cached background pixels after a layout or chrome change.
    pub fn clear(&mut self) {
        self.pool.clear();
    }

    pub fn grid<'a>(
        &mut self,
        size: (u16, u16),
        rgba: &[u8],
        tiles: impl IntoIterator<Item = (&'a Arc<DmabufBuffer>, Rect)>,
    ) -> Result<DmabufBuffer> {
        let (canvas, fresh) = self.pool.acquire(size)?;
        if fresh {
            let prepare = || -> Result<()> {
                let mut frame = canvas.frame().lock().unwrap();
                let rect = whole(&frame);
                frame.upload_rgba(rect, rgba)?;
                CanvasParams::target(&frame, rect)?.pack_rgba()
            };
            if let Err(e) = prepare() {
                // An uninitialized canvas must never be reused as a cached grid.
                self.pool.clear();
                return Err(e);
            }
        }
        for (buffer, rect) in tiles {
            self.staging.draw(canvas, buffer, rect)?;
        }
        Ok(DmabufBuffer::from_device_pq(canvas.frame().clone()))
    }

    pub fn zoom(
        &mut self,
        background: &DmabufBuffer,
        desktop: &Arc<DmabufBuffer>,
        rect: Rect,
        fade: u16,
    ) -> Result<DmabufBuffer> {
        ensure!(fade <= 256, "invalid PQ fade");
        let source = background
            .device_pq()
            .context("expected a CUDA PQ backdrop")?;
        let size = {
            let src = source.lock().unwrap();
            (src.width, src.height)
        };
        let (canvas, _) = self.pool.acquire(size)?;
        let src = source.lock().unwrap();
        {
            let frame = canvas.frame().lock().unwrap();
            let mut p = CanvasParams::target(&frame, whole(&frame))?;
            p.source(&src);
            p.fade = fade.into();
            p.launch(kernels()?.fade)?;
        }
        drop(src);
        self.staging.draw(canvas, desktop, rect)?;
        Ok(DmabufBuffer::from_device_pq(canvas.frame().clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_bridge_proto::shm::{LeasePool, Mapping, Preference};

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

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn mixed_grid_and_zoom_preserve_raw_pq_and_lease_preferences() -> Result<()> {
        let codes = [520u32, 592, 769].map(|x| x * 0x100401);
        let bytes: Vec<_> = codes.iter().flat_map(|x| x.to_le_bytes()).collect();
        let mut leases = LeasePool::default();
        let fd = leases.publish(&bytes)?.unwrap();
        // SAFETY: the immutable mapping remains leased for the life of the frame.
        let pixels = unsafe { Mapping::with_format(fd, 3, 1, Format::P3Pq10)? };
        let pref = Arc::new(Preference::default());
        pref.set(Format::Nv12);
        let hdr = Arc::new(DmabufBuffer::from_lease(
            3,
            1,
            pixels,
            Format::P3Pq10,
            Some(pref.clone()),
        )?);
        let mut red = Frame::allocate(3, 3)?;
        let rect = whole(&red);
        red.upload_rgba(rect, &[255, 0, 0, 255].repeat(9))?;
        let sdr = Arc::new(DmabufBuffer::from_fitted(Arc::new(std::sync::Mutex::new(
            red,
        ))));
        let mut grid = PqCompositor::default();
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
            (16, 8),
            &[17, 38, 109, 255].repeat(16 * 8),
            [(&hdr, tile), (&sdr, side)],
        )?;
        assert!(backdrop.p3_pq10().is_err());
        let bg = from_bgrx(&[109, 38, 17, 255]);
        let bar = from_bgrx(&[24, 19, 16, 255]);
        let red = from_bgrx(&[0, 0, 255, 255]);
        let pixels = words(&backdrop)?;
        assert_eq!(pixels[0], bg);
        assert_eq!(pixels[16 + 1], bar);
        assert_eq!(pixels[5 * 16 + 9], bar);
        assert_eq!(pixels[2 * 16 + 11], red);
        for (x, code) in codes.iter().enumerate() {
            assert_eq!(&pixels[2 * 16 + 1 + x * 3..2 * 16 + 4 + x * 3], &[*code; 3]);
        }
        let mut zoom = PqCompositor::default();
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
    fn canvas_samples_all_sdr_leases_and_tone_maps_on_device() -> Result<()> {
        let mut grid = PqCompositor::default();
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
            let frame = grid.grid((8, 4), &[0; 128], [(&src, rect)])?;
            let expected: Vec<_> = (0..32)
                .map(|i| from_bgrx(&format.bgr(&bytes, 8, 32, i)))
                .collect();
            assert_eq!(words(&frame)?, expected, "{format:?}");
            frame.with_read(|g| {
                for (pixel, word) in g.bytes().as_chunks::<4>().0.iter().zip(&expected) {
                    assert_eq!(pixel[..3], vvv_bridge_proto::hdr::bgr(*word));
                }
            })?;
        }
        Ok(())
    }
}
