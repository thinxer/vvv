//! Reusable device-local NV12/YUV444 surfaces and 1-pass RGBA/BGRA conversion kernels.
use crate::{GpuSource, GpuSourceData, driver::*, overlay::Stamp};
use anyhow::{Result, ensure};
use std::{ffi::c_void, ptr, sync::OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ColorSpace {
    Bt709Limited = 0,
    Bt709Full = 1,
    Bt601Limited = 2,
}

#[derive(Clone, Copy)]
struct YuvKernels {
    nv12_linear: usize,
    nv12_tex: usize,
    yuv444_linear: usize,
    yuv444_tex: usize,
}

fn kernels() -> Result<YuvKernels> {
    static KERNELS: OnceLock<Result<YuvKernels, String>> = OnceLock::new();
    KERNELS
        .get_or_init(|| {
            (|| -> Result<_> {
                let d = driver()?;
                let _ctx = d.enter()?;
                let mut module = 0;
                let mut nv12_linear = 0;
                let mut nv12_tex = 0;
                let mut yuv444_linear = 0;
                let mut yuv444_tex = 0;
                unsafe {
                    ok(
                        (d.load_module)(&mut module, concat!(include_str!("nv12.ptx"), "\0").as_ptr()),
                        "load YUV kernels",
                    )?;
                    ok(
                        (d.function)(
                            &mut nv12_linear,
                            module,
                            c"to_nv12_linear".as_ptr().cast(),
                        ),
                        "find to_nv12_linear kernel",
                    )?;
                    ok(
                        (d.function)(&mut nv12_tex, module, c"to_nv12_tex".as_ptr().cast()),
                        "find to_nv12_tex kernel",
                    )?;
                    ok(
                        (d.function)(
                            &mut yuv444_linear,
                            module,
                            c"to_yuv444_linear".as_ptr().cast(),
                        ),
                        "find to_yuv444_linear kernel",
                    )?;
                    ok(
                        (d.function)(
                            &mut yuv444_tex,
                            module,
                            c"to_yuv444_tex".as_ptr().cast(),
                        ),
                        "find to_yuv444_tex kernel",
                    )?;
                }
                Ok(YuvKernels {
                    nv12_linear,
                    nv12_tex,
                    yuv444_linear,
                    yuv444_tex,
                })
            })()
            .map_err(|e| e.to_string())
        })
        .as_ref()
        .copied()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

struct PlanarSurface {
    ptr: u64,
    width: u32,
    height: u32,
    pitch: u32,
}

impl PlanarSurface {
    fn new(width: u32, height: u32, height_mul: usize, height_div: usize, label: &str) -> Result<Self> {
        ensure!(
            width > 0 && width <= 8192 && height > 0 && height <= 8192 && (width | height) % 2 == 0,
            "invalid {label} surface size {width}x{height}"
        );
        let d = driver()?;
        let _ctx = d.enter()?;
        let pitch = width.next_multiple_of(256);
        let ptr = d.alloc_mem(pitch as usize * height as usize * height_mul / height_div)?;
        Ok(Self {
            ptr,
            width,
            height,
            pitch,
        })
    }

    fn convert(
        &mut self,
        (linear_fn, tex_fn): (usize, usize),
        (grid_x, grid_y): (u32, u32),
        (block_x, block_y): (u32, u32),
        src: GpuSource,
        top: u32,
        color: ColorSpace,
        badge: Option<&Stamp>,
        label: &str,
    ) -> Result<()> {
        let src_w = src.width();
        let src_h = src.height();
        ensure!(
            src_w > 0 && src_w <= self.width && top < src_h && top % 2 == 0,
            "invalid {label} conversion source {}x{} into {}x{} at top={top}",
            src_w,
            src_h,
            self.width,
            self.height
        );
        let src_rows = (src_h - top).min(self.height);
        ensure!(src_rows > 0, "empty {label} slice");

        let (mut badge_ptr, mut bx, mut by, mut bw, mut bh, mut badge_stride) =
            (0u64, 0i32, 0i32, 0i32, 0i32, 0i32);
        if let Some(stamp) = badge {
            let (rx, ry, rw, rh) = stamp.rect(src_w as usize, src_h as usize, true);
            if rw > 0 && rh > 0 {
                badge_ptr = stamp.gpu_ptr()?;
                bx = rx as i32;
                by = ry as i32;
                bw = rw as i32;
                bh = rh as i32;
                badge_stride = stamp.width() as i32;
            }
        }

        let mut dst_ptr = self.ptr;
        let mut dst_pitch = self.pitch as i32;
        let mut dst_width = self.width as i32;
        let mut dst_height = self.height as i32;
        let mut s_width = src_w as i32;
        let mut s_top = top as i32;
        let mut s_rows = src_rows as i32;
        let mut is_bgra = i32::from(src.is_bgra());
        let mut color_mode = color as i32;

        let d = driver()?;
        let _ctx = d.enter()?;
        let arg = |p: *const c_void| p.cast_mut();
        unsafe {
            match src.data {
                GpuSourceData::Linear { ptr, pitch } => {
                    let mut src_ptr = ptr;
                    let mut s_pitch = pitch as i32;
                    let mut args = [
                        arg((&raw mut src_ptr).cast()),
                        arg((&raw mut s_pitch).cast()),
                        arg((&raw mut dst_ptr).cast()),
                        arg((&raw mut dst_pitch).cast()),
                        arg((&raw mut dst_width).cast()),
                        arg((&raw mut dst_height).cast()),
                        arg((&raw mut s_width).cast()),
                        arg((&raw mut s_top).cast()),
                        arg((&raw mut s_rows).cast()),
                        arg((&raw mut is_bgra).cast()),
                        arg((&raw mut color_mode).cast()),
                        arg((&raw mut badge_ptr).cast()),
                        arg((&raw mut bx).cast()),
                        arg((&raw mut by).cast()),
                        arg((&raw mut bw).cast()),
                        arg((&raw mut bh).cast()),
                        arg((&raw mut badge_stride).cast()),
                    ];
                    ok(
                        (d.launch)(
                            linear_fn,
                            grid_x,
                            grid_y,
                            1,
                            block_x,
                            block_y,
                            1,
                            0,
                            0,
                            args.as_mut_ptr(),
                            ptr::null_mut(),
                        ),
                        "convert linear source to YUV",
                    )?;
                }
                GpuSourceData::Texture { tex } => {
                    let mut src_tex = tex;
                    let mut args = [
                        arg((&raw mut src_tex).cast()),
                        arg((&raw mut dst_ptr).cast()),
                        arg((&raw mut dst_pitch).cast()),
                        arg((&raw mut dst_width).cast()),
                        arg((&raw mut dst_height).cast()),
                        arg((&raw mut s_width).cast()),
                        arg((&raw mut s_top).cast()),
                        arg((&raw mut s_rows).cast()),
                        arg((&raw mut is_bgra).cast()),
                        arg((&raw mut color_mode).cast()),
                        arg((&raw mut badge_ptr).cast()),
                        arg((&raw mut bx).cast()),
                        arg((&raw mut by).cast()),
                        arg((&raw mut bw).cast()),
                        arg((&raw mut bh).cast()),
                        arg((&raw mut badge_stride).cast()),
                    ];
                    ok(
                        (d.launch)(
                            tex_fn,
                            grid_x,
                            grid_y,
                            1,
                            block_x,
                            block_y,
                            1,
                            0,
                            0,
                            args.as_mut_ptr(),
                            ptr::null_mut(),
                        ),
                        "convert texture source to YUV",
                    )?;
                }
            }
            ok((d.sync)(), "finish YUV conversion")
        }
    }
}

impl Drop for PlanarSurface {
    fn drop(&mut self) {
        if let Ok(d) = driver()
            && let Ok(_ctx) = d.enter()
        {
            d.free_mem(self.ptr);
        }
    }
}

pub struct Nv12Surface(PlanarSurface);

impl Nv12Surface {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Ok(Self(PlanarSurface::new(width, height, 3, 2, "NV12")?))
    }

    pub fn device_ptr(&self) -> u64 {
        self.0.ptr
    }

    pub fn pitch(&self) -> u32 {
        self.0.pitch
    }

    pub fn convert(
        &mut self,
        src: GpuSource,
        top: u32,
        color: ColorSpace,
        badge: Option<&Stamp>,
    ) -> Result<()> {
        let k = kernels()?;
        let grid = (self.0.width.div_ceil(32), self.0.height.div_ceil(16));
        self.0.convert(
            (k.nv12_linear, k.nv12_tex),
            grid,
            (16, 8),
            src,
            top,
            color,
            badge,
            "NV12",
        )
    }
}

pub struct Yuv444Surface(PlanarSurface);

impl Yuv444Surface {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Ok(Self(PlanarSurface::new(width, height, 3, 1, "YUV444")?))
    }

    pub fn device_ptr(&self) -> u64 {
        self.0.ptr
    }

    pub fn pitch(&self) -> u32 {
        self.0.pitch
    }

    pub fn convert(
        &mut self,
        src: GpuSource,
        top: u32,
        color: ColorSpace,
        badge: Option<&Stamp>,
    ) -> Result<()> {
        let k = kernels()?;
        let grid = (self.0.width.div_ceil(16), self.0.height.div_ceil(16));
        self.0.convert(
            (k.yuv444_linear, k.yuv444_tex),
            grid,
            (16, 16),
            src,
            top,
            color,
            badge,
            "YUV444",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Frame;

    fn upload_rgba(frame: &Frame, rgba: &[u8]) -> Result<()> {
        let d = driver()?;
        let _ctx = d.enter()?;
        unsafe {
            ok(
                (d.copy)(&Copy2D {
                    src: CopySide {
                        kind: 1,
                        host: rgba.as_ptr() as usize,
                        pitch: usize::from(frame.width) * 4,
                        ..Default::default()
                    },
                    dst: CopySide {
                        kind: 2,
                        device: frame.device_ptr(),
                        pitch: frame.pitch,
                        ..Default::default()
                    },
                    width: usize::from(frame.width) * 4,
                    height: usize::from(frame.height),
                }),
                "upload color fixture",
            )
        }
    }

    fn download_planes(surface: &PlanarSurface, rows: usize) -> Result<Vec<u8>> {
        let d = driver()?;
        let _ctx = d.enter()?;
        let w = surface.width as usize;
        let mut actual = vec![0u8; w * rows];
        unsafe {
            ok(
                (d.copy)(&Copy2D {
                    src: CopySide {
                        kind: 2,
                        device: surface.ptr,
                        pitch: surface.pitch as usize,
                        ..Default::default()
                    },
                    dst: CopySide {
                        kind: 1,
                        host: actual.as_mut_ptr() as usize,
                        pitch: w,
                        ..Default::default()
                    },
                    width: w,
                    height: rows,
                }),
                "read test surface",
            )?;
        }
        Ok(actual)
    }

    fn download_nv12(surface: &Nv12Surface) -> Result<Vec<u8>> {
        download_planes(&surface.0, surface.0.height as usize * 3 / 2)
    }

    fn download_yuv444(surface: &Yuv444Surface) -> Result<Vec<u8>> {
        download_planes(&surface.0, surface.0.height as usize * 3)
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn offset_and_padded_nv12_tile() -> Result<()> {
        let frame = Frame::allocate(2, 4)?;
        let mut tile = Nv12Surface::new(2, 4)?;
        // Two rows of green above the tile, then a red row and a blue row.
        let rgba = [
            [0, 255, 0, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
        ]
        .into_iter()
        .flat_map(|pixel: [u8; 4]| pixel.repeat(2))
        .collect::<Vec<_>>();
        upload_rgba(&frame, &rgba)?;
        for (color, red, blue, u, v) in [
            (ColorSpace::Bt709Full, 54, 18, 177, 186),
            (ColorSpace::Bt709Limited, 63, 32, 171, 179),
            (ColorSpace::Bt601Limited, 81, 41, 165, 175),
        ] {
            tile.convert(frame.gpu_source(), 2, color, None)?;
            let actual = download_nv12(&tile)?;
            assert_eq!(
                actual,
                [red, red, blue, blue, blue, blue, blue, blue, u, v, u, v]
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn offset_and_padded_yuv444_tile() -> Result<()> {
        let frame = Frame::allocate(2, 4)?;
        let mut tile = Yuv444Surface::new(2, 4)?;
        let rgba = [
            [0, 255, 0, 255],
            [0, 255, 0, 255],
            [255, 0, 0, 255],
            [0, 0, 255, 255],
        ]
        .into_iter()
        .flat_map(|pixel: [u8; 4]| pixel.repeat(2))
        .collect::<Vec<_>>();
        upload_rgba(&frame, &rgba)?;
        for (color, r_y, r_u, r_v, b_y, b_u, b_v) in [
            (ColorSpace::Bt709Full, 54, 99, 255, 18, 255, 116),
            (ColorSpace::Bt709Limited, 63, 102, 240, 32, 240, 118),
            (ColorSpace::Bt601Limited, 81, 90, 240, 41, 240, 110),
        ] {
            tile.convert(frame.gpu_source(), 2, color, None)?;
            let actual = download_yuv444(&tile)?;
            assert_eq!(
                actual,
                [
                    r_y, r_y, b_y, b_y, b_y, b_y, b_y, b_y, // Y
                    r_u, r_u, b_u, b_u, b_u, b_u, b_u, b_u, // U
                    r_v, r_v, b_v, b_v, b_v, b_v, b_v, b_v, // V
                ]
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn bgra_input_non_16_padding_and_status_badge_blend() -> Result<()> {
        // Test 320x200 source into 320x208 (non-16-aligned height clamping) with BGRA source + badge.
        let (w, h) = (320u32, 200u32);
        let frame = Frame::allocate(w, h)?;
        // Fill frame with BGRA red = [0, 0, 255, 255] so BGRX->RGB interprets [B=0, G=0, R=255].
        let bgra = [0u8, 0, 255, 255].repeat((w * h) as usize);
        upload_rgba(&frame, &bgra)?;
        let src = GpuSource::linear(frame.device_ptr(), frame.pitch as u32, w, h, true);
        let badge = Stamp::status("Apple", 2);
        let mut surface = Nv12Surface::new(w, h.next_multiple_of(16))?;
        surface.convert(src, 0, ColorSpace::Bt601Limited, Some(&badge))?;
        let nv12 = download_nv12(&surface)?;
        let y_plane = &nv12[..surface.0.width as usize * surface.0.height as usize];
        // Pure red in BT.601 limited has Y = 81.
        assert_eq!(y_plane[0], 81);
        // Padded rows 200..208 clamp to bottom row 199 (pure red -> Y=81).
        assert_eq!(y_plane[207 * w as usize], 81);
        // LowerLeft badge sits at x=12, y=200-32-12=156; blended pixel differs from 81.
        assert_ne!(y_plane[156 * w as usize + 12], 81);
        Ok(())
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn texture_source_matches_linear_for_nv12_and_observer_fit() -> Result<()> {
        use crate::overlay::{ObserverCanvas, ObserverCursor};
        let (w, h) = (320u32, 200u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = (x & 0xff) as u8;
                bgra[i + 1] = (y & 0xff) as u8;
                bgra[i + 2] = ((x + y) & 0xff) as u8;
                bgra[i + 3] = 255;
            }
        }

        // Linear reference
        let frame = Frame::allocate(w, h)?;
        upload_rgba(&frame, &bgra)?;
        let linear_src = GpuSource::linear(frame.device_ptr(), frame.pitch as u32, w, h, true);

        // CUarray + CUtexObject source (same texture path used by Vulkan OPAQUE_FD scanouts)
        let d = driver()?;
        let _ctx = d.enter()?;
        let lib = unsafe { libloading::Library::new("libcuda.so.1")? };
        let array_create = unsafe {
            *lib.get::<unsafe extern "C" fn(*mut usize, *const Array3dDescriptor) -> i32>(
                b"cuArray3DCreate_v2",
            )?
        };
        let array_destroy =
            unsafe { *lib.get::<unsafe extern "C" fn(usize) -> i32>(b"cuArrayDestroy")? };
        let desc = Array3dDescriptor {
            width: w as usize,
            height: h as usize,
            depth: 0,
            format: CU_AD_FORMAT_UNSIGNED_INT8,
            num_channels: 4,
            flags: 0,
            _pad: 0,
        };
        let mut array = 0usize;
        unsafe { ok(array_create(&mut array, &desc), "create test CUarray")? };
        let copy_to_array = Copy2D {
            src: CopySide {
                kind: 1,
                host: bgra.as_ptr() as usize,
                pitch: w as usize * 4,
                ..Default::default()
            },
            dst: CopySide {
                kind: CU_MEMORYTYPE_ARRAY,
                array,
                ..Default::default()
            },
            width: w as usize * 4,
            height: h as usize,
        };
        unsafe { ok((d.copy)(&copy_to_array), "upload BGRA to CUarray")? };
        let rdesc = ResourceDesc {
            res_type: CU_RESOURCE_TYPE_ARRAY,
            array,
            ..Default::default()
        };
        let tdesc = TextureDesc {
            address_mode: [CU_TR_ADDRESS_MODE_CLAMP; 3],
            filter_mode: CU_TR_FILTER_MODE_POINT,
            flags: CU_TRSF_READ_AS_INTEGER,
            ..Default::default()
        };
        let mut tex = 0u64;
        unsafe {
            ok(
                (d.tex_create)(&mut tex, &rdesc, &tdesc, ptr::null()),
                "create test CUtexObject",
            )?
        };
        let tex_src = GpuSource::texture(tex, w, h, true);
        crate::hdr::canvas::tests::check_grid_texture(array, &frame)?;

        let badge = Stamp::status("Apple", 2);
        crate::hdr::tests::check_sdr_sources([linear_src, tex_src], &bgra, &badge)?;
        let mut nv12_lin = Nv12Surface::new(w, h.next_multiple_of(16))?;
        let mut nv12_tex = Nv12Surface::new(w, h.next_multiple_of(16))?;
        nv12_lin.convert(linear_src, 0, ColorSpace::Bt709Limited, Some(&badge))?;
        nv12_tex.convert(tex_src, 0, ColorSpace::Bt709Limited, Some(&badge))?;
        assert_eq!(download_nv12(&nv12_lin)?, download_nv12(&nv12_tex)?);

        let mut yuv444_lin = Yuv444Surface::new(w, h.next_multiple_of(16))?;
        let mut yuv444_tex = Yuv444Surface::new(w, h.next_multiple_of(16))?;
        yuv444_lin.convert(linear_src, 0, ColorSpace::Bt709Full, Some(&badge))?;
        yuv444_tex.convert(tex_src, 0, ColorSpace::Bt709Full, Some(&badge))?;
        assert_eq!(download_yuv444(&yuv444_lin)?, download_yuv444(&yuv444_tex)?);

        let cursor = ObserverCursor {
            position: (80, 60),
            hotspot: (2, 2),
            width: 4,
            height: 4,
            serial: 1,
            pixels: vec![0x80ff_0000; 16].into(),
        };
        let mut canvas_lin = ObserverCanvas::new(160, 240)?;
        let mut canvas_tex = ObserverCanvas::new(160, 240)?;
        canvas_lin.fit(linear_src, Some(&badge), Some(&cursor))?;
        canvas_tex.fit(tex_src, Some(&badge), Some(&cursor))?;
        assert_eq!(canvas_lin.read_bgra()?, canvas_tex.read_bgra()?);

        unsafe {
            (d.tex_destroy)(tex);
            array_destroy(array);
        }
        Ok(())
    }
}
