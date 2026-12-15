// SPDX-License-Identifier: Apache-2.0
//! Per-session video RTP accounting and a shared original/repair pacing budget.

use crate::hp::ratecontrol::RateDecision;
use crate::hp::stream::FramePolicy;
use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

pub(super) const PACER_BURST_BYTES: u64 = 1500;
const REPAIR_LIMIT: usize = 128;
const REPAIR_MAX_AGE: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Counts {
    pub offered_coded: u64,
    pub offered_primary: u64,
    pub offered_repair: u64,
    pub submitted_primary: u64,
    pub submitted_repair: u64,
    pub failed_primary: u64,
    pub failed_repair: u64,
    pub repairs_sent: u64,
    pub repairs_dropped: u64,
}

impl Counts {
    pub fn delta(self, prev: Self) -> Self {
        Self {
            offered_coded: self.offered_coded.saturating_sub(prev.offered_coded),
            offered_primary: self.offered_primary.saturating_sub(prev.offered_primary),
            offered_repair: self.offered_repair.saturating_sub(prev.offered_repair),
            submitted_primary: self
                .submitted_primary
                .saturating_sub(prev.submitted_primary),
            submitted_repair: self.submitted_repair.saturating_sub(prev.submitted_repair),
            failed_primary: self.failed_primary.saturating_sub(prev.failed_primary),
            failed_repair: self.failed_repair.saturating_sub(prev.failed_repair),
            repairs_sent: self.repairs_sent.saturating_sub(prev.repairs_sent),
            repairs_dropped: self.repairs_dropped.saturating_sub(prev.repairs_dropped),
        }
    }
}

pub(super) fn bps(bytes: u64, dt: Duration) -> u32 {
    if dt.is_zero() {
        return 0;
    }
    (bytes as f64 * 8.0 / dt.as_secs_f64())
        .round()
        .clamp(0.0, u32::MAX as f64) as u32
}

pub(super) struct Repair {
    pub packet: Vec<u8>,
    pub deadline: Instant,
    pub arrival: Option<SystemTime>,
}

pub(super) struct Traffic {
    pub frames: Mutex<FramePolicy>,
    pub started: Instant,
    counts: Mutex<Counts>,
    repairs: Mutex<VecDeque<Repair>>,
    decision: Mutex<RateDecision>,
}

impl Traffic {
    pub fn new(initial: RateDecision) -> Self {
        Self {
            started: Instant::now(),
            frames: Mutex::default(),
            counts: Mutex::new(Counts::default()),
            repairs: Mutex::new(VecDeque::new()),
            decision: Mutex::new(initial),
        }
    }

    pub fn snapshot(&self) -> Counts {
        *self.counts.lock().unwrap()
    }

    /// Publish even pacing-only changes. Only encoder changes need a wakeup.
    pub fn publish(&self, next: RateDecision) -> bool {
        let mut decision = self.decision.lock().unwrap();
        let changed = decision.encoder_bps != next.encoder_bps;
        *decision = next;
        changed
    }

    pub fn decision(&self) -> RateDecision {
        *self.decision.lock().unwrap()
    }

    pub fn offer_coded(&self, bytes: usize) {
        self.counts.lock().unwrap().offered_coded += bytes as u64;
    }

    pub fn offer_primary(&self, bytes: usize) {
        self.counts.lock().unwrap().offered_primary += bytes as u64;
    }

    // Only the actual successful complete UDP datagram contributes to submitted traffic.
    // Charge the pacer for attempted sends even on failure, avoiding an error busy loop.
    pub fn submit(
        &self,
        packet_len: usize,
        overhead: usize,
        repair: bool,
        send: impl FnOnce() -> io::Result<usize>,
    ) -> io::Result<usize> {
        let result = send().and_then(|n| {
            if n == packet_len {
                Ok(n)
            } else {
                Err(io::Error::new(io::ErrorKind::WriteZero, "short UDP send"))
            }
        });
        let mut c = self.counts.lock().unwrap();
        match (repair, &result) {
            (false, Ok(n)) => c.submitted_primary += (*n + overhead) as u64,
            (true, Ok(n)) => {
                c.submitted_repair += (*n + overhead) as u64;
                c.repairs_sent += 1;
            }
            (false, Err(_)) => c.failed_primary += 1,
            (true, Err(_)) => c.failed_repair += 1,
        }
        result
    }

    pub fn drop_repair(&self) {
        self.counts.lock().unwrap().repairs_dropped += 1;
    }

    pub fn enqueue(
        &self,
        packet: Vec<u8>,
        overhead: usize,
        now: Instant,
        arrival: Option<SystemTime>,
    ) {
        let mut q = self.repairs.lock().unwrap();
        let mut c = self.counts.lock().unwrap();
        c.offered_repair += (packet.len() + overhead) as u64;
        while q.front().is_some_and(|r| r.deadline <= now) {
            q.pop_front();
            c.repairs_dropped += 1;
        }
        // Exact encrypted packet identity includes SSRC/sequence, without changing SRTP.
        if q.len() >= REPAIR_LIMIT || q.iter().any(|r| r.packet == packet) {
            c.repairs_dropped += 1;
            return;
        }
        q.push_back(Repair {
            packet,
            deadline: now + REPAIR_MAX_AGE,
            arrival,
        });
    }

    pub fn pop(&self, now: Instant) -> Option<Repair> {
        let mut q = self.repairs.lock().unwrap();
        let mut expired = 0u64;
        while q.front().is_some_and(|r| r.deadline <= now) {
            q.pop_front();
            expired += 1;
        }
        if expired > 0 {
            self.counts.lock().unwrap().repairs_dropped += expired;
        }
        q.pop_front()
    }
}

pub(super) struct Pacer {
    tokens: f64,
    last: Option<Instant>,
    last_bps: u32,
    waiting: bool,
}

impl Pacer {
    pub fn new() -> Self {
        Self {
            tokens: PACER_BURST_BYTES as f64,
            last: None,
            last_bps: 0,
            waiting: false,
        }
    }

    pub fn last_bps(&self) -> u32 {
        self.last_bps
    }

    // A wait does not reserve bytes: re-poll at the current rate, then debit exactly once.
    // While actively waiting for a packet, allow modest oversleep credit (up to PACER_BURST_BYTES
    // above the packet size) so Linux timer slack does not silently erode high-bitrate pacing,
    // while idle bursts remain capped at PACER_BURST_BYTES.
    pub fn poll(&mut self, bytes: usize, rate: u32, now: Instant) -> Duration {
        let rate = rate.max(1);
        let burst = PACER_BURST_BYTES as usize;
        let capacity = if self.waiting {
            bytes.saturating_add(burst) as f64
        } else {
            burst.max(bytes) as f64
        };
        if let Some(last) = self.last {
            let refill = self.last_bps.min(rate) as f64 / 8.0;
            self.tokens = (self.tokens
                + now.saturating_duration_since(last).as_secs_f64() * refill)
                .min(capacity);
        }
        self.last = Some(now);
        self.last_bps = rate;
        let deficit = bytes as f64 - self.tokens;
        if deficit <= 1e-7 {
            self.tokens = (self.tokens - bytes as f64).clamp(0.0, burst as f64);
            self.waiting = false;
            Duration::ZERO
        } else {
            self.waiting = true;
            Duration::from_secs_f64(deficit * 8.0 / rate as f64)
                .max(Duration::from_nanos(1))
                .min(POLL)
        }
    }

    pub fn acquire(
        &mut self,
        bytes: usize,
        rate: impl Fn() -> u32,
        stop: &AtomicBool,
        deadline: Option<Instant>,
    ) -> bool {
        loop {
            let now = Instant::now();
            if stop.load(Ordering::Relaxed) || deadline.is_some_and(|d| now >= d) {
                self.waiting = false;
                return false;
            }
            let mut wait = self.poll(bytes, rate(), now);
            if wait.is_zero() {
                return true;
            }
            if let Some(d) = deadline {
                wait = wait.min(d.saturating_duration_since(now));
            }
            std::thread::sleep(wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn pacing_changes_publish_without_reconfiguring_the_encoder() {
        let initial = RateDecision::initial(8_000_000);
        let traffic = Traffic::new(initial);
        let stalled = RateDecision {
            bandwidth_bps: Some(384_000),
            allow_burst: false,
            ..initial
        };
        assert!(!traffic.publish(stalled));
        assert_eq!(traffic.decision(), stalled);
        let recovered = RateDecision::initial(2_000_000);
        assert!(traffic.publish(recovered));
        assert_eq!(traffic.decision(), recovered);
        assert!(!traffic.publish(recovered));
    }

    #[test]
    fn long_refresh_samples_are_per_datagram_and_idle_is_zero() {
        let t = Traffic::new(RateDecision::initial(20_000_000));
        let mut previous = Counts::default();
        t.offer_coded(1_000_000);
        for _ in 0..4 {
            for _ in 0..250 {
                t.offer_primary(1000);
                t.submit(972, 28, false, || Ok(972)).unwrap();
            }
            let current = t.snapshot();
            assert_eq!(
                bps(current.delta(previous).submitted_primary, ms(250)),
                8_000_000
            );
            previous = current;
        }
        assert_eq!(t.snapshot().offered_coded, 1_000_000);
        assert_eq!(t.snapshot().delta(previous).submitted_primary, 0);
    }

    #[test]
    fn failures_and_short_sends_are_not_submissions() {
        let t = Traffic::new(RateDecision::initial(20_000_000));
        t.offer_primary(3000);
        t.submit(972, 28, false, || Ok(972)).unwrap();
        assert!(
            t.submit(972, 28, false, || Err(io::ErrorKind::WouldBlock.into()))
                .is_err()
        );
        assert!(t.submit(972, 28, false, || Ok(1)).is_err());
        let c = t.snapshot();
        assert_eq!(
            (c.offered_primary, c.submitted_primary, c.failed_primary),
            (3000, 1000, 2)
        );
    }

    #[test]
    fn nack_burst_bounded_deduplicated_and_expired() {
        let t = Traffic::new(RateDecision::initial(20_000_000));
        let now = t.started;
        for i in 0..200u16 {
            t.enqueue(i.to_be_bytes().to_vec(), 28, now, None);
        }
        t.enqueue(0u16.to_be_bytes().to_vec(), 28, now, None);
        assert_eq!(t.snapshot().repairs_dropped, 73);
        let p = t.pop(now).unwrap();
        t.submit(p.packet.len(), 28, true, || Ok(p.packet.len()))
            .unwrap();
        assert_eq!(t.snapshot().submitted_repair, 30);
        assert_eq!(t.snapshot().submitted_primary, 0);
        assert!(t.pop(now + ms(250)).is_none());
        assert_eq!(t.snapshot().repairs_dropped, 200);
        t.enqueue(vec![1], 28, now + ms(251), None);
        t.enqueue(vec![1], 28, now + ms(251), None);
        assert_eq!(t.snapshot().repairs_dropped, 201);
        assert!(t.pop(now + ms(251)).is_some());
        assert!(t.pop(now + ms(251)).is_none());
    }

    #[test]
    fn shared_budget_and_bandwidth_drop_do_not_forgive_debt() {
        let now = Instant::now();
        let mut p = Pacer::new();
        assert!(p.poll(1500, 8_000_000, now).is_zero()); // original
        assert!(!p.poll(1500, 8_000_000, now).is_zero()); // repair
        assert!(!p.poll(1500, 800_000, now + ms(1)).is_zero());
        assert!(!p.poll(1500, 800_000, now + ms(14)).is_zero());
        assert!(p.poll(1500, 800_000, now + ms(15)).is_zero());
        assert!(!p.poll(1500, 800_000, now + ms(15)).is_zero()); // next original
        assert!(p.poll(1500, 800_000, now + ms(30)).is_zero());
        // At 100 kbps, 1500 bytes take 120 ms, not 25 ms.
        assert!(!p.poll(1500, 100_000, now + ms(55)).is_zero());
        assert!(!p.poll(1500, 100_000, now + ms(149)).is_zero());
        assert!(p.poll(1500, 100_000, now + ms(150)).is_zero());
        // Idle gap refills tokens capped at PACER_BURST_BYTES (1500 B).
        assert!(p.poll(1500, 100_000, now + ms(1000)).is_zero());
        assert!(!p.poll(1500, 100_000, now + ms(1000)).is_zero());
    }

    #[test]
    fn active_pacing_carries_over_sleep_oversleep_at_high_bitrate() {
        let now = Instant::now();
        let mut p = Pacer::new();
        // At 60 Mbps, 1500 B = 200 us. Drain initial burst, then simulate 50 us timer slack.
        assert!(p.poll(1500, 60_000_000, now).is_zero());
        assert_eq!(p.poll(1500, 60_000_000, now), Duration::from_micros(200));
        let t1 = now + Duration::from_micros(250);
        assert!(p.poll(1500, 60_000_000, t1).is_zero());
        // The 50 us oversleep (375 B) carries over, so the next 1500 B packet only waits 150 us.
        let w2 = p.poll(1500, 60_000_000, t1);
        assert!((w2.as_secs_f64() - 150e-6).abs() < 1e-6, "{w2:?}");
    }

    #[test]
    fn acquire_respects_short_deadline_without_full_poll_overshoot() {
        let mut p = Pacer::new();
        let stop = AtomicBool::new(false);
        assert!(p.acquire(1500, || 100_000, &stop, None));
        let start = Instant::now();
        let ok = p.acquire(1500, || 100_000, &stop, Some(start + ms(1)));
        assert!(!ok);
        assert!(start.elapsed() < ms(50));
    }
}
