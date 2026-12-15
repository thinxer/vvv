//! Estimate a sustainable video rate from repeated troughs under load.
//! All input is timestamped by the caller. Read time determines freshness,
//! even if the receiver stops providing bandwidth estimates.
use std::{collections::VecDeque, time::Duration};

const WINDOW: Duration = Duration::from_secs(10);
const INTERVAL: Duration = Duration::from_millis(250);
const MAX_SAMPLES: usize = (WINDOW.as_millis() / INTERVAL.as_millis()) as usize;
const MIN_SAMPLES: usize = 8;

#[derive(Default)]
pub(super) struct SustainableRate {
    samples: VecDeque<(Duration, u32)>,
}

impl SustainableRate {
    pub fn observe(&mut self, now: Duration, bps: u32) {
        if self
            .samples
            .back()
            .is_some_and(|&(at, _)| now.saturating_sub(at) < INTERVAL)
        {
            return;
        }
        if self.samples.len() == MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((now, bps));
    }

    pub fn limit(&self, now: Duration) -> Option<u32> {
        let first = self
            .samples
            .partition_point(|&(at, _)| now.saturating_sub(at) >= WINDOW);
        let count = self.samples.len() - first;
        if count < MIN_SAMPLES {
            return None;
        }
        // A single dip or a steady low estimate should still permit probes.
        let samples = self.samples.iter().skip(first).map(|&(_, rate)| rate);
        let mut sorted = [0; MAX_SAMPLES];
        for (dst, bps) in sorted.iter_mut().zip(samples.clone()) {
            *dst = bps;
        }
        let low = *sorted[..count].select_nth_unstable(count / 5).1;
        let high = low.saturating_mul(2);
        let mut seen_low = false;
        let mut recovered = false;
        for rate in samples {
            if rate <= low {
                if recovered {
                    return Some(low);
                }
                seen_low = true;
            } else if seen_low && rate >= high {
                recovered = true;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_expire_without_new_observations() {
        let mut rate = SustainableRate::default();
        for i in 0..12 {
            rate.observe(INTERVAL * i, if i % 4 == 0 { 500_000 } else { 2_000_000 });
        }
        assert_eq!(rate.limit(WINDOW - INTERVAL), Some(500_000));
        // Eleven samples remain, but the oldest trough has aged out.
        assert_eq!(rate.limit(WINDOW), None);
    }

    #[test]
    fn one_dip_or_many_reports_of_one_dip_do_not_set_a_limit() {
        let mut rate = SustainableRate::default();
        for t in (0..15_000).step_by(10) {
            let bps = if (6000..=9000).contains(&t) {
                500_000
            } else {
                2_000_000
            };
            rate.observe(Duration::from_millis(t), bps);
            assert_eq!(rate.limit(Duration::from_millis(t)), None);
        }
        assert!(rate.samples.len() <= MAX_SAMPLES);
    }
}
