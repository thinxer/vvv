//! Full-range Display P3 (D65) RGB, SMPTE ST 2084, 10 bits per component.
//! SDR desktop reference white is 203 cd/m² (ITU-R BT.2408).
use std::sync::LazyLock;

fn pq(nits: f64) -> f64 {
    let p = (nits / 10000.).powf(2610. / 16384.);
    ((3424. / 4096. + 2413. / 128. * p) / (1. + 2392. / 128. * p)).powf(2523. / 32.)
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdr_white_has_expected_pq_code() {
        let white = from_bgrx(&[255; 4]);
        assert!((591..=595).contains(&(white & 1023)));
        assert!((591..=595).contains(&((white >> 10) & 1023)));
        assert!((591..=595).contains(&((white >> 20) & 1023)));
    }
}
