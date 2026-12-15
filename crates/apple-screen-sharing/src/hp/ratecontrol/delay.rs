//! Delay measurements for separating changing path latency from queueing.
use super::{
    ACK_MIN_SAMPLES, ACK_SAMPLE_GAP, FEEDBACK_TTL, JITTER_MULTIPLIER, JITTER_WINDOW,
    OWRD_FLOOR_WINDOW, PROBE_INTERVAL, QUEUE_HIGH, QUEUE_LOW,
    feedback::{Report, ReportSample},
};
use std::{collections::VecDeque, time::Duration};

/// Sliding-window minimum tracker used to isolate queueing delay from base path propagation
/// delay on both `RCTL` one-way delay (`owrd`) and fallback `DON_ACK` round-trip samples.
#[derive(Default)]
struct DelayWindow {
    samples: VecDeque<(Duration, f64)>,
}

impl DelayWindow {
    fn push_and_floor(&mut self, now: Duration, value: f64) -> f64 {
        while self
            .samples
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) > OWRD_FLOOR_WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((now, value));
        self.floor().unwrap_or(value)
    }

    fn len(&self) -> usize {
        self.samples.len()
    }

    fn latest_queueing(&self) -> Option<f64> {
        Some(self.samples.back()?.1 - self.floor()?)
    }

    fn floor(&self) -> Option<f64> {
        (!self.samples.is_empty()).then(|| {
            self.samples
                .iter()
                .map(|&(_, d)| d)
                .fold(f64::INFINITY, f64::min)
        })
    }
}

#[derive(Default)]
pub(super) struct DelayHistory {
    owrd_window: DelayWindow,
    ack_ewma: Option<f64>,
    ack_jitter: f64,
    pub last_ack_sample: Option<Duration>,
    ack_window: DelayWindow,
    pub rtt_ewma: Option<f64>,
}

pub(super) struct AckSample {
    pub baseline: f64,
    pub margin: f64,
    pub sustained: bool,
}

impl DelayHistory {
    pub fn observe_owrd(&mut self, now: Duration, delay: f64) -> f64 {
        self.owrd_window.push_and_floor(now, delay)
    }

    pub fn receiver_queue(&self) -> Option<f64> {
        self.owrd_window.latest_queueing()
    }

    pub fn recent_ack(&self, now: Duration, age: Duration) -> Option<f64> {
        self.ack_window
            .samples
            .back()
            .filter(|(at, _)| now.saturating_sub(*at) <= age)
            .map(|&(_, delay)| delay)
    }

    pub fn observe_ack(&mut self, now: Duration, delay: f64, has_rctl: bool) -> Option<AckSample> {
        if self
            .last_ack_sample
            .is_some_and(|t| now.saturating_sub(t) < ACK_SAMPLE_GAP)
        {
            return None;
        }
        self.last_ack_sample = Some(now);
        let prior = self.recent_ack(now, PROBE_INTERVAL);
        let floor = self.ack_window.push_and_floor(now, delay);
        if has_rctl {
            self.update_jitter(delay, prior);
        } else {
            self.ack_ewma = Some(
                self.ack_ewma
                    .map_or(delay, |prev| prev * 0.75 + delay * 0.25),
            );
        }
        let margin = self.jitter_margin(now);
        let baseline = floor + margin;
        let sustained =
            delay - baseline >= QUEUE_LOW && prior.is_some_and(|d| d - baseline >= QUEUE_LOW);
        Some(AckSample {
            baseline,
            margin,
            sustained,
        })
    }

    pub fn ack_floor(&self) -> Option<f64> {
        self.ack_window.floor()
    }

    pub fn ack_queueing(&self) -> Option<f64> {
        if self.ack_window.len() < ACK_MIN_SAMPLES {
            return None;
        }
        Some(self.ack_ewma? - self.ack_floor()?)
    }

    // Allow four times the smoothed ACK variation, keeping the delay
    // threshold between 20 and 40 ms. Discard stale jitter after a pause.
    pub fn jitter_margin(&self, now: Duration) -> f64 {
        if self
            .last_ack_sample
            .is_none_or(|at| now.saturating_sub(at) > PROBE_INTERVAL)
        {
            return 0.0;
        }
        (JITTER_MULTIPLIER * self.ack_jitter - QUEUE_LOW).clamp(0.0, QUEUE_LOW)
    }

    // Successive differences distinguish variable ACK timing from a steady
    // queue. Clip outliers and warm up the average over the first few frames.
    fn update_jitter(&mut self, delay: f64, prior: Option<f64>) {
        if let Some(d) = prior {
            let variation = (delay - d).abs().min(QUEUE_HIGH);
            let window = self.ack_window.len().clamp(ACK_MIN_SAMPLES, JITTER_WINDOW) as f64;
            self.ack_jitter += (variation - self.ack_jitter) / window;
        } else {
            self.ack_jitter = 0.0;
        }
    }

    // Tolerance for matching frame ACKs to independent SR/RR timings.
    // Keep a fixed upper bound so high latency cannot hide arbitrary queues.
    fn rtt_tolerance(rtt: f64) -> f64 {
        (rtt * 0.10).clamp(QUEUE_LOW, 0.060)
    }

    // One clean report can explain a sudden rise in both delay signals.
    // Hold additional delay cuts briefly, without overriding actual loss.
    pub fn possible_path_change(&self, now: Duration, report: Option<&ReportSample>) -> bool {
        let Some(report) = report else {
            return false;
        };
        let Some(rtt) = report.rtt else { return false };
        report.clean_streak > 0
            && now.saturating_sub(report.at) <= FEEDBACK_TTL
            && self.ack_window.floor().is_some_and(|base| rtt - base >= QUEUE_HIGH)
            // Apply the same two-sample rule as sustained ACK queueing.
            && self.ack_window.samples.iter().rev().take(2).any(|&(at, ack)| {
                now.saturating_sub(at) <= PROBE_INTERVAL
                    && (ack - rtt).abs() <= Self::rtt_tolerance(rtt)
            })
    }

    // Confirm two consistent RTT measurements against the best recent ACK
    // between reports. A single queued frame at the end need not veto a move.
    pub fn observe_rtt(&mut self, report: &Report, now: Duration) -> bool {
        let Some(current) = report.rtt else {
            return false;
        };
        self.rtt_ewma = Some(
            self.rtt_ewma
                .map_or(current, |prev| prev * 0.75 + current * 0.25),
        );
        let Some((since, old)) = report.previous_rtt.filter(|_| report.clean) else {
            return false;
        };
        let rtt = old.min(current);
        let tolerance = Self::rtt_tolerance(rtt);
        let Some(floor) = self.ack_window.floor() else {
            return false;
        };
        if rtt - floor < QUEUE_HIGH || (old - current).abs() > tolerance {
            return false;
        }
        let Some(&(at, ack)) = self
            .ack_window
            .samples
            .iter()
            .filter(|(at, _)| *at > since && now.saturating_sub(*at) <= FEEDBACK_TTL)
            .min_by(|a, b| a.1.total_cmp(&b.1))
        else {
            return false;
        };
        if (ack - rtt).abs() > tolerance {
            return false;
        }
        tracing::debug!(target: "hp_video", old_ms = floor * 1e3, rtt_ms = rtt * 1e3,
            ack_ms = ack * 1e3, "reset stale delay baseline");
        self.ack_window.samples.clear();
        self.ack_window.push_and_floor(at, ack);
        self.ack_ewma = None;
        self.ack_jitter = 0.0;
        self.owrd_window.samples.clear();
        self.rtt_ewma = Some(current);
        true
    }
}
