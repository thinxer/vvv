//! Full-range Display P3 (D65) RGB, SMPTE ST 2084, 10 bits per component.
//! SDR desktop reference white is 203 cd/m² (ITU-R BT.2408).
use crate::driver::{driver, ok};
use anyhow::{Result, ensure};
use std::sync::LazyLock;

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
    code(0.822462 * r + 0.177538 * g)
        | code(0.033194 * r + 0.966806 * g) << 10
        | code(0.017083 * r + 0.072397 * g + 0.910520 * b) << 20
}

fn load_kernel() -> Result<usize> {
    let d = driver()?;
    let _ctx = d.enter()?;
    let mut module = 0;
    let mut kernel = 0;
    unsafe {
        ok(
            (d.load_module)(&mut module, concat!(include_str!("pq.ptx"), "\0").as_ptr()),
            "load PQ kernel",
        )?;
        ok(
            (d.function)(&mut kernel, module, c"pq_to_yuv".as_ptr().cast()),
            "find PQ kernel",
        )?;
    }
    Ok(kernel)
}

/// Reusable 10-bit NVENC input, followed in the same allocation by tightly
/// packed RGB10 upload space. Only the pitched YUV planes are registered.
pub struct PqSurface {
    yuv: u64,
    rgb: u64,
    width: u32,
    height: u32,
    pitch: u32,
    full_chroma: bool,
    kernel: usize,
}

impl PqSurface {
    pub fn new(width: u32, height: u32, full_chroma: bool) -> Result<Self> {
        ensure!(
            (2..=8192).contains(&width)
                && (2..=8192).contains(&height)
                && (width | height).is_multiple_of(2),
            "invalid PQ surface size {width}x{height}"
        );
        static KERNEL: LazyLock<Result<usize, String>> =
            LazyLock::new(|| load_kernel().map_err(|e| e.to_string()));
        let kernel = *KERNEL.as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
        let pitch = (width * 2).next_multiple_of(256);
        let rows = if full_chroma {
            3 * height
        } else {
            height + height / 2
        };
        let yuv_bytes = pitch * rows;
        let d = driver()?;
        let _ctx = d.enter()?;
        let yuv = d.alloc_mem((yuv_bytes + width * height * 4) as usize)?;
        Ok(Self {
            yuv,
            rgb: yuv + u64::from(yuv_bytes),
            width,
            height,
            pitch,
            full_chroma,
            kernel,
        })
    }

    pub fn device_ptr(&self) -> u64 {
        self.yuv
    }

    /// Byte stride, including padding, for every YUV plane.
    pub fn pitch(&self) -> u32 {
        self.pitch
    }

    /// Upload only the real rows of a strip. The kernel pads to the coded height.
    pub fn convert(&mut self, pixels: &[u32], mut rows: u32) -> Result<()> {
        ensure!(
            (2..=self.height).contains(&rows)
                && rows.is_multiple_of(2)
                && pixels.len() == (self.width * rows) as usize,
            "invalid PQ strip"
        );
        let mut stride = self.pitch / 2;
        let mut full_chroma = u32::from(self.full_chroma);
        let mut args = [
            (&raw mut self.rgb).cast(),
            (&raw mut self.yuv).cast(),
            (&raw mut self.width).cast(),
            (&raw mut rows).cast(),
            (&raw mut self.height).cast(),
            (&raw mut stride).cast(),
            (&raw mut full_chroma).cast(),
        ];
        let d = driver()?;
        let _ctx = d.enter()?;
        // The input slice covers exactly the uploaded rows. Each 16x8 block
        // writes 32x16 pixels, bounded by the even, validated surface size.
        unsafe {
            ok(
                (d.htod)(self.rgb, pixels.as_ptr().cast(), size_of_val(pixels)),
                "upload PQ strip",
            )?;
            ok(
                (d.launch)(
                    self.kernel,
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
            )?;
            ok((d.sync)(), "finish PQ conversion")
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
mod tests {
    use super::*;

    #[test]
    fn pq_rejects_unsupported_dimensions_before_loading_cuda() {
        for (width, height) in [(0, 2), (2, 0), (3, 2), (2, 3), (8194, 2), (2, 8194)] {
            assert!(PqSurface::new(width, height, true).is_err());
        }
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU and driver"]
    fn pq_planes_have_limited_range_and_repeat_the_last_row() -> Result<()> {
        use crate::driver::{Copy2D, CopySide};
        let pixels = [0, 0x3fff_ffff, 1023, 1023 << 20]; // black, white, red, blue
        for full in [true, false] {
            let mut surface = PqSurface::new(2, 4, full)?;
            assert!(surface.convert(&pixels, 4).is_err());
            assert!(surface.convert(&pixels[..2], 1).is_err());
            surface.convert(&pixels, 2)?;
            let mut expected = vec![64, 940, 250, 127, 250, 127, 250, 127];
            if full {
                expected.extend([512, 512, 409, 960, 409, 960, 409, 960]); // U
                expected.extend([512, 512, 960, 471, 960, 471, 960, 471]); // V
            } else {
                expected.extend([598, 614, 685, 715]); // UV averaged before quantization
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
    fn sdr_white_has_expected_pq_code() {
        let white = from_bgrx(&[255; 4]);
        assert!((591..=595).contains(&(white & 1023)));
        assert!((591..=595).contains(&((white >> 10) & 1023)));
        assert!((591..=595).contains(&((white >> 20) & 1023)));
    }
}
