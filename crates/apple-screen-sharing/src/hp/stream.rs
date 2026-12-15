//! Clock-independent video production policy. Rates are bits/s and times are
//! relative to the session start. No packet format or codec assumptions.
use std::time::Duration;

const TIERS: [u32; 4] = [15, 20, 30, 60];
const QUEUE_BUDGET: Duration = Duration::from_millis(20);
pub(crate) const LONG_FRAME: Duration = Duration::from_millis(100);
pub(crate) const MAX_FRAME_GRACE: Duration = Duration::from_millis(500);

/// Overlap encoding with the tail of the current transmission. Until the
/// sender has picked up a frame its size is unknown, so don't queue another.
#[derive(Default)]
pub(crate) struct FramePolicy {
    remaining: Option<u64>,
    pace: u32,
    pub expected_finish: Duration,
    slow_frames: u8,
    fps_limit: Option<(u32, Duration)>,
}

fn drain(bytes: u64, bps: u32) -> Duration {
    Duration::from_secs_f64(bytes as f64 * 8.0 / f64::from(bps.max(1)))
}

impl FramePolicy {
    pub fn begin(&mut self, now: Duration, coded_bytes: usize, pace: u32, fps: u32, refresh: bool) {
        // Match the packetizer's approximate wire overhead. Actual datagrams
        // retire this estimate, and finish() clears any rounding residue.
        let bytes = (coded_bytes as u64).saturating_mul(108).div_ceil(100);
        self.remaining = Some(bytes);
        self.pace = pace;
        let duration = drain(bytes, pace);
        if duration >= LONG_FRAME {
            self.expected_finish = now + duration.min(MAX_FRAME_GRACE);
        }

        // Ignore occasional keyframes. Repeated large inter frames can
        // overwhelm even an encoder configured for the right mean bitrate.
        if !refresh {
            let limit = Duration::from_secs_f64(1.5 / f64::from(fps.max(1)))
                .clamp(Duration::from_millis(35), LONG_FRAME);
            if duration > limit {
                self.slow_frames += 1;
                if self.slow_frames >= 3 {
                    let tier = TIERS.into_iter().rev().find(|&hz| hz < fps).unwrap_or(15);
                    self.fps_limit = Some((tier, now + Duration::from_secs(2)));
                    self.slow_frames = 0;
                }
            } else {
                self.slow_frames = 0;
            }
        }
    }

    pub fn sent(&mut self, wire_bytes: usize, pace: u32) {
        if let Some(left) = &mut self.remaining {
            *left = left.saturating_sub(wire_bytes as u64);
        }
        self.pace = pace;
    }

    pub fn finish(&mut self) {
        self.remaining = None;
    }

    pub fn can_submit(&self, outstanding: u64) -> bool {
        match outstanding {
            0 => true,
            1 => self
                .remaining
                .is_some_and(|n| drain(n, self.pace) <= QUEUE_BUDGET),
            _ => false,
        }
    }

    pub fn fps_cap(&self, display: u32, now: Duration) -> u32 {
        self.fps_limit
            .filter(|&(_, until)| now < until)
            .map_or(display, |(hz, _)| hz.min(display))
    }
}

/// Lower cadence immediately on starvation. Require more bits per pixel
/// before stepping up, so a small change cannot continually toggle a tier.
pub(crate) fn adaptive_fps(display: u32, current: u32, pixels: u64, bps: u32) -> u32 {
    let cap = display.clamp(1, 240);
    let min = cap.min(TIERS[0]);
    if pixels == 0 {
        return cap;
    }
    let current = current.clamp(min, cap);
    let bpp = |hz| f64::from(bps) / (pixels as f64 * f64::from(hz));
    let down = bpp(current) < 0.0045;
    let threshold = if down { 0.0045 } else { 0.0065 };
    let mut chosen = if down { min } else { current };
    for hz in TIERS.into_iter().chain([cap]) {
        if hz > chosen && hz <= cap && bpp(hz) >= threshold {
            chosen = hz;
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;
    const ZERO: Duration = Duration::ZERO;

    #[test]
    fn queue_admission_uses_remaining_wire_time_and_latest_rate() {
        let mut policy = FramePolicy::default();
        assert!(policy.can_submit(0));
        assert!(!policy.can_submit(1));
        policy.begin(ZERO, 30_000, 560_803, 30, false);
        assert!(!policy.can_submit(1));
        policy.sent(31_200, 364_800);
        assert!(!policy.can_submit(1)); // 1200 bytes take 26 ms
        policy.sent(400, 364_800);
        assert!(policy.can_submit(1));
        assert!(!policy.can_submit(2));
        policy.finish();
        assert!(!policy.can_submit(1));
        assert!(policy.can_submit(0));
    }

    #[test]
    fn inter_frame_pressure_is_temporary_and_refreshes_do_not_count() {
        let mut policy = FramePolicy::default();
        for _ in 0..4 {
            policy.begin(ZERO, 50_000, 500_000, 30, true);
            policy.finish();
        }
        assert_eq!(policy.fps_cap(60, ZERO), 60);
        for bytes in [18_925, 29_999, 27_808] {
            policy.begin(ZERO, bytes, 560_803, 30, false);
            policy.finish();
        }
        assert_eq!(policy.fps_cap(60, ZERO), 20);
        assert_eq!(policy.fps_cap(60, Duration::from_secs(2)), 60);
    }

    #[test]
    fn cadence_tracks_budget_and_never_exceeds_display() {
        let fps = |current, bps| adaptive_fps(60, current, 2752 * 2064, bps);
        assert_eq!(fps(60, 400_000), 15);
        assert_eq!(fps(60, 650_000), 20);
        assert_eq!(fps(15, 800_000), 20);
        assert_eq!(fps(20, 1_500_000), 30);
        assert_eq!(fps(30, 3_000_000), 60);
        assert_eq!(adaptive_fps(10, 60, 100, 3_000_000), 10);
    }
}
