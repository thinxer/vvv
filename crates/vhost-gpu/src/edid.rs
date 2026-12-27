//! EDID 1.4 + DisplayID timing, with optional CTA HDR capabilities.
//! Ported from crosvm/devices/src/virtio/gpu/edid.rs for full kernel compatibility.

const EDID_DATA_LENGTH: usize = 128;
const DEFAULT_HORIZONTAL_BLANKING: u16 = 560;
const DEFAULT_VERTICAL_BLANKING: u16 = 50;
const DEFAULT_HORIZONTAL_FRONT_PORCH: u16 = 64;
const DEFAULT_VERTICAL_FRONT_PORCH: u16 = 1;
const DEFAULT_HORIZONTAL_SYNC_PULSE: u16 = 192;
const DEFAULT_VERTICAL_SYNC_PULSE: u16 = 3;
const MILLIMETERS_PER_INCH: f32 = 25.4;

const DATA_BLOCK_TYPE_1_DETAILED_TIMING: u8 = 0x3;
const DATA_BLOCK_TYPE_1_DETAILED_TIMING_SIZE: u8 = 20;
const DATA_BLOCK_TYPE_1_DETAILED_TIMING_VERSION: u8 = 0x13;
const DISPLAYID_EXT: u8 = 0x70;

pub fn build_edid(width: u32, height: u32, dpi: u32, refresh_rate: u32) -> [u8; 256] {
    let width_mm = if dpi != 0 {
        ((width as f32 / dpi as f32) * MILLIMETERS_PER_INCH) as u16
    } else {
        0
    };
    let height_mm = if dpi != 0 {
        ((height as f32 / dpi as f32) * MILLIMETERS_PER_INCH) as u16
    } else {
        0
    };

    let mut edid = [0u8; EDID_DATA_LENGTH * 2];
    populate_header(&mut edid, ['V', 'V', 'V']);
    edid[18] = 1;
    edid[19] = 4;
    edid[21] = (width_mm / 10) as u8;
    edid[22] = (height_mm / 10) as u8;
    populate_standard_timings(&mut edid);
    populate_detailed_timing(&mut edid[54..72], width, height, width_mm, height_mm, refresh_rate);
    populate_display_name(&mut edid[72..90], "VvvVenusDisp");

    // 1 extension block (DisplayID)
    edid[126] = 1;
    calculate_checksum(&mut edid, 127);

    let ext = &mut edid[EDID_DATA_LENGTH..EDID_DATA_LENGTH * 2];
    ext[0] = DISPLAYID_EXT;
    populate_displayid_detailed_timings(ext, 1, width, height, refresh_rate);
    calculate_checksum(ext, 127);
    edid
}

/// Keep DisplayID at block 1 for the existing guest scaling helpers.
pub fn hdr_edid(base: [u8; 256]) -> [u8; 384] {
    let mut edid = [0u8; 384];
    edid[..256].copy_from_slice(&base);
    edid[20] = 0xb5; // digital, 10 bpc, DisplayPort
    edid[23] = 120; // gamma 2.2
    edid[24] = 0x02; // RGB, preferred timing
    // Display P3 / D65 native chromaticities, in EDID 10-bit fixed point.
    for (i, value) in [696u16, 328, 271, 707, 154, 61, 320, 337]
        .into_iter()
        .enumerate()
    {
        edid[25 + i / 4] |= ((value & 3) as u8) << (6 - 2 * (i % 4));
        edid[27 + i] = (value >> 2) as u8;
    }
    edid[126] = 2;
    calculate_checksum(&mut edid, 127);
    let cta = &mut edid[256..];
    cta[..15].copy_from_slice(&[
        0x02, 0x03, 15, 0, 0xe3, 0x05, 0x80, 0, // Colorimetry: BT.2020 RGB
        0xe6, 0x06, 0x05, 1, 138, 106, 1, // SDR + PQ, type 1, ~1000 / 500 nits
    ]);
    calculate_checksum(cta, 127);
    edid
}

fn populate_header(edid: &mut [u8], manufacturer: [char; 3]) {
    edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    let mfg: u16 = manufacturer
        .iter()
        .map(|c| (((*c as u8).to_ascii_uppercase().saturating_sub(b'A') + 1) & 0x1F) as u16)
        .fold(0u16, |acc, v| (acc << 5) | v);
    edid[8..10].copy_from_slice(&mfg.to_be_bytes());
    edid[10..12].copy_from_slice(&1u16.to_le_bytes());
    edid[12..16].copy_from_slice(&1u32.to_le_bytes());
    edid[16] = 8;
    edid[17] = (2026u32 - 1990) as u8;
}

fn gcd(mut x: u32, mut y: u32) -> u32 {
    while y != 0 {
        let t = y;
        y = x % y;
        x = t;
    }
    x
}

fn populate_standard_timings(edid: &mut [u8]) {
    let resolutions = [
        (1440u32, 900u32),
        (1600, 900),
        (800, 600),
        (1680, 1050),
        (1856, 1392),
        (1280, 1024),
        (1400, 1050),
        (1920, 1200),
    ];
    for (index, (w, h)) in resolutions.into_iter().enumerate() {
        edid[0x26 + index * 2] = (w / 8 - 31) as u8;
        let d = gcd(w, h);
        let ar_bits = match (w / d, h / d) {
            (8, 5) => 0x0,
            (4, 3) => 0x1,
            (5, 4) => 0x2,
            (16, 9) => 0x3,
            _ => 0x0,
        };
        edid[0x27 + index * 2] = ar_bits;
    }
}

fn populate_display_name(block: &mut [u8], name: &str) {
    block[0..5].copy_from_slice(&[0x00, 0x00, 0x00, 0xFC, 0x00]);
    let mut field = [b' '; 13];
    let bytes = name.as_bytes();
    let n = bytes.len().min(12);
    field[..n].copy_from_slice(&bytes[..n]);
    field[n] = b'\n';
    block[5..18].copy_from_slice(&field);
}

fn populate_detailed_timing(
    block: &mut [u8],
    width: u32,
    height: u32,
    width_mm: u16,
    height_mm: u16,
    refresh_rate: u32,
) {
    let htotal = width + u32::from(DEFAULT_HORIZONTAL_BLANKING);
    let vtotal = height + u32::from(DEFAULT_VERTICAL_BLANKING);
    let clock_10khz = u64::from(refresh_rate) * u64::from(htotal) * u64::from(vtotal) / 10_000;
    let rounded = ((clock_10khz + 5) / 10) * 10;
    // Base EDID 1.4 DTD encodes 12-bit active dimensions (<= 4095) and a 16-bit 10 kHz clock.
    // When exceeded (e.g. 4K@120 or 5K@60), emit a dummy descriptor so DRM uses DisplayID Type 1.
    if width > 4095 || height > 4095 || rounded == 0 || rounded > u64::from(u16::MAX) {
        block.fill(0);
        block[3] = 0x10;
        return;
    }
    let clock = rounded as u16;
    block[0..2].copy_from_slice(&clock.to_le_bytes());

    let w_lsb = (width & 0xFF) as u8;
    let w_msb = ((width >> 8) & 0x0F) as u8;
    let hb_lsb = (DEFAULT_HORIZONTAL_BLANKING & 0xFF) as u8;
    let hb_msb = ((DEFAULT_HORIZONTAL_BLANKING >> 8) & 0x0F) as u8;
    let vb_lsb = (DEFAULT_VERTICAL_BLANKING & 0xFF) as u8;
    let vb_msb = ((DEFAULT_VERTICAL_BLANKING >> 8) & 0x0F) as u8;

    block[2] = w_lsb;
    block[3] = hb_lsb;
    block[4] = hb_msb | (w_msb << 4);

    let h_lsb = (height & 0xFF) as u8;
    let h_msb = ((height >> 8) & 0x0F) as u8;
    block[5] = h_lsb;
    block[6] = vb_lsb;
    block[7] = vb_msb | (h_msb << 4);

    let hf_lsb = (DEFAULT_HORIZONTAL_FRONT_PORCH & 0xFF) as u8;
    let hf_msb = ((DEFAULT_HORIZONTAL_FRONT_PORCH >> 8) & 0x03) as u8;
    let hs_lsb = (DEFAULT_HORIZONTAL_SYNC_PULSE & 0xFF) as u8;
    let hs_msb = ((DEFAULT_HORIZONTAL_SYNC_PULSE >> 8) & 0x03) as u8;
    let vf_lsb = (DEFAULT_VERTICAL_FRONT_PORCH & 0x0F) as u8;
    let vf_msb = ((DEFAULT_VERTICAL_FRONT_PORCH >> 4) & 0x03) as u8;
    let vs_lsb = (DEFAULT_VERTICAL_SYNC_PULSE & 0x0F) as u8;
    let vs_msb = ((DEFAULT_VERTICAL_SYNC_PULSE >> 4) & 0x03) as u8;

    block[8] = hf_lsb;
    block[9] = hs_lsb;
    block[10] = vs_lsb | (vf_lsb << 4);
    block[11] = vs_msb | (vf_msb << 2) | (hs_msb << 4) | (hf_msb << 6);

    block[12] = (width_mm & 0xFF) as u8;
    block[13] = (height_mm & 0xFF) as u8;
    block[14] = (((height_mm >> 8) & 0x0F) as u8) | ((((width_mm >> 8) & 0x0F) as u8) << 4);
}

fn populate_displayid_detailed_timings(
    ext: &mut [u8],
    start_index: usize,
    width: u32,
    height: u32,
    refresh_rate: u32,
) {
    let block = &mut ext[start_index..start_index + 28];
    block[0] = DATA_BLOCK_TYPE_1_DETAILED_TIMING_VERSION;
    block[1] = DATA_BLOCK_TYPE_1_DETAILED_TIMING_SIZE + 3;
    block[2] = DATA_BLOCK_TYPE_1_DETAILED_TIMING;
    block[3] = 0;

    block[4] = DATA_BLOCK_TYPE_1_DETAILED_TIMING;
    block[5] = 0x00;
    block[6] = DATA_BLOCK_TYPE_1_DETAILED_TIMING_SIZE;

    let htotal = width + u32::from(DEFAULT_HORIZONTAL_BLANKING);
    let vtotal = height + u32::from(DEFAULT_VERTICAL_BLANKING);
    let clock = (u64::from(refresh_rate) * u64::from(htotal) * u64::from(vtotal) / 10_000)
        .clamp(1, 0xFF_FFFF) as u32;

    block[7] = (clock & 0xff) as u8;
    block[8] = ((clock >> 8) & 0xff) as u8;
    block[9] = ((clock >> 16) & 0xff) as u8;
    block[10] = 0x88;

    let hblank = DEFAULT_HORIZONTAL_BLANKING.saturating_sub(1);
    let vblank = DEFAULT_VERTICAL_BLANKING.saturating_sub(1);
    let hact = width.saturating_sub(1);
    let vact = height.saturating_sub(1);
    let hfront = DEFAULT_HORIZONTAL_FRONT_PORCH.saturating_sub(1);
    let hsync = DEFAULT_HORIZONTAL_SYNC_PULSE.saturating_sub(1);
    let vfront = DEFAULT_VERTICAL_FRONT_PORCH.saturating_sub(1);
    let vsync = DEFAULT_VERTICAL_SYNC_PULSE.saturating_sub(1);

    block[11] = (hact & 0xFF) as u8;
    block[12] = ((hact >> 8) & 0xFF) as u8;
    block[13] = (hblank & 0xFF) as u8;
    block[14] = ((hblank >> 8) & 0x0F) as u8;
    block[15] = (hfront & 0xFF) as u8;
    block[16] = ((hfront >> 8) & 0x03) as u8;
    block[17] = (hsync & 0xFF) as u8;
    block[18] = ((hsync >> 8) & 0x03) as u8;
    block[19] = (vact & 0xFF) as u8;
    block[20] = ((vact >> 8) & 0xFF) as u8;
    block[21] = (vblank & 0xFF) as u8;
    block[22] = ((vblank >> 8) & 0x0F) as u8;
    block[23] = (vfront & 0x0F) as u8;
    block[24] = ((vfront >> 8) & 0x0F) as u8;
    block[25] = (vsync & 0xFF) as u8;
    block[26] = ((vsync >> 8) & 0x0F) as u8;

    calculate_checksum(block, 27);
}

fn calculate_checksum(block: &mut [u8], len: usize) {
    let mut sum = 0u8;
    for b in block.iter().take(len) {
        sum = sum.wrapping_add(*b);
    }
    block[len] = 0u8.wrapping_sub(sum);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_preserves_timing_and_adds_a_valid_cta_block() {
        let base = build_edid(3840, 2160, 192, 120);
        let hdr = hdr_edid(base);
        assert_eq!(&hdr[128..256], &base[128..]);
        assert_eq!(hdr[126], 2);
        assert_eq!(&hdr[260..268], &[0xe3, 5, 0x80, 0, 0xe6, 6, 5, 1]);
        for block in hdr.chunks_exact(128) {
            assert_eq!(block.iter().copied().fold(0u8, u8::wrapping_add), 0);
        }
    }

    #[test]
    fn edid_checksums_and_dimensions() {
        for (w, h, dpi, hz, expect_dummy) in [
            (1280, 720, 96, 30, false),
            (1280, 720, 96, 60, false),
            (864, 1024, 192, 60, false),
            (1920, 1080, 96, 120, false),
            (3840, 2160, 192, 60, false),
            (3840, 2160, 192, 120, true),
            (5120, 2880, 192, 60, true),
        ] {
            let edid = build_edid(w, h, dpi, hz);
            assert_eq!(&edid[0..8], &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
            let base_sum = edid[0..128].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            assert_eq!(base_sum, 0);
            let ext_sum = edid[128..256].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            assert_eq!(ext_sum, 0);
            if expect_dummy {
                assert_eq!(&edid[54..58], &[0x00, 0x00, 0x00, 0x10]);
            } else {
                let dtd_w = u32::from(edid[54 + 2]) | (u32::from(edid[54 + 4] >> 4) << 8);
                let dtd_h = u32::from(edid[54 + 5]) | (u32::from(edid[54 + 7] >> 4) << 8);
                assert_eq!((dtd_w, dtd_h), (w, h));
            }
            let ext = &edid[128..256];
            let did_clock = u32::from_le_bytes([ext[8], ext[9], ext[10], 0]);
            let htotal = u64::from(w) + u64::from(DEFAULT_HORIZONTAL_BLANKING);
            let vtotal = u64::from(h) + u64::from(DEFAULT_VERTICAL_BLANKING);
            let expected_clock = (u64::from(hz) * htotal * vtotal / 10_000) as u32;
            assert_eq!(did_clock, expected_clock);
            let did_w = u32::from(u16::from_le_bytes([ext[12], ext[13]])) + 1;
            let did_h = u32::from(u16::from_le_bytes([ext[20], ext[21]])) + 1;
            assert_eq!((did_w, did_h), (w, h));
        }
    }
}
