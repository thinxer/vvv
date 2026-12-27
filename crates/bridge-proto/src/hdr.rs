//! Display P3, D65 white, full-range ST 2084 (PQ). One little-endian
//! word per pixel with R in bits 0..9, G in 10..19 and B in 20..29.
use std::sync::LazyLock;

/// Apple Screen Sharing maps desktop white (EDR 1.0) to PQ code 520.
/// Use the same reference for native EDR, SDR promotion and SDR previews.
pub const SDR_NITS: f64 = 100.;
pub const PEAK_NITS: f64 = 1000.;

pub fn pq10(nits: f64) -> u32 {
    let p = (nits.clamp(0., 10000.) / 10000.).powf(2610. / 16384.);
    let code = ((3424. / 4096. + 2413. / 128. * p) / (1. + 2392. / 128. * p)).powf(2523. / 32.);
    (code * 1023.).round() as u32
}

pub fn linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

// Decode only when a bitmap reader encounters a packed HDR frame, e.g.
// on replay or while a new preference travels back to the producer.
static PQ_LINEAR: LazyLock<[f32; 1024]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let p = (i as f64 / 1023.).powf(32. / 2523.);
        let v = (p - 3424. / 4096.).max(0.) / (2413. / 128. - 2392. / 128. * p);
        (v.powf(16384. / 2610.) * 10000. / SDR_NITS) as f32
    })
});

static SRGB: LazyLock<[u8; 4096]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let x = i as f64 / 4095.;
        let c = if x <= 0.0031308 {
            x * 12.92
        } else {
            1.055 * x.powf(1. / 2.4) - 0.055
        };
        (c * 255.).round() as u8
    })
});

/// Lookup tables for GPU readers using the same tone mapping as `sdr_bgr`.
pub fn sdr_tables() -> (&'static [f32; 1024], &'static [u8; 4096]) {
    (&PQ_LINEAR, &SRGB)
}

/// Convert linear P3 in units of SDR white to an SDR bitmap. Compress the
/// brightest quarter smoothly, scaling all channels together to retain hue.
/// Keep in sync with the C1 display shader's edr_to_srgb.
pub fn sdr_bgr([r, g, b]: [f32; 3]) -> [u8; 3] {
    let peak = r.max(g).max(b);
    let scale = if peak > 0.75 {
        (1. - 0.0625 / (peak - 0.5)) / peak
    } else {
        1.
    };
    // Apply the Display P3 to sRGB matrix in linear light.
    let (r, g, b) = (r * scale, g * scale, b * scale);
    let channel = |v: f32| SRGB[(v.clamp(0., 1.) * 4095.).round() as usize];
    [
        channel(-0.019642 * r - 0.078655 * g + 1.098297 * b),
        channel(-0.042057 * r + 1.042057 * g),
        channel(1.22494 * r - 0.22494 * g),
    ]
}

pub fn bgr(pixel: u32) -> [u8; 3] {
    sdr_bgr([0, 10, 20].map(|shift| PQ_LINEAR[((pixel >> shift) & 1023u32) as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_reference_levels_and_sdr_highlight_rolloff() {
        let levels = [
            0.,
            SDR_NITS,
            2. * SDR_NITS,
            5. * SDR_NITS,
            PEAK_NITS,
            10000.,
        ];
        assert_eq!(levels.map(pq10), [0, 520, 592, 692, 769, 1023]);
        let gray = |nits| bgr(pq10(nits) * 0x100401);
        assert_eq!(gray(0.), [0; 3]);
        assert!(gray(linear(128. / 255.) * SDR_NITS)[0].abs_diff(128) <= 1);
        assert!(gray(SDR_NITS)[0] < gray(2. * SDR_NITS)[0]);
        assert!(gray(2. * SDR_NITS)[0] < gray(PEAK_NITS)[0]);
        assert_eq!(bgr(pq10(SDR_NITS)), [0, 0, 255]);
        assert!(bgr(pq10(SDR_NITS) << 20)[0] > 245);
    }
}
