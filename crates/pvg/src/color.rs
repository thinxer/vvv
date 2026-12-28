//! Display profile shared by the PVG mode list, CPU fallback and Vulkan scanout.
use std::sync::LazyLock;
use vvv_bridge_proto::{hdr, shm::Format};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    Srgb,
    Edr,
}

impl Display {
    pub fn primaries(self) -> [f32; 8] {
        match self {
            Self::Srgb => [0.64, 0.33, 0.30, 0.60, 0.15, 0.06, 0.3127, 0.3290],
            Self::Edr => [0.708, 0.292, 0.170, 0.797, 0.131, 0.046, 0.3127, 0.3290],
        }
    }

    pub fn luminance(self) -> [f32; 3] {
        match self {
            Self::Srgb => [0.; 3],
            Self::Edr => [0.005, hdr::PEAK_NITS as f32, hdr::SDR_NITS as f32],
        }
    }

    pub fn mode_flags(self) -> u8 {
        // Bit 0 is EDR, bit 1 is 10 bits per component.
        match self {
            Self::Srgb => 0,
            Self::Edr => 3,
        }
    }

    pub fn format(self, requested: Format) -> Format {
        if self == Self::Srgb && requested == Format::Bt2020Pq10 {
            Format::Bgra
        } else {
            requested
        }
    }

    // WindowServer's half floats already include the sRGB transfer curve.
    // Keep that curve for SDR, or undo it before applying PQ to BT.2020.
    pub fn codes(self) -> &'static [u16] {
        static SDR: LazyLock<Vec<u16>> = LazyLock::new(|| {
            (0..=u16::MAX)
                .map(|bits| (half(bits).min(1.) * 255.).round() as u16)
                .collect()
        });
        static PQ: LazyLock<Vec<u16>> = LazyLock::new(|| {
            LINEAR
                .iter()
                .map(|&v| hdr::pq10(v as f64 * hdr::SDR_NITS) as u16)
                .collect()
        });
        match self {
            Self::Srgb => &SDR,
            Self::Edr => &PQ,
        }
    }
}

// Keep the SDR lookup's saturation rules for non-finite values too.
fn half(bits: u16) -> f32 {
    if bits >= 0x8000 {
        return 0.;
    }
    if bits >= 0x7c00 {
        return f32::INFINITY;
    }
    let e = i32::from(bits >> 10);
    let m = f32::from(bits & 1023);
    if e == 0 {
        m * 2f32.powi(-24)
    } else {
        (1. + m / 1024.) * 2f32.powi(e - 15)
    }
}

static LINEAR: LazyLock<Vec<f32>> = LazyLock::new(|| {
    // Limit highlights in linear light, in units of desktop white (EDR 1.0).
    let headroom = hdr::PEAK_NITS / hdr::SDR_NITS;
    (0..=u16::MAX)
        .map(|bits| hdr::linear(half(bits) as f64).min(headroom) as f32)
        .collect()
});

pub fn half_to_bgra(rgb: [usize; 3]) -> [u8; 4] {
    let [b, g, r] = hdr::sdr_bgr(rgb.map(|c| LINEAR[c]));
    [b, g, r, 255]
}
