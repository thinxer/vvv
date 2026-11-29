//! Full-range Display P3 (D65) RGB, SMPTE ST 2084, 10 bits per component.
//! SDR desktop reference white is 203 cd/m² (ITU-R BT.2408).
use std::sync::LazyLock;

fn pq(nits: f64) -> f64 {
    let p = (nits / 10000.).powf(2610. / 16384.);
    ((3424. / 4096. + 2413. / 128. * p) / (1. + 2392. / 128. * p)).powf(2523. / 32.)
}
fn linear_pq(v: f64) -> f64 {
    let p = v.powf(32. / 2523.);
    10000. * ((p - 3424. / 4096.).max(0.) / (2413. / 128. - 2392. / 128. * p)).powf(16384. / 2610.)
}

static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let c = i as f64 / 255.;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    })
});
static PQ: LazyLock<[u32; 4096]> =
    LazyLock::new(|| std::array::from_fn(|i| (pq(203. * i as f64 / 4095.) * 1023.).round() as u32));
static LUMINANCE: LazyLock<[f64; 1024]> =
    LazyLock::new(|| std::array::from_fn(|i| linear_pq(i as f64 / 1023.) / 203.));
static SRGB: LazyLock<[u8; 4096]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let c = i as f64 / 4095.;
        ((if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1. / 2.4) - 0.055
        }) * 255.)
            .round() as u8
    })
});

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

pub fn to_bgrx(rgb: u32) -> [u8; 4] {
    let c = |n: u32| LUMINANCE[((rgb >> n) & 1023) as usize];
    let (r, g, b) = (c(0), c(10), c(20));
    let code = |v: f64| SRGB[(v.clamp(0., 1.) * 4095.).round() as usize];
    [
        code(-0.019642 * r - 0.078655 * g + 1.098297 * b),
        code(-0.042057 * r + 1.042057 * g),
        code(1.22494 * r - 0.22494 * g),
        255,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdr_white_and_hdr_highlights_have_distinct_pq_codes() {
        let white = from_bgrx(&[255; 4]);
        assert!((591..=595).contains(&(white & 1023)));
        assert_eq!(to_bgrx(white), [255; 4]);
        assert!(linear_pq(768. / 1023.) > 980.);
    }
}
