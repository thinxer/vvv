//! Pure-Rust UTF-8 <-> `CF_UNICODETEXT` and PNG <-> `CF_DIB` (`BITMAPINFOHEADER`) helpers for `CLIPRDR`.
use anyhow::{Result, bail, ensure};
use flate2::{
    Compression,
    read::ZlibDecoder,
    write::ZlibEncoder,
};
use std::io::{Read, Write};

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const MAX_IMAGE_DIM: u32 = 8192;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// Convert UTF-8 (`\n`) text to Windows `CF_UNICODETEXT` (UTF-16LE with `\r\n` and trailing `0x0000`).
pub fn utf8_to_cf_unicodetext(text: &str) -> Vec<u8> {
    let mut units = Vec::with_capacity(text.len() + 2);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\0' {
            break;
        }
        if ch == '\n' && !prev_cr {
            units.push(b'\r' as u16);
        }
        prev_cr = ch == '\r';
        let mut buf = [0u16; 2];
        for &mut u in ch.encode_utf16(&mut buf) {
            units.push(u);
        }
    }
    units.push(0);
    let mut out = Vec::with_capacity(units.len() * 2);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Convert Windows `CF_UNICODETEXT` (UTF-16LE, NUL-terminated, `\r\n`) to UTF-8 (`\n`).
pub fn cf_unicodetext_to_utf8(raw: &[u8]) -> String {
    let mut units = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let decoded = String::from_utf16_lossy(&units);
    let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    stripped.replace("\r\n", "\n")
}

/// Convert legacy 8-bit `CF_TEXT` / `CF_OEMTEXT` to UTF-8 (`\n`).
pub fn cf_text_to_utf8(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).replace("\r\n", "\n")
}

fn write_png_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(tag);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

/// Encode 8-bit RGBA top-down pixels (`width * height * 4` bytes) into a standard PNG.
pub fn encode_rgba8_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        width > 0 && height > 0 && width <= MAX_IMAGE_DIM && height <= MAX_IMAGE_DIM,
        "invalid PNG dimensions {width}x{height}"
    );
    let row_bytes = (width as usize) * 4;
    ensure!(
        rgba.len() == row_bytes * (height as usize),
        "RGBA buffer size mismatch"
    );

    let mut raw_scanlines = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw_scanlines.push(0u8); // Filter type 0 (None)
        raw_scanlines.extend_from_slice(row);
    }

    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(&raw_scanlines)?;
    let idat = z.finish()?;

    let mut out = Vec::with_capacity(64 + idat.len());
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth 8
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // non-interlaced
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &idat);
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let (a, b, c) = (i32::from(a), i32::from(b), i32::from(c));
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Decode a non-interlaced 8-bit PNG (`RGB`, `RGBA`, `Grayscale`, `Grayscale+Alpha`, or `Indexed`)
/// into `(width, height, rgba_top_down)`.
pub fn decode_png_to_rgba8(png: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    ensure!(
        png.len() >= 8 && png[..8] == PNG_SIG,
        "missing PNG signature"
    );
    let mut pos = 8;
    let mut ihdr: Option<(u32, u32, u8, u8)> = None;
    let mut palette: Option<Vec<[u8; 3]>> = None;
    let mut trns: Vec<u8> = Vec::new();
    let mut idat = Vec::new();

    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
        let tag = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(len)
            .filter(|&e| e + 4 <= png.len())
            .ok_or_else(|| anyhow::anyhow!("truncated PNG chunk"))?;
        let chunk = &png[data_start..data_end];
        pos = data_end + 4;

        match tag {
            b"IHDR" => {
                ensure!(chunk.len() == 13, "invalid IHDR length");
                let w = u32::from_be_bytes(chunk[0..4].try_into().unwrap());
                let h = u32::from_be_bytes(chunk[4..8].try_into().unwrap());
                let bit_depth = chunk[8];
                let color_type = chunk[9];
                let interlace = chunk[12];
                ensure!(
                    w > 0 && h > 0 && w <= MAX_IMAGE_DIM && h <= MAX_IMAGE_DIM,
                    "unsupported PNG dimensions {w}x{h}"
                );
                ensure!(bit_depth == 8, "unsupported PNG bit depth {bit_depth}");
                ensure!(interlace == 0, "interlaced PNG not supported for CF_DIB");
                ihdr = Some((w, h, bit_depth, color_type));
            }
            b"PLTE" => {
                ensure!(chunk.len() % 3 == 0, "invalid PLTE length");
                palette = Some(
                    chunk
                        .chunks_exact(3)
                        .map(|c| [c[0], c[1], c[2]])
                        .collect(),
                );
            }
            b"tRNS" => {
                trns = chunk.to_vec();
            }
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => break,
            _ => {}
        }
    }

    let (w, h, _depth, color_type) = ihdr.ok_or_else(|| anyhow::anyhow!("PNG missing IHDR"))?;
    let bpp: usize = match color_type {
        0 => 1, // Grayscale
        2 => 3, // RGB
        3 => 1, // Indexed
        4 => 2, // Gray + Alpha
        6 => 4, // RGBA
        other => bail!("unsupported PNG color type {other}"),
    };
    let stride = (w as usize) * bpp;
    let expected_inflated = (stride + 1) * (h as usize);
    let mut inflated = Vec::with_capacity(expected_inflated);
    ZlibDecoder::new(idat.as_slice())
        .take((expected_inflated + 1) as u64)
        .read_to_end(&mut inflated)?;
    ensure!(
        inflated.len() == expected_inflated,
        "PNG inflated scanlines mismatch"
    );

    let mut prev_row = vec![0u8; stride];
    let mut cur_row = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);

    for src in inflated.chunks_exact(stride + 1) {
        let filter = src[0];
        let raw = &src[1..];
        for x in 0..stride {
            let left = if x >= bpp { cur_row[x - bpp] } else { 0 };
            let up = prev_row[x];
            let up_left = if x >= bpp { prev_row[x - bpp] } else { 0 };
            cur_row[x] = match filter {
                0 => raw[x],
                1 => raw[x].wrapping_add(left),
                2 => raw[x].wrapping_add(up),
                3 => raw[x].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => raw[x].wrapping_add(paeth_predictor(left, up, up_left)),
                other => bail!("invalid PNG filter {other}"),
            };
        }
        match color_type {
            6 => rgba.extend_from_slice(&cur_row),
            2 => {
                for px in cur_row.chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 0xff]);
                }
            }
            0 => {
                for &g in &cur_row {
                    rgba.extend_from_slice(&[g, g, g, 0xff]);
                }
            }
            4 => {
                for px in cur_row.chunks_exact(2) {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            3 => {
                let pal = palette
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("indexed PNG missing PLTE"))?;
                for &idx in &cur_row {
                    let rgb = pal
                        .get(idx as usize)
                        .copied()
                        .unwrap_or([0, 0, 0]);
                    let a = trns.get(idx as usize).copied().unwrap_or(0xff);
                    rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
                }
            }
            _ => unreachable!(),
        }
        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    Ok((w, h, rgba))
}

/// Convert a PNG image into a Windows `CF_DIB` (`BITMAPINFOHEADER` 32bpp BGRA bottom-up).
pub fn png_to_cf_dib(png: &[u8]) -> Result<Vec<u8>> {
    let (w, h, rgba) = decode_png_to_rgba8(png)?;
    let row_bytes = (w as usize) * 4;
    let img_bytes = row_bytes * (h as usize);
    let mut dib = Vec::with_capacity(40 + img_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(h as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&(img_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&2835i32.to_le_bytes()); // biXPelsPerMeter (~72 DPI)
    dib.extend_from_slice(&2835i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    for y in (0..(h as usize)).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]); // BGRA
        }
    }
    Ok(dib)
}

fn shift_mask_channel(val: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0xff;
    }
    let shift = mask.trailing_zeros();
    let shifted = (val & mask) >> shift;
    let max_val = mask >> shift;
    if max_val == 255 {
        shifted as u8
    } else if max_val == 0 {
        0
    } else {
        ((u64::from(shifted) * 255) / u64::from(max_val)) as u8
    }
}

/// Convert a Windows `CF_DIB` (`BITMAPINFOHEADER` / `BITMAPV4HEADER` / `BITMAPV5HEADER`, 24bpp or 32bpp)
/// into a standard 8-bit RGBA PNG.
pub fn cf_dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    ensure!(dib.len() >= 40, "CF_DIB smaller than BITMAPINFOHEADER");
    let hdr_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    ensure!(hdr_size >= 40 && dib.len() >= hdr_size, "invalid CF_DIB header size {hdr_size}");
    let width_i = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let height_i = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    ensure!(width_i > 0 && height_i != 0 && height_i != i32::MIN, "invalid CF_DIB dimensions");
    let top_down = height_i < 0;
    let w = width_i as u32;
    let h = height_i.unsigned_abs();
    ensure!(w <= MAX_IMAGE_DIM && h <= MAX_IMAGE_DIM, "CF_DIB dimensions {w}x{h} too large");

    let bpp = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    ensure!(
        matches!(bpp, 24 | 32) && matches!(compression, BI_RGB | BI_BITFIELDS),
        "unsupported CF_DIB format ({bpp}bpp, compression={compression})"
    );

    let (r_mask, g_mask, b_mask, a_mask, pixel_offset) = if compression == BI_BITFIELDS {
        if hdr_size >= 56 {
            let r = u32::from_le_bytes(dib[40..44].try_into().unwrap());
            let g = u32::from_le_bytes(dib[44..48].try_into().unwrap());
            let b = u32::from_le_bytes(dib[48..52].try_into().unwrap());
            let a = u32::from_le_bytes(dib[52..56].try_into().unwrap());
            (r, g, b, a, hdr_size)
        } else {
            ensure!(dib.len() >= hdr_size + 12, "CF_DIB missing BI_BITFIELDS masks");
            let r = u32::from_le_bytes(dib[hdr_size..hdr_size + 4].try_into().unwrap());
            let g = u32::from_le_bytes(dib[hdr_size + 4..hdr_size + 8].try_into().unwrap());
            let b = u32::from_le_bytes(dib[hdr_size + 8..hdr_size + 12].try_into().unwrap());
            (r, g, b, 0, hdr_size + 12)
        }
    } else {
        (0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000, hdr_size)
    };

    let bytes_per_px = (bpp / 8) as usize;
    let src_stride = ((w as usize) * bytes_per_px + 3) & !3;
    let needed = pixel_offset
        .checked_add(src_stride.checked_mul(h as usize).ok_or_else(|| anyhow::anyhow!("overflow"))?)
        .ok_or_else(|| anyhow::anyhow!("overflow"))?;
    ensure!(dib.len() >= needed, "CF_DIB pixel buffer truncated");

    let pixels = &dib[pixel_offset..needed];
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut any_nonzero_alpha = false;

    for dst_y in 0..(h as usize) {
        let src_y = if top_down { dst_y } else { (h as usize) - 1 - dst_y };
        let src_row = &pixels[src_y * src_stride..src_y * src_stride + (w as usize) * bytes_per_px];
        let dst_row = &mut rgba[dst_y * (w as usize) * 4..(dst_y + 1) * (w as usize) * 4];
        if bpp == 24 {
            any_nonzero_alpha = true;
            for (s, d) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(4)) {
                d.copy_from_slice(&[s[2], s[1], s[0], 0xff]);
            }
        } else if compression == BI_RGB {
            for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                if s[3] != 0 {
                    any_nonzero_alpha = true;
                }
                d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
            }
        } else {
            for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                let r = shift_mask_channel(v, r_mask);
                let g = shift_mask_channel(v, g_mask);
                let b = shift_mask_channel(v, b_mask);
                let a = if a_mask == 0 {
                    any_nonzero_alpha = true;
                    0xff
                } else {
                    let alpha = shift_mask_channel(v, a_mask);
                    if alpha != 0 {
                        any_nonzero_alpha = true;
                    }
                    alpha
                };
                d.copy_from_slice(&[r, g, b, a]);
            }
        }
    }

    // Legacy GDI apps often produce 32bpp BI_RGB DIBs with all-zero alpha (`BGRX`).
    if !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 0xff;
        }
    }

    encode_rgba8_png(w, h, &rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_and_cf_unicodetext_roundtrip_crlf_and_nul() {
        let wire = utf8_to_cf_unicodetext("line1\nline2\r\n雪☃");
        assert_eq!(&wire[wire.len() - 2..], &[0, 0]);
        assert_eq!(cf_unicodetext_to_utf8(&wire), "line1\nline2\n雪☃");
    }

    #[test]
    fn png_and_cf_dib_roundtrip_pixels() {
        let orig_rgba = vec![
            0x11, 0x22, 0x33, 0xff, 0xaa, 0xbb, 0xcc, 0x80,
            0x01, 0x02, 0x03, 0xff, 0xfe, 0xdc, 0xba, 0x40,
        ];
        let png = encode_rgba8_png(2, 2, &orig_rgba).unwrap();
        let dib = png_to_cf_dib(&png).unwrap();
        let back_png = cf_dib_to_png(&dib).unwrap();
        let (w, h, got_rgba) = decode_png_to_rgba8(&back_png).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(got_rgba, orig_rgba);
    }
}
