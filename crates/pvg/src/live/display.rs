use super::{
    Device,
    ram::{wide, word},
};
use anyhow::{Context, Result, bail, ensure};

impl Device {
    pub(super) fn display_command(&mut self, op: u16, p: &[u8]) -> Result<()> {
        let a = self.display;
        let r = &self.ram;
        ensure!(a != 0 && word(p, 0)? == 0, "inactive display");
        match op {
            4 => {
                ensure!(p.len() >= 44 && word(p, 4)? == 0, "invalid cursor glyph");
                // The kernel task owns the BGRA glyph. Copy only visible
                // bytes, preserving its hotspot and validating its checksum.
                let size = word(p, 32)?;
                let (width, height) = (size & 65535, size >> 16);
                ensure!(
                    (1..=256).contains(&width) && (1..=256).contains(&height),
                    "bad cursor size"
                );
                let pitch = wide(p, 24)?;
                let row = u64::from(width) * 4;
                let len = pitch
                    .checked_mul(u64::from(height - 1))
                    .and_then(|n| n.checked_add(row))
                    .context("cursor overflow")?;
                ensure!(
                    pitch >= row && pitch <= 16 << 20 && len <= wide(p, 16)?,
                    "bad cursor layout"
                );
                let task = self.tasks.get(&0).context("no kernel task")?;
                let bytes = task.read(r, wide(p, 8)?, len)?;
                let pixels: Vec<u8> = bytes
                    .chunks(pitch as usize)
                    .flat_map(|line| line[..row as usize].iter().copied())
                    .collect();
                let sum = word(p, 40)?;
                ensure!(
                    sum == 0
                        || sum
                            == pixels
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .fold(0u32, |n, b| n.wrapping_add(u32::from_le_bytes(*b))),
                    "bad cursor sum"
                );
                self.screen
                    .front
                    .cursor(width, height, word(p, 36)?, &pixels);
                r.write(a + 0xf00, &p[8..32])?;
                r.write(a + 0xf22, &p[32..40])?;
                r.put(a + 0xf1c, word(p, 40)?)?;
            }
            5 => {
                let show = *p.get(4).context("short cursor state")?;
                self.screen.front.show(show != 0);
                r.write(a + 0xf20, &[show])?;
            }
            8 => {
                let id = u32::try_from(wide(p, 8)?)?;
                ensure!(word(p, 4)? == 0 && p.len() >= 40, "invalid swap");
                if word(p, 32)? != 0 {
                    r.write(a + 0xf80, &p[16..40])?;
                }
                let mut count = [0; 8];
                r.read(a + 0xf98, &mut count)?;
                let count = u64::from_le_bytes(count).wrapping_add(1);
                // Keep acknowledging swaps while the guest has the display off.
                if id != 0 && !self.screen.asleep {
                    let s = self
                        .surfaces
                        .surfaces
                        .get(&id)
                        .with_context(|| format!("missing screen surface {id}"))?;
                    self.screen.present(r, s, count)?;
                    let sequence = self.screen.sequence;
                    #[cfg(pvg_copy_timing)]
                    self.gpu.report_copy_times(sequence, s.width, s.height)?;
                    if sequence.is_multiple_of(100) {
                        self.gpu.report_profile(sequence);
                    }
                    if sequence == 1 || sequence.is_multiple_of(300) {
                        self.gpu.report_present(sequence, s.width, s.height);
                    }
                }
                r.write(a + 0xf98, &count.to_le_bytes())?;
                r.write(a + 0xfb0, &u64::from(id).to_le_bytes())?;
                r.put(a + 0xfa4, 0)?;
                r.put(a + 0x100, r.word(a + 0x100)? | 2)?;
                if r.word(a + 0x104)? & 2 != 0 {
                    self.regs[5] |= 1;
                    vvv_pvg_proto::signal_eventfd(self.irq.as_fd())?;
                }
            }
            9 => {
                let asleep = *p.get(4).context("short sleep state")?;
                r.write(a + 0xfb8, &[asleep])?;
                self.screen.asleep = asleep != 0;
                if self.screen.asleep {
                    self.screen.front.remove_scanout();
                }
            }
            10 => {
                let count = word(p, 4)? as usize;
                ensure!(p.len() == 8 + 56 * count, "bad color matrix list");
                for property in p[8..].as_chunks::<56>().0 {
                    ensure!(
                        word(property, 0)? == 0 && word(property, 4)? == 12,
                        "invalid matrix"
                    );
                    let index = r.word(a + 0xa70)? >> 16 & 255;
                    ensure!(index < 2, "invalid matrix index");
                    r.write(a + 0xa10 + u64::from(index) * 48, &property[8..])?;
                    r.write(a + 0xa73, &[1])?;
                }
            }
            12 => {
                let length = word(p, 4)?;
                ensure!(u64::from(length) <= wide(p, 16)?, "short ICC mapping");
                r.write(a + 0xfc8, &p[8..16])?;
                r.put(a + 0xfd0, length)?;
            }
            _ => bail!("display command {op}"),
        }
        Ok(())
    }
}

use super::{
    output::{Frame, Output},
    ram::Ram,
    surface::Surface,
};
use crate::{
    color::Display,
    gpu::scanout::{Pixels, Scanout},
};
use std::{
    fs::File,
    io::Write,
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::Arc,
};
use vvv_bridge_proto::shm::Format;

pub struct Screen {
    pub(super) color: Display,
    front: Arc<Output>,
    pub(super) asleep: bool,
    sequence: u64,
    stats: File,
    scan_times: Option<File>,
    spare: Pixels,
    scanout: Option<Scanout>,
}

impl Screen {
    pub fn requested_color(&self) -> Display {
        if self.front.edr_requested() {
            Display::Edr
        } else {
            Display::Srgb
        }
    }

    pub fn set_color(&mut self, color: Display) {
        if self.color != color {
            if let Some(scanout) = &mut self.scanout {
                scanout.set_color(color);
            }
            self.color = color;
        }
    }

    pub fn requested(&self) -> Option<(u16, u16, u16)> {
        self.front.requested()
    }
    pub fn new(
        dir: &Path,
        bridge: Option<(PathBuf, u16)>,
        mmio: Arc<vvv_pvg_proto::MmioShm>,
        gpu: &crate::gpu::Gpu,
    ) -> Result<Self> {
        let color = Display::Srgb;
        Ok(Self {
            color,
            front: Output::new(dir, bridge, mmio)?,
            asleep: false,
            sequence: 0,
            spare: Pixels::default(),
            scanout: if std::env::var_os("VVV_C1_CPU_SCANOUT").is_some() {
                None
            } else {
                Some(Scanout::new(gpu, color)?)
            },
            stats: File::create(dir.join("frames.log"))?,
            scan_times: std::env::var_os("VVV_C1_SCAN_TIMES")
                .map(|_| File::create(dir.join("scan-times.log")))
                .transpose()?,
        })
    }
    fn present(&mut self, ram: &Ram, s: &Surface, guest: u64) -> Result<()> {
        let width = s.width as usize;
        let height = s.height as usize;
        ensure!(
            width <= 4096 && height <= 4096 && width > 0 && height > 0,
            "invalid display size"
        );
        let bpp = match s.format {
            0x42475241 | 0x52474241 => 4,
            0x52476841 => 8,
            f => bail!("unknown scanout format {f:#x}"),
        };
        ensure!(
            s.stride >= s.width * bpp
                && s.stride <= 65536
                && s.stride * (s.height - 1) + s.width * bpp <= s.size.saturating_sub(s.offset),
            "bad scanout stride"
        );
        let start = self.scan_times.as_ref().map(|_| std::time::Instant::now());
        let spare = std::mem::take(&mut self.spare);
        let requested = self.front.format(width as u32, height as u32);
        let pixels = if bpp == 8
            && s.offset.is_multiple_of(8)
            && s.stride.is_multiple_of(8)
            && let Some(scanout) = &mut self.scanout
        {
            if s.gpu_source.get().is_none() {
                let source = scanout.source(ram.view(&s.pages)?)?;
                let _ = s.gpu_source.set(source);
            }
            scanout.convert(
                s.gpu_source.get().unwrap(),
                s.offset,
                s.stride,
                (width as u32, height as u32),
                requested,
                spare,
            )?
        } else {
            let (mut pixels, mut charge) = match spare {
                Pixels::Host(v, charge, _) => (v, charge),
                _ => Default::default(),
            };
            pixels.resize(width * height * 4, 0);
            charge.resize(pixels.capacity());
            let format = convert(
                s.scanout(ram)?,
                s.offset as usize,
                s.stride as usize,
                width,
                s.format,
                (self.color, requested),
                &mut pixels,
            )?;
            Pixels::Host(pixels, charge, format)
        };
        let elapsed = start.map(|t| t.elapsed().as_nanos());
        self.sequence += 1;
        // Keep the capture endpoint clock and five-field layout stable.
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: now is writable for the duration of clock_gettime.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let ns = (now.tv_sec * 1_000_000_000 + now.tv_nsec) as u64;
        writeln!(
            self.stats,
            "{ns} {} {width} {height} {guest}",
            self.sequence
        )?;
        if let (Some(log), Some(elapsed)) = (&mut self.scan_times, elapsed) {
            writeln!(log, "{ns} {:?} {elapsed}", pixels.format())?;
        }
        self.spare = self.front.present(Frame {
            sequence: self.sequence,
            ns,
            width: width as u32,
            height: height as u32,
            pixels,
            loans: Default::default(),
        });
        Ok(())
    }
}
/// Convert directly from a validated guest mapping. Join every reader
/// before publishing the FIFO stamp, when the guest can reuse the image.
fn convert(
    view: &crate::memory::View,
    offset: usize,
    stride: usize,
    width: usize,
    format: u32,
    (color, requested): (Display, Format),
    pixels: &mut [u8],
) -> Result<Format> {
    let bpp = if format == 0x52476841 { 8 } else { 4 };
    ensure!(
        width > 0 && width <= 4096 && !pixels.is_empty() && pixels.len().is_multiple_of(4 * width),
        "bad output rectangle"
    );
    let height = pixels.len() / (4 * width);
    let last = (height - 1)
        .checked_mul(stride)
        .and_then(|n| offset.checked_add(n))
        .context("scanout overflow")?;
    ensure!(
        stride >= width * bpp
            && last
                .checked_add(width * bpp)
                .is_some_and(|n| n <= view.len()),
        "short mapped rows"
    );
    let lut = color.codes();
    let output = if bpp == 8 && color.format(requested) == Format::Bt2020Pq10 {
        Format::Bt2020Pq10
    } else {
        Format::Bgra
    };
    let workers = (width * height).div_ceil(512 * 1024).clamp(1, 8);
    let rows = height.div_ceil(workers);
    // Capture a read-only address without making Rust references to memory
    // owned by another process. The scoped threads cannot outlive the view.
    let base = view.base().as_ptr().expose_provenance() + offset;
    std::thread::scope(|scope| {
        for (i, band) in pixels.chunks_mut(rows * 4 * width).enumerate() {
            let mut work = move || {
                for (j, dst) in band.chunks_exact_mut(width * 4).enumerate() {
                    let src =
                        std::ptr::with_exposed_provenance::<u8>(base + (i * rows + j) * stride);
                    if bpp == 8 {
                        for (x, pixel) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            // SAFETY: each eight-byte texel is inside the checked
                            // row. Byte arrays have no alignment or value constraints.
                            let bytes = unsafe {
                                std::ptr::read_volatile(src.add(x * 8).cast::<[u8; 8]>())
                            };
                            let rgb = [0, 2, 4]
                                .map(|n| u16::from_le_bytes([bytes[n], bytes[n + 1]]) as usize);
                            *pixel = if output == Format::Bt2020Pq10 {
                                let [r, g, b] = rgb.map(|i| u32::from(lut[i]));
                                (r | g << 10 | b << 20).to_le_bytes()
                            } else if color == Display::Edr {
                                crate::color::half_to_bgra(rgb)
                            } else {
                                let [r, g, b] = rgb.map(|i| lut[i] as u8);
                                [b, g, r, 255]
                            };
                        }
                    } else {
                        // SAFETY: source rows are checked and the output Vec
                        // is private host storage disjoint from the mapping.
                        unsafe { std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), dst.len()) };
                        if format == 0x52474241 {
                            for pixel in dst.as_chunks_mut::<4>().0 {
                                pixel.swap(0, 2);
                            }
                        }
                    }
                }
            };
            if (i + 1) * rows >= height {
                work()
            } else {
                scope.spawn(work);
            }
        }
    });
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn half_float_scanout_preserves_display_gray_levels() {
        let table = Display::Srgb.codes();
        assert_eq!(table[0], 0);
        assert_eq!(table[0x3800], 128);
        for n in 0..=255u8 {
            // Nearest representable positive half for each 8-bit code.
            let value = f32::from(n) / 255.;
            let bits = if n == 0 {
                0
            } else {
                ((value.to_bits() - (112 << 23) + (1 << 12)) >> 13) as usize
            };
            assert_eq!(table[bits], u16::from(n));
        }
        assert_eq!(table[0x3c00], 255);
        assert_eq!(table[0x4000], 255);
        assert_eq!(table[0x7fff], 255);
        assert_eq!(table[0xbc00], 0);
    }

    #[test]
    fn edr_profile_and_half_float_patches() -> Result<()> {
        use crate::memory::{self, PAGE, View};
        use std::os::unix::fs::FileExt;
        assert_eq!(Display::Srgb.mode_flags(), 0);
        assert_eq!(Display::Srgb.luminance(), [0.; 3]);
        assert_eq!(Display::Srgb.format(Format::Bt2020Pq10), Format::Bgra);
        assert_eq!(Display::Edr.mode_flags(), 3);
        assert_eq!(
            Display::Edr.primaries(),
            [0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290]
        );
        assert_eq!(Display::Edr.luminance(), [0.005, 1000., 100.]);
        let file = memory::ram(PAGE)?;
        // Extended sRGB half floats for white, 2x, 5x and the 10x peak.
        let mut line = Vec::new();
        for v in [0x3c00u16, 0x3d6a, 0x4004, 0x4166] {
            for c in [v, v, v, 0] {
                line.extend_from_slice(&c.to_le_bytes());
            }
        }
        file.write_all_at(&line, 1)?;
        let view = View::map(&file, &[0])?;
        let mut pixels = [0; 16];
        let mode = (Display::Edr, Format::Bt2020Pq10);
        assert_eq!(
            convert(&view, 1, 32, 4, 0x52476841, mode, &mut pixels)?,
            Format::Bt2020Pq10
        );
        assert_eq!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(u32::from_le_bytes)
                .collect::<Vec<_>>(),
            [520, 593, 692, 769].map(|x| x * 0x100401)
        );
        assert_eq!(
            convert(
                &view,
                1,
                32,
                4,
                0x52476841,
                (Display::Edr, Format::Bgra),
                &mut pixels
            )?,
            Format::Bgra
        );
        assert!(pixels[0] < pixels[4] && pixels[4] < pixels[8] && pixels[8] < pixels[12]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn edr_gpu_matches_cpu_and_preserves_highlights() -> Result<()> {
        use crate::memory::{self, PAGE, View};
        use std::os::unix::fs::FileExt;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let gpu = crate::gpu::Gpu::new()?;
        let mut scanout = Scanout::new(&gpu, Display::Edr)?;
        let file = memory::ram(PAGE)?;
        let source = scanout.source(View::map(&file, &[0])?)?;
        let view = View::map(&file, &[0])?;
        let mut line = Vec::new();
        for rgb in [
            [0x3c00u16; 3],
            [0x4004; 3],
            [0x4166; 3],
            [0x4166, 0x4004, 0],
        ] {
            for c in rgb.into_iter().chain([0]) {
                line.extend_from_slice(&c.to_le_bytes());
            }
        }
        file.write_all_at(&line, 8)?;
        file.write_all_at(&line, 48)?;
        let mut pixels = Pixels::default();
        for format in [
            Format::Bt2020Pq10,
            Format::Bgra,
            Format::Yuv444,
            Format::Nv12,
            Format::Nv12Avc,
            Format::Bt2020Pq10,
        ] {
            pixels = scanout.convert(&source, 8, 40, (4, 2), format, pixels)?;
            assert_eq!(pixels.format(), format);
            let mut cpu = [0; 32];
            let cpu_format = convert(
                &view,
                8,
                40,
                4,
                0x52476841,
                (Display::Edr, format),
                &mut cpu,
            )?;
            if format == Format::Bt2020Pq10 {
                assert_eq!(cpu_format, format);
                assert_eq!(&*pixels, cpu);
                assert_eq!(&pixels[12..16], (769u32 | (692 << 10)).to_le_bytes());
            } else if format == Format::Bgra {
                assert!(pixels.iter().zip(cpu).all(|(a, b)| a.abs_diff(b) <= 1));
            } else {
                for i in 0..3 {
                    let expected = if format == Format::Nv12Avc {
                        (16. + f32::from(cpu[i * 4]) * 219. / 255.).round() as u8
                    } else {
                        cpu[i * 4]
                    };
                    assert!(pixels[i].abs_diff(expected) <= 1);
                }
            }
        }
        // Reuse the same GPU resources, including the LUT, across both switches.
        scanout.set_color(Display::Srgb);
        pixels = scanout.convert(&source, 8, 40, (4, 2), Format::Bt2020Pq10, pixels)?;
        assert_eq!(pixels.format(), Format::Bgra);
        assert_eq!(&pixels[..12], &[255; 12]);
        scanout.set_color(Display::Edr);
        pixels = scanout.convert(&source, 8, 40, (4, 2), Format::Bt2020Pq10, pixels)?;
        assert_eq!(pixels.format(), Format::Bt2020Pq10);
        assert_eq!(&pixels[..4], &(520u32 * 0x100401).to_le_bytes());
        Ok(())
    }

    #[test]
    fn scattered_scanout_skips_padding_and_converts_both_channel_orders() -> Result<()> {
        use crate::memory::{self, PAGE, View};
        use std::os::unix::fs::FileExt;
        let file = memory::ram(2 * PAGE)?;
        let view = View::map(&file, &[1, 0])?;
        let offset = PAGE - 4;
        file.write_all_at(&[1, 2, 3, 4], (2 * PAGE - 4) as u64)?;
        file.write_all_at(&[99, 99, 99, 99, 5, 6, 7, 8], 0)?;
        let mut pixels = [0; 8];
        convert(
            &view,
            offset,
            8,
            1,
            0x42475241,
            (Display::Srgb, Format::Bgra),
            &mut pixels,
        )?;
        assert_eq!(pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
        convert(
            &view,
            offset,
            8,
            1,
            0x52474241,
            (Display::Srgb, Format::Bgra),
            &mut pixels,
        )?;
        assert_eq!(pixels, [3, 2, 1, 4, 7, 6, 5, 8]);
        file.write_all_at(&[0, 0x3c, 0, 0x38], (2 * PAGE - 4) as u64)?;
        file.write_all_at(&[0, 0, 0, 0], 0)?;
        convert(
            &view,
            offset,
            8,
            1,
            0x52476841,
            (Display::Srgb, Format::Bgra),
            &mut pixels[..4],
        )?;
        assert_eq!(&pixels[..4], &[0, 128, 255, 255]);
        assert!(
            convert(
                &view,
                2 * PAGE - 4,
                8,
                1,
                0x52476841,
                (Display::Srgb, Format::Bgra),
                &mut pixels[..4]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires Vulkan host pointer import"]
    fn gpu_scanout_matches_cpu_for_all_half_values_and_reused_output() -> Result<()> {
        use crate::memory::{self, PAGE, View};
        use std::os::unix::fs::FileExt;
        let _device = crate::gpu::TEST_DEVICE.lock().unwrap();
        let gpu = crate::gpu::Gpu::new()?;
        let mut scanout = Scanout::new(&gpu, Display::Srgb)?;
        let (w, h) = (257usize, 256usize);
        let stride = (w + 3) * 8;
        let count = (stride * h + 16).div_ceil(PAGE);
        let file = memory::ram(count * PAGE)?;
        let pages = (0..count).rev().collect::<Vec<_>>();
        let view = View::map(&file, &pages)?;
        let source = scanout.source(View::map(&file, &pages)?)?;
        let mut output = Pixels::default();
        for n in [0u16, 0x7fff] {
            let mut input = vec![0u8; count * PAGE];
            for i in 0..w * h {
                let v = (i as u16) ^ n;
                let pos = 16 + (i / w) * stride + (i % w) * 8;
                for (j, c) in [v, v.rotate_left(8), !v, 0].into_iter().enumerate() {
                    input[pos + 2 * j..pos + 2 * j + 2].copy_from_slice(&c.to_le_bytes());
                }
            }
            for (page, bytes) in pages.iter().zip(input.as_chunks::<PAGE>().0) {
                file.write_all_at(bytes, (page * PAGE) as u64)?;
            }
            let mut expected = vec![0u8; w * h * 4];
            convert(
                &view,
                16,
                stride,
                w,
                0x52476841,
                (Display::Srgb, Format::Bgra),
                &mut expected,
            )?;
            output = scanout.convert(
                &source,
                16,
                stride as u64,
                (w as u32, h as u32),
                Default::default(),
                output,
            )?;
            assert_eq!(output.iter().zip(&expected).position(|(a, b)| a != b), None);
        }
        // Reversed pages, nonzero offset and padded rows. Verify plane
        // order, 2x2 averaging and both color matrices before leasing.
        use vvv_bridge_proto::shm::Format;
        let mut line = [0u8; 32];
        for (i, channel) in [0, 1, 2, 0].into_iter().enumerate() {
            line[i * 8 + 2 * channel..i * 8 + 2 * channel + 2]
                .copy_from_slice(&0x3c00u16.to_le_bytes());
        }
        let base = ((count - 1) * PAGE + 16) as u64;
        file.write_all_at(&line, base)?;
        file.write_all_at(&[0; 32], base + stride as u64)?;
        for (format, expected) in [
            (
                Format::Yuv444,
                vec![
                    54, 182, 18, 54, 0, 0, 0, 0, 99, 30, 255, 99, 128, 128, 128, 128, 255, 12, 116,
                    255, 128, 128, 128, 128,
                ],
            ),
            (
                Format::Nv12,
                vec![54, 182, 18, 54, 0, 0, 0, 0, 96, 131, 153, 157],
            ),
            (
                Format::Nv12Avc,
                vec![81, 145, 41, 81, 16, 16, 16, 16, 100, 133, 147, 151],
            ),
        ] {
            output = scanout.convert(&source, 16, stride as u64, (4, 2), format, output)?;
            assert_eq!(output.format(), format);
            assert_eq!(&*output, expected, "{format:?}");
        }
        assert!(
            scanout
                .convert(
                    &source,
                    16,
                    stride as u64,
                    (w as u32, 4096),
                    Default::default(),
                    output
                )
                .is_err()
        );
        Ok(())
    }
}
