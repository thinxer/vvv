//! Per-viewer EGFX feedback. Only matched acknowledgements for encoded frames
//! count, so idle desktops and late acknowledgements after resize add no samples.
use std::time::{Duration, Instant};

pub(super) struct Feedback {
    ceiling: u32,
    pub target: u32,
    pending: Option<(u32, Instant)>,
    streak: i8,
    last_change: Instant,
}

impl Feedback {
    #[cfg(test)]
    pub fn new(ceiling: u32) -> Self {
        Self::new_at(ceiling, Instant::now())
    }

    pub fn new_at(ceiling: u32, now: Instant) -> Self {
        Self {
            ceiling,
            target: ceiling,
            pending: None,
            streak: 0,
            last_change: now,
        }
    }

    pub fn sent(&mut self, id: u32, now: Instant) {
        self.pending = Some((id, now));
    }

    pub fn ack(&mut self, id: u32, queue: u32, now: Instant) {
        let Some((frame, sent)) = self.pending else {
            return;
        };
        if frame != id {
            return;
        }
        self.pending = None;
        if queue == u32::MAX {
            self.streak = 0;
            return;
        }
        let delay = now.duration_since(sent);
        self.streak = if delay >= Duration::from_millis(100) {
            (self.streak.max(0) + 1).min(3)
        } else if delay <= Duration::from_millis(45) {
            (self.streak.min(0) - 1).max(-12)
        } else {
            0
        };
        if now.duration_since(self.last_change) < Duration::from_secs(1) {
            return;
        }
        let new = match self.streak {
            3 => (self.target - self.target / 4).max(self.ceiling.min(256_000)),
            -12 => self
                .target
                .saturating_add((self.ceiling / 16).max(1))
                .min(self.ceiling),
            _ => return,
        };
        self.streak = 0;
        self.target = new;
        self.last_change = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matched_delays_reduce_rate_and_fast_delivery_recovers() {
        let mut f = Feedback::new(8_000_000);
        let mut now = f.last_change + Duration::from_secs(2);
        for id in 0..3 {
            f.sent(id, now);
            f.ack(id.wrapping_sub(1), 0, now);
            now += Duration::from_millis(120);
            f.ack(id, 0, now);
        }
        assert_eq!(f.target, 6_000_000);
        now += Duration::from_secs(1);
        for id in 3..15 {
            f.sent(id, now);
            now += Duration::from_millis(20);
            f.ack(id, 0, now);
        }
        assert_eq!(f.target, 6_500_000);
    }

    #[test]
    fn suspend_ack_cooldown_and_floor_clamp() {
        let t0 = Instant::now();
        let mut f = Feedback::new_at(300_000, t0);
        let mut now = t0 + Duration::from_secs(2);

        // Two slow acks followed by SUSPEND_ACK (u32::MAX) resets streak without reducing rate.
        for id in 0..2 {
            f.sent(id, now);
            now += Duration::from_millis(120);
            f.ack(id, 0, now);
        }
        f.sent(2, now);
        now += Duration::from_millis(200);
        f.ack(2, u32::MAX, now);
        assert_eq!(f.target, 300_000);

        // Three slow acks reduce target, clamped to floor 256_000.
        for id in 3..6 {
            f.sent(id, now);
            now += Duration::from_millis(120);
            f.ack(id, 0, now);
        }
        assert_eq!(f.target, 256_000);

        // Within 1s cooldown, another 3 slow acks do not change target even with higher ceiling.
        let mut g = Feedback::new_at(8_000_000, t0);
        let mut now = t0 + Duration::from_secs(2);
        for id in 0..3 {
            g.sent(id, now);
            now += Duration::from_millis(120);
            g.ack(id, 0, now);
        }
        assert_eq!(g.target, 6_000_000);
        // Only +400ms later (< 1s cooldown) another 3 slow acks cannot reduce further.
        for id in 3..6 {
            g.sent(id, now);
            now += Duration::from_millis(120);
            g.ack(id, 0, now);
        }
        assert_eq!(g.target, 6_000_000);
    }
}
