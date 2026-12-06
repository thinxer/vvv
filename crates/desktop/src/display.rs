pub const MIN_DISPLAY_WIDTH: u16 = 320;
pub const MAX_DISPLAY_WIDTH: u16 = 7680;
pub const MIN_DISPLAY_HEIGHT: u16 = 200;
pub const MAX_DISPLAY_HEIGHT: u16 = 4320;

pub const DEFAULT_REFRESH_HZ: u32 = 60;
pub const MIN_REFRESH_HZ: u32 = 24;
pub const MAX_REFRESH_HZ: u32 = 120;

/// Returns whether `(width, height)` is within the display bounds accepted by `vvv-bridge`.
pub const fn is_valid_display_size(width: u32, height: u32) -> bool {
    width >= MIN_DISPLAY_WIDTH as u32
        && width <= MAX_DISPLAY_WIDTH as u32
        && height >= MIN_DISPLAY_HEIGHT as u32
        && height <= MAX_DISPLAY_HEIGHT as u32
}

/// Clamps a client-requested refresh rate to supported integer Hz bounds.
pub fn clamp_refresh_hz(hz: f64, max_hz: u32) -> u32 {
    let cap = max_hz.clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
    if !hz.is_finite() || hz <= 0.0 {
        DEFAULT_REFRESH_HZ.min(cap)
    } else {
        (hz.round() as u32).clamp(MIN_REFRESH_HZ, cap)
    }
}

/// Geometry and refresh cadence of a viewer's remote desktop. Both extents are in desktop orientation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayLayout {
    pub backing: (u16, u16),
    pub logical: (u16, u16),
    pub refresh_hz: u32,
}

impl DisplayLayout {
    pub fn from_rdp(backing: (u16, u16), desktop_scale: Option<u32>) -> Self {
        let scale = desktop_scale
            .filter(|s| (100..=500).contains(s))
            .unwrap_or(100);
        let logical = |n| ((u32::from(n) * 100 + scale / 2) / scale) as u16;
        Self {
            backing,
            logical: (logical(backing.0), logical(backing.1)),
            refresh_hz: DEFAULT_REFRESH_HZ,
        }
    }

    pub fn with_refresh_hz(mut self, refresh_hz: u32) -> Self {
        self.refresh_hz = refresh_hz.clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_scale_changes_only_the_logical_extent() {
        let pixels = (2106, 1418);
        let layout = DisplayLayout::from_rdp(pixels, Some(200));
        assert_eq!(layout.backing, pixels);
        assert_eq!(layout.logical, (1053, 709));
        assert_eq!(layout.refresh_hz, DEFAULT_REFRESH_HZ);
        assert_eq!(DisplayLayout::from_rdp(pixels, None).logical, pixels);
        assert_eq!(DisplayLayout::from_rdp(pixels, Some(0)).logical, pixels);
        assert_eq!(layout.with_refresh_hz(120).refresh_hz, 120);
        assert_eq!(layout.with_refresh_hz(5).refresh_hz, MIN_REFRESH_HZ);
    }

    #[test]
    fn clamp_refresh_hz_handles_invalid_fractional_and_capped_rates() {
        assert_eq!(clamp_refresh_hz(0.0, MAX_REFRESH_HZ), DEFAULT_REFRESH_HZ);
        assert_eq!(clamp_refresh_hz(f64::NAN, MAX_REFRESH_HZ), DEFAULT_REFRESH_HZ);
        assert_eq!(clamp_refresh_hz(-5.0, MAX_REFRESH_HZ), DEFAULT_REFRESH_HZ);
        assert_eq!(clamp_refresh_hz(59.94, MAX_REFRESH_HZ), 60);
        assert_eq!(clamp_refresh_hz(119.88, MAX_REFRESH_HZ), 120);
        assert_eq!(clamp_refresh_hz(10.0, MAX_REFRESH_HZ), MIN_REFRESH_HZ);
        assert_eq!(clamp_refresh_hz(240.0, MAX_REFRESH_HZ), MAX_REFRESH_HZ);
        assert_eq!(clamp_refresh_hz(120.0, 60), 60);
        assert_eq!(clamp_refresh_hz(0.0, 30), 30);
    }
}
