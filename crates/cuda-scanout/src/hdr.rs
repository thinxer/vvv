//! Full-range Display P3 (D65) RGB, SMPTE ST 2084, 10 bits per component.
//! SDR desktop reference white is 203 cd/m² (ITU-R BT.2408).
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
