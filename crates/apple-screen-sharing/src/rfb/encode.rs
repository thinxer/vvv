use anyhow::{Result, ensure};
use flate2::{Compress, Compression, FlushCompress};

use super::pixel::PixelFormat;
use crate::source::Frame;

mod mvs;

pub const ENC_MVS: i32 = 1011;
pub const ENC_RAW: i32 = 0;
pub const ENC_ZLIB: i32 = 6;

pub struct Encoder {
    baseline: Option<Frame>,
    mvs_tables_sent: bool,
    mvs_detail: usize,
    write_streak: i8,
    zlib: Compress,
    scratch: Vec<u8>,
}

impl Default for Encoder {
    fn default() -> Self {
        Self {
            baseline: None,
            mvs_tables_sent: false,
            mvs_detail: 0,
            write_streak: 0,
            zlib: Compress::new(Compression::fast(), true),
            scratch: Vec::new(),
        }
    }
}

impl Encoder {
    /// One FramebufferUpdate with a single rect, including the message header.
    pub fn update(
        &mut self,
        frame: &Frame,
        pf: &PixelFormat,
        encoding: i32,
        rect: (u16, u16, u16, u16),
    ) -> Result<Vec<u8>> {
        self.update_rects(frame, pf, encoding, &[rect])
    }

    /// One FramebufferUpdate carrying every rect in `rects`.
    pub fn update_rects(
        &mut self,
        frame: &Frame,
        pf: &PixelFormat,
        encoding: i32,
        rects: &[(u16, u16, u16, u16)],
    ) -> Result<Vec<u8>> {
        self.update_rects_with_mode(frame, pf, encoding, rects, false)
    }

    /// Encodes a compact coarse MVS FramebufferUpdate when bridging a slow WAN/5G viewer past
    /// its initial RFB frame into High Performance UDP mode.
    pub(super) fn update_rects_with_mode(
        &mut self,
        frame: &Frame,
        pf: &PixelFormat,
        encoding: i32,
        rects: &[(u16, u16, u16, u16)],
        coarse_mvs: bool,
    ) -> Result<Vec<u8>> {
        let send_tables = encoding == ENC_MVS && !self.mvs_tables_sent && !rects.is_empty();
        let count = u16::try_from(rects.len() + usize::from(send_tables))?;
        let pixels: usize = rects.iter().map(|r| r.2 as usize * r.3 as usize).sum();
        let reserve = if encoding == ENC_MVS {
            pixels / 4
        } else {
            pixels * pf.bytes_per_pixel()
        };
        let mut out = Vec::with_capacity(4 + rects.len() * 16 + reserve);
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&count.to_be_bytes());
        if send_tables {
            // Use the first image rectangle's geometry for the table update.
            let (x, y, w, h) = rects[0];
            for v in [x, y, w, h] {
                out.extend_from_slice(&v.to_be_bytes());
            }
            out.extend_from_slice(&ENC_MVS.to_be_bytes());
            mvs::quantization(&mut out);
            self.mvs_tables_sent = true;
        }
        if encoding != ENC_MVS {
            self.mvs_tables_sent = false;
        }
        for &(x, y, w, h) in rects {
            for v in [x, y, w, h] {
                out.extend_from_slice(&v.to_be_bytes());
            }
            // Some viewers paint whole 8x8 tiles even for a partial right/bottom
            // edge. Raw (mandatory in RFB) keeps arbitrary subrectangle requests exact.
            let aligned = x % 8 == 0
                && y % 8 == 0
                && (w % 8 == 0 || u32::from(x) + u32::from(w) == u32::from(frame.width))
                && (h % 8 == 0 || u32::from(y) + u32::from(h) == u32::from(frame.height));
            let encoding = if encoding == ENC_MVS && !aligned {
                ENC_RAW
            } else {
                encoding
            };
            out.extend_from_slice(&encoding.to_be_bytes());
            match encoding {
                ENC_MVS if coarse_mvs => mvs::encode_coarse(&mut out, frame, (x, y, w, h)),
                ENC_MVS => mvs::encode(&mut out, frame, (x, y, w, h), [64, 24, 6][self.mvs_detail]),
                ENC_ZLIB => {
                    self.scratch.clear();
                    pf.convert_rect(frame, x, y, w, h, &mut self.scratch);
                    let len_at = out.len();
                    out.extend_from_slice(&[0; 4]);
                    let start = out.len();
                    self.deflate(&mut out)?;
                    let n = (out.len() - start) as u32;
                    out[len_at..len_at + 4].copy_from_slice(&n.to_be_bytes());
                }
                _ => pf.convert_rect(frame, x, y, w, h, &mut out),
            }
        }
        self.remember(frame, rects);
        Ok(out)
    }

    // Keep the wire quantization tables stable. Reducing the number of AC
    // coefficients saves bandwidth on photographic tiles while solid colors
    // and two-color text keep their existing representation.
    pub(super) fn observe_mvs_write(
        &mut self,
        bytes: usize,
        elapsed: std::time::Duration,
        frame_budget: std::time::Duration,
    ) {
        if bytes < 4096 {
            return;
        }
        let budget = frame_budget.max(std::time::Duration::from_millis(8));
        self.write_streak = if elapsed >= budget {
            self.write_streak.max(0) + 1
        } else if elapsed < budget / 4 {
            self.write_streak.min(0) - 1
        } else {
            0
        };
        if self.write_streak == 2 {
            self.mvs_detail = (self.mvs_detail + 1).min(2);
            self.write_streak = 0;
        } else if self.write_streak == -8 {
            if self.mvs_detail > 0 {
                self.mvs_detail -= 1;
                self.baseline = None;
            }
            self.write_streak = 0;
        }
    }

    pub(super) fn forget_damage(&mut self) {
        self.mvs_tables_sent = false;
        self.baseline = None;
    }

    fn remember(&mut self, frame: &Frame, rects: &[(u16, u16, u16, u16)]) {
        if self
            .baseline
            .as_ref()
            .is_none_or(|f| (f.width, f.height) != (frame.width, frame.height))
        {
            self.baseline = None;
            if rects == [(0, 0, frame.width, frame.height)] {
                self.baseline = Some(Frame {
                    width: frame.width,
                    height: frame.height,
                    pixels: frame.pixels.clone(),
                });
            }
            return;
        }
        let prev = self.baseline.as_mut().unwrap();
        for &(x, y, w, h) in rects {
            for row in y..y + h {
                let start = usize::from(row) * usize::from(frame.width) + usize::from(x);
                let span = start..start + usize::from(w);
                prev.pixels[span.clone()].copy_from_slice(&frame.pixels[span]);
            }
        }
    }

    /// Scanouts can report full damage even when only the cursor or one window moved.
    /// Compare against the pixels covered by this viewer's last transmitted rectangles.
    pub(super) fn changed_bounds(&self, frame: &Frame) -> Option<(u16, u16, u16, u16)> {
        let full = (0, 0, frame.width, frame.height);
        let Some(old) = self.baseline.as_ref() else {
            return Some(full);
        };
        if (old.width, old.height) != (frame.width, frame.height) {
            return Some(full);
        }
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        let stride = usize::from(frame.width);
        let (mut left, mut top, mut right, mut bottom) = (stride, usize::from(frame.height), 0, 0);
        for (y, (a, b)) in frame
            .pixels
            .chunks_exact(stride)
            .zip(old.pixels.chunks_exact(stride))
            .enumerate()
        {
            if a == b {
                continue;
            }
            let first = a
                .chunks(32)
                .zip(b.chunks(32))
                .position(|(a, b)| a != b)
                .unwrap();
            let last = a
                .chunks(32)
                .zip(b.chunks(32))
                .rposition(|(a, b)| a != b)
                .unwrap();
            left = left.min(first * 32);
            right = right.max(((last + 1) * 32).min(stride));
            top = top.min(y & !7);
            bottom = ((y + 8) & !7).min(usize::from(frame.height));
        }
        (right > left).then(|| {
            (
                left as u16,
                top as u16,
                (right - left) as u16,
                (bottom - top) as u16,
            )
        })
    }

    fn deflate(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let mut input = &self.scratch[..];
        loop {
            out.reserve(input.len() / 2 + 1024);
            let before = self.zlib.total_in();
            self.zlib.compress_vec(input, out, FlushCompress::Sync)?;
            let consumed = (self.zlib.total_in() - before) as usize;
            input = &input[consumed..];
            if input.is_empty() && out.len() < out.capacity() {
                return Ok(());
            }
            ensure!(
                consumed > 0 || out.len() == out.capacity(),
                "zlib made no progress"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Decompress, FlushDecompress};

    #[test]
    fn mvs_white_tile_has_independent_command_and_body_markers() {
        let frame = Frame {
            width: 8,
            height: 8,
            pixels: vec![0xffffff; 64],
        };
        let mut enc = Encoder::default();
        let output = enc
            .update(&frame, &PixelFormat::NATIVE, ENC_MVS, (0, 0, 8, 8))
            .unwrap();
        assert_eq!(&output[12..16], &1011i32.to_be_bytes());
        assert_eq!(
            &output[161..],
            &[0, 0, 0, 9, 0, 64, 64, 0, 0, 8, 0x03, 0x68, 0x6d]
        );
        assert_eq!(&output[2..4], &2u16.to_be_bytes());
        assert_eq!(&output[16..21], &[0, 0, 0, 129, 2]);
        let partial = enc
            .update(&frame, &PixelFormat::NATIVE, ENC_MVS, (0, 0, 3, 4))
            .unwrap();
        assert_eq!(&partial[12..16], &ENC_RAW.to_be_bytes());
    }

    #[test]
    fn coarse_mvs_bootstrap_shrinks_gradient_desktop_dramatically() {
        let (w, h) = (800u16, 600u16);
        let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h));
        for y in 0..u32::from(h) {
            for x in 0..u32::from(w) {
                // Noisy photographic gradient wallpaper + crisp high-contrast UI/text bar.
                let px = if (40..72).contains(&y) && (x % 9 < 5) {
                    0xf2f2f2
                } else {
                    let grain = ((x.wrapping_mul(17) ^ y.wrapping_mul(31)) & 15) * 2;
                    let r = ((x * 160 / u32::from(w)) + grain).min(255);
                    let g = ((y * 140 / u32::from(h)) + (grain / 2)).min(255);
                    let b = (70 + grain).min(255);
                    (r << 16) | (g << 8) | b
                };
                pixels.push(px);
            }
        }
        let frame = Frame {
            width: w,
            height: h,
            pixels,
        };
        let full = Encoder::default()
            .update_rects_with_mode(&frame, &PixelFormat::NATIVE, ENC_MVS, &[(0, 0, w, h)], false)
            .unwrap();
        let coarse = Encoder::default()
            .update_rects_with_mode(&frame, &PixelFormat::NATIVE, ENC_MVS, &[(0, 0, w, h)], true)
            .unwrap();
        assert!(
            coarse.len() * 6 < full.len(),
            "expected >6x reduction on noisy gradient desktop: coarse={} full={}",
            coarse.len(),
            full.len()
        );
    }

    #[test]
    fn mvs_detail_tracks_sustained_socket_pressure() {
        let mut encoder = Encoder::default();
        let budget_30 = std::time::Duration::from_millis(33);
        let slow = std::time::Duration::from_millis(40);
        let fast = std::time::Duration::from_millis(2);
        encoder.observe_mvs_write(8192, slow, budget_30);
        encoder.observe_mvs_write(8192, fast, budget_30);
        assert_eq!(encoder.mvs_detail, 0);
        for _ in 0..4 {
            encoder.observe_mvs_write(8192, slow, budget_30);
        }
        assert_eq!(encoder.mvs_detail, 2);
        for _ in 0..8 {
            encoder.observe_mvs_write(128, fast, budget_30);
        }
        assert_eq!(encoder.mvs_detail, 2);
        for _ in 0..16 {
            encoder.observe_mvs_write(8192, fast, budget_30);
        }
        assert_eq!(encoder.mvs_detail, 0);

        let budget_60 = std::time::Duration::from_millis(16);
        let slow_60 = std::time::Duration::from_millis(20);
        for _ in 0..2 {
            encoder.observe_mvs_write(8192, slow_60, budget_60);
        }
        assert_eq!(encoder.mvs_detail, 1);
    }

    #[test]
    fn damage_tracks_only_sent_pixels_and_clips_to_screen_edges() {
        let mut frame = Frame {
            width: 65,
            height: 17,
            pixels: vec![0; 65 * 17],
        };
        let mut enc = Encoder::default();
        enc.remember(&frame, &[(0, 0, 65, 17)]);
        assert_eq!(enc.changed_bounds(&frame), None);
        frame.pixels[16 * 65 + 64] = 1;
        frame.pixels[32] = 2;
        enc.remember(&frame, &[(32, 0, 1, 1)]);
        assert_eq!(enc.changed_bounds(&frame), Some((64, 16, 1, 1)));
        enc.forget_damage();
        assert_eq!(enc.changed_bounds(&frame), Some((0, 0, 65, 17)));
    }

    #[test]
    fn zlib_stream_persists_across_updates() {
        let frame = Frame {
            width: 64,
            height: 32,
            pixels: (0..64 * 32).collect(),
        };
        let pf = PixelFormat::NATIVE;
        let mut enc = Encoder::default();
        let mut inflate = Decompress::new(true);
        for _ in 0..3 {
            let msg = enc.update(&frame, &pf, ENC_ZLIB, (0, 0, 64, 32)).unwrap();
            assert_eq!(
                i32::from_be_bytes(msg[12..16].try_into().unwrap()),
                ENC_ZLIB
            );
            let len = u32::from_be_bytes(msg[16..20].try_into().unwrap()) as usize;
            assert_eq!(msg.len(), 20 + len);
            let mut plain = Vec::with_capacity(64 * 32 * 4 + 64);
            inflate
                .decompress_vec(&msg[20..], &mut plain, FlushDecompress::Sync)
                .unwrap();
            let mut expect = Vec::new();
            pf.convert_rect(&frame, 0, 0, 64, 32, &mut expect);
            assert_eq!(plain, expect);
        }
    }

    #[test]
    fn raw_layout() {
        let frame = Frame {
            width: 2,
            height: 1,
            pixels: vec![0x010203, 0x040506],
        };
        let msg = Encoder::default()
            .update(&frame, &PixelFormat::NATIVE, ENC_RAW, (1, 0, 1, 1))
            .unwrap();
        assert_eq!(
            msg,
            [0, 0, 0, 1, 0, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 6, 5, 4, 0]
        );
    }
}

#[cfg(test)]
mod multi_rect_tests {
    use super::*;

    #[test]
    fn two_raw_rects() {
        let frame = Frame {
            width: 2,
            height: 2,
            pixels: vec![1, 2, 3, 4],
        };
        let msg = Encoder::default()
            .update_rects(
                &frame,
                &PixelFormat::NATIVE,
                ENC_RAW,
                &[(0, 0, 1, 1), (1, 1, 1, 1)],
            )
            .unwrap();
        assert_eq!(&msg[..4], &[0, 0, 0, 2]);
        assert_eq!(msg.len(), 4 + 2 * (12 + 4));
        assert_eq!(&msg[16..20], &[1, 0, 0, 0]);
        assert_eq!(&msg[20..28], &[0, 1, 0, 1, 0, 1, 0, 1]);
        assert_eq!(&msg[32..36], &[4, 0, 0, 0]);
    }
}
