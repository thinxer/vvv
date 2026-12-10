// SPDX-License-Identifier: MIT
//! Apple Multi-Variant Scaled (RFB 1011), self-contained type-0 rectangles.
use crate::source::Frame;
use std::sync::LazyLock;

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: usize,
}

impl Bits {
    fn put(&mut self, value: u32, width: usize) {
        for shift in (0..width).rev() {
            if self.used == 0 {
                self.bytes.push(0);
            }
            *self.bytes.last_mut().unwrap() |= (((value >> shift) & 1) as u8) << (7 - self.used);
            self.used = (self.used + 1) % 8;
        }
    }

    fn signed(&mut self, magnitude: u32, negative: bool, prefix: u32, base: u32, bits: usize) {
        for _ in 0..prefix {
            self.put(1, 1);
        }
        self.put(0, 1);
        self.put(magnitude - base, bits);
        self.put(negative.into(), 1);
    }

    fn dc(&mut self, delta: i32) {
        let m = delta.unsigned_abs();
        match m {
            0 => self.put(0, 2),
            1 => self.put(2 + u32::from(delta < 0), 3),
            2..=3 => self.signed(m, delta < 0, 1, 2, 1),
            4..=7 => self.signed(m, delta < 0, 2, 4, 2),
            _ => self.signed(m, delta < 0, 2 + m / 8, m & !7, 3),
        }
    }

    fn ac(&mut self, coefficient: usize, value: i32) {
        let m = value.unsigned_abs();
        if m <= 1 {
            self.put(
                match value {
                    0 => 0,
                    1 => 2,
                    _ => 3,
                },
                3,
            );
            return;
        }
        self.put(1, 1);
        let (prefix, base, bits) = match (coefficient < 6, m) {
            (true, 2..=17) => ((m - 2) / 4, m - (m - 2) % 4, 2),
            (true, _) => ((m + 14) / 8, m - (m + 14) % 8, 3),
            (false, 2..=3) => (0, 2, 1),
            (false, 4..=7) => (1, 4, 2),
            (false, _) => (1 + m / 8, m & !7, 3),
        };
        self.signed(m, value < 0, prefix, base, bits);
    }
}

fn ycc(rgb: u32) -> [i32; 3] {
    let r = ((rgb >> 16) & 255) as i32;
    let g = ((rgb >> 8) & 255) as i32;
    let b = (rgb & 255) as i32;
    [
        (77 * r + 150 * g + 29 * b + 128) >> 8,
        ((-43 * r - 85 * g + 128 * b + 128) >> 8) + 128,
        ((128 * r - 107 * g - 21 * b + 128) >> 8) + 128,
    ]
}

fn color(bits: &mut Bits, rgb: u32) {
    let [y, cb, cr] = ycc(rgb);
    bits.put(y as u32, 8);
    for c in [cb, cr] {
        bits.put(((c + 2) / 4).clamp(0, 63) as u32, 6);
    }
}

// The type-0 cutoff selects a two-coefficient step for every AC position.
const CUTOFF: u8 = 64;
const LUMA_QUANT: [u8; 64] = {
    let mut table = [6; 64];
    table[0] = 16;
    table
};
const CHROMA_QUANT: [u8; 64] = [19; 64];
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

pub(super) fn quantization(out: &mut Vec<u8>) {
    out.extend_from_slice(&129u32.to_be_bytes());
    out.push(2);
    out.extend_from_slice(&LUMA_QUANT);
    out.extend_from_slice(&CHROMA_QUANT);
}

static BASIS: LazyLock<[[f32; 8]; 8]> = LazyLock::new(|| {
    std::array::from_fn(|k| {
        let scale = if k == 0 {
            0.5 * std::f32::consts::FRAC_1_SQRT_2
        } else {
            0.5
        };
        std::array::from_fn(|x| {
            scale * ((2 * x + 1) as f32 * k as f32 * std::f32::consts::PI / 16.).cos()
        })
    })
});

fn dct(bits: &mut Bits, tile: &[u32; 64], previous: &mut [i32; 3], coefficients: usize) {
    let mut rows = [[0.; 8]; 8];
    let mut sums = [0; 3];
    for (row, pixels) in tile.chunks_exact(8).enumerate() {
        let mut samples = [0.; 8];
        for (x, &pixel) in pixels.iter().enumerate() {
            let components = ycc(pixel);
            for i in 0..3 {
                sums[i] += components[i] - 128;
            }
            samples[x] = (components[0] - 128) as f32;
        }
        for (k, basis) in BASIS.iter().enumerate() {
            rows[row][k] = samples.iter().zip(basis).map(|(a, b)| a * b).sum();
        }
    }
    // Chroma DC predictors are expressed in units of two coefficients.
    let dc = [
        (sums[0] as f32 / 128.).round() as i32,
        (sums[1] as f32 / 304.).round() as i32,
        (sums[2] as f32 / 304.).round() as i32,
    ];
    bits.put(0, 3); // fresh DCT tile, explicit chroma, first cutoff
    for i in [1, 2, 0] {
        bits.dc(previous[i] - dc[i]);
    }
    *previous = dc;
    let mut ac = [0; 64];
    for (k, &pos) in ZIGZAG.iter().take(coefficients).enumerate().skip(1) {
        let (u, v) = (pos % 8, pos / 8);
        let q = f32::from(LUMA_QUANT[pos]);
        let coeff: f32 = rows.iter().zip(&BASIS[v]).map(|(r, b)| r[u] * b).sum();
        ac[k] = (coeff / (2. * q)).round().clamp(-63., 63.) as i32;
    }
    let last = ac.iter().rposition(|&v| v != 0).unwrap_or(0);
    for (k, &value) in ac.iter().enumerate().take(last + 1).skip(1) {
        bits.ac(k, value);
    }
    if last < 63 {
        bits.put(2, 4);
    } // end of block
}

fn encode_tile(
    tile: &[u32; 64],
    body: &mut Bits,
    predictor: &mut [i32; 3],
    coefficients: usize,
) -> u32 {
    let a = tile[0];
    let Some(&b) = tile.iter().find(|&&p| p != a) else {
        if a == 0xffffff {
            return 0;
        }
        body.put(0, 2);
        color(body, a);
        return 4;
    };
    if tile.iter().any(|&p| p != a && p != b) {
        dct(body, tile, predictor, coefficients);
        return 5;
    }
    body.put(2, 2);
    color(body, a);
    color(body, b);
    let masks: [u8; 8] = std::array::from_fn(|r| {
        tile[r * 8..r * 8 + 8]
            .iter()
            .fold(0, |m, &p| (m << 1) | u8::from(p == a))
    });
    let uniform = masks
        .iter()
        .fold(0u8, |v, &m| (v << 1) | u8::from(m == 255));
    body.put(uniform.into(), 8);
    for m in masks {
        if m != 255 {
            body.put(m.into(), 8);
        }
    }
    4
}

fn command(bits: &mut Bits, opcode: u32, count: u32) {
    bits.put(opcode, 3);
    if count == 1 {
        bits.put(0, 1);
    } else {
        bits.put(16 + count - 2, 5);
    }
}

/// Quantizes low-contrast 8x8 background/gradient blocks to a snapped solid color with neighbor
/// hysteresis so noisy desktop wallpapers collapse into 0.5-bit repeat-left/above runs during
/// initial HP bootstrap, while preserving high-contrast text and UI edges.
fn coarsen_tile(tile: &mut [u32; 64], left_solid: Option<u32>, above_solid: Option<u32>) -> Option<u32> {
    let (mut r_min, mut g_min, mut b_min) = (255u32, 255u32, 255u32);
    let (mut r_max, mut g_max, mut b_max) = (0u32, 0u32, 0u32);
    let (mut r_sum, mut g_sum, mut b_sum) = (0u32, 0u32, 0u32);
    for &px in tile.iter() {
        let r = (px >> 16) & 0xff;
        let g = (px >> 8) & 0xff;
        let b = px & 0xff;
        r_min = r_min.min(r);
        g_min = g_min.min(g);
        b_min = b_min.min(b);
        r_max = r_max.max(r);
        g_max = g_max.max(g);
        b_max = b_max.max(b);
        r_sum += r;
        g_sum += g;
        b_sum += b;
    }
    let snap_bg = |v: u32| if v >= 247 { 255 } else { (v + 8) & !15 };
    let snap_fg = |v: u32| if v >= 250 { 255 } else { (v + 4) & !7 };
    let spread = (r_max - r_min).max(g_max - g_min).max(b_max - b_min);
    if spread <= 48 {
        let (ra, ga, ba) = (r_sum / 64, g_sum / 64, b_sum / 64);
        let close_to = |c: u32| {
            ra.abs_diff((c >> 16) & 0xff) <= 12
                && ga.abs_diff((c >> 8) & 0xff) <= 12
                && ba.abs_diff(c & 0xff) <= 12
        };
        let solid = left_solid
            .filter(|&c| close_to(c))
            .or_else(|| above_solid.filter(|&c| close_to(c)))
            .unwrap_or_else(|| (snap_bg(ra) << 16) | (snap_bg(ga) << 8) | snap_bg(ba));
        tile.fill(solid);
        Some(solid)
    } else {
        for px in tile.iter_mut() {
            let r = snap_fg((*px >> 16) & 0xff);
            let g = snap_fg((*px >> 8) & 0xff);
            let b = snap_fg(*px & 0xff);
            *px = (r << 16) | (g << 8) | b;
        }
        None
    }
}

pub(super) fn encode(
    out: &mut Vec<u8>,
    frame: &Frame,
    rect: (u16, u16, u16, u16),
    coefficients: usize,
) {
    encode_inner(out, frame, rect, coefficients, false);
}

pub(super) fn encode_coarse(out: &mut Vec<u8>, frame: &Frame, rect: (u16, u16, u16, u16)) {
    encode_inner(out, frame, rect, 4, true);
}

fn encode_inner(
    out: &mut Vec<u8>,
    frame: &Frame,
    (x, y, w, h): (u16, u16, u16, u16),
    coefficients: usize,
    coarse: bool,
) {
    let mut header = Bits::default();
    let mut body = Bits::default();
    header.put(0, 1);
    let mut predictor = [0; 3];
    let mut previous = [0; 64];
    let cols = usize::from(w).div_ceil(8);
    let mut above_row = if coarse {
        vec![[0u32; 64]; cols]
    } else {
        Vec::new()
    };
    let mut above_solid = if coarse { vec![None; cols] } else { Vec::new() };
    let (mut opcode, mut run) = (0, 0);
    for ty in (0..usize::from(h)).step_by(8) {
        let mut prev_solid = None;
        for (col, tx) in (0..usize::from(w)).step_by(8).enumerate() {
            let mut tile = [0; 64];
            for (dy, row) in tile.chunks_exact_mut(8).enumerate() {
                let start = (usize::from(y) + (ty + dy).min(usize::from(h) - 1))
                    * usize::from(frame.width)
                    + usize::from(x)
                    + tx;
                let n = (usize::from(w) - tx).min(8);
                row[..n].copy_from_slice(&frame.pixels[start..start + n]);
                row[n..].fill(frame.pixels[start + n - 1]);
            }
            if coarse {
                let solid = coarsen_tile(
                    &mut tile,
                    (tx != 0).then_some(prev_solid).flatten(),
                    (ty >= 8).then_some(above_solid[col]).flatten(),
                );
                prev_solid = solid;
                above_solid[col] = solid;
            }
            let same_above = if coarse {
                ty >= 8 && tile == above_row[col]
            } else {
                ty >= 8
                    && tile.chunks_exact(8).enumerate().all(|(dy, row)| {
                        let n = (usize::from(w) - tx).min(8);
                        let start = (usize::from(y) + ty - 8 + dy) * usize::from(frame.width)
                            + usize::from(x)
                            + tx;
                        row[..n] == frame.pixels[start..start + n]
                    })
            };
            let op = if tx != 0 && previous == tile {
                1
            } else if same_above {
                2
            } else {
                encode_tile(&tile, &mut body, &mut predictor, coefficients)
            };
            if coarse {
                above_row[col] = tile;
            }
            if run > 0 && (op != opcode || run == 16) {
                command(&mut header, opcode, run);
                run = 0;
            }
            opcode = op;
            run += 1;
            previous = tile;
        }
    }
    if run > 0 {
        command(&mut header, opcode, run);
    }
    header.put(0x6d, 8);
    body.put(0x6d, 8);
    let offset = 6 + header.bytes.len();
    out.extend_from_slice(&((offset + body.bytes.len()) as u32).to_be_bytes());
    out.extend_from_slice(&[0, CUTOFF, CUTOFF]);
    out.extend_from_slice(&(offset as u32).to_be_bytes()[1..]);
    out.extend(header.bytes);
    out.extend(body.bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_fine_vertical_strokes() {
        // Cross-decoded with noVNC-ARD: max per-channel error of 2 on this tile.
        let frame = Frame {
            width: 8,
            height: 8,
            pixels: [20, 210, 70, 180]
                .into_iter()
                .cycle()
                .take(64)
                .map(|gray| gray * 0x010101)
                .collect(),
        };
        let mut output = Vec::new();
        encode(&mut output, &frame, (0, 0, 8, 8), 64);
        let mut reduced = Vec::new();
        encode(&mut reduced, &frame, (0, 0, 8, 8), 6);
        assert!(reduced.len() < output.len());
        assert_eq!(
            output,
            [
                0x00, 0x00, 0x00, 0x1a, 0x00, 0x40, 0x40, 0x00, 0x00, 0x08, 0x53, 0x68, 0x01, 0x87,
                0x10, 0x00, 0xeb, 0x00, 0x00, 0x07, 0x5f, 0x68, 0x00, 0x00, 0x00, 0x00, 0x7f, 0x59,
                0x36, 0x80,
            ]
        );
    }
}
