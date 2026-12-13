//! Sender-side rate control driven by the receiver's RTCP feedback.
//!
//! Use the viewer's RCTL bandwidth estimate and one-way relative delay for
//! the normal encoder ramp. A busy sender with timely frame ACKs can probe
//! above a low estimate. Loss or sustained queueing can limit both the encoder
//! and the wire pacer below the quality floor. Only successful delivery earns
//! recovery from that limit, even if the estimate disappears.
//!
//! Viewers that never send RCTL use the ACK-delay and loss fallback.

use std::collections::VecDeque;
use std::time::Duration;

use super::rtcp::RtcpEvent;

/// One decoded `RCTL` payload (`VCMediaControlInfo` version 2, 20 bytes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateFeedback {
    /// Second header byte. Loss-related (receiver stat * 1000 / 20); always 0 in our runs.
    pub loss_raw: u8,
    /// Our RTP timestamp echoed back, low precision (>> 8).
    pub echo_ts: u16,
    pub ms_since_last_rx: u16,
    /// Receiver clock in 1/1024 s, wrapping.
    pub rx_time_1024: u16,
    /// One-way relative delay in seconds (13 fractional bits on the wire, saturates at 8 s).
    pub owrd: f64,
    pub bursty_loss: u8,
    /// Received video packets, 12-bit wrapping counter.
    pub rx_packets: u16,
    /// Receiver bandwidth estimate. 0 for the first ~2.5 s (no estimate yet).
    pub bwe_bps: u32,
}

impl RateFeedback {
    /// Parses the APP data after the `RCTL` name.
    pub fn parse(data: &[u8]) -> Option<Self> {
        let d: &[u8; 20] = data.get(..20)?.try_into().ok()?;
        if d[0] & 0xc0 != 0x80 || u16::from_be_bytes([d[2], d[3]]) != 4 {
            return None;
        }
        let w = |i: usize| u16::from_be_bytes([d[2 * i], d[2 * i + 1]]);
        Some(RateFeedback {
            loss_raw: d[1],
            echo_ts: w(2),
            ms_since_last_rx: w(5),
            rx_time_1024: w(6),
            owrd: f64::from(w(7)) / 8192.0,
            bursty_loss: (w(8) >> 12) as u8,
            rx_packets: w(8) & 0x0fff,
            bwe_bps: u32::from(w(9)) * 1000,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RateConfig {
    pub min_bps: u32,
    pub start_bps: u32,
    /// Negotiated maximum (the receiver's estimate never exceeds it either).
    pub max_bps: u32,
}

impl Default for RateConfig {
    fn default() -> Self {
        RateConfig {
            min_bps: 1_000_000,
            start_bps: 20_000_000,
            max_bps: 60_000_000,
        }
    }
}

impl RateConfig {
    /// Rate bounds for constrained links (`MODE_LOW_BANDWIDTH_VIDEO`).
    pub fn low_bandwidth() -> Self {
        RateConfig {
            min_bps: 1_000_000,
            start_bps: 6_000_000,
            max_bps: 20_000_000,
        }
    }

    /// Scale the minimum bitrate floor proportionally to display resolution (~0.4 bps/pixel,
    /// capped at 3 Mbps) so high-DPI Retina desktops never collapse into 1 Mbps CBR blur.
    pub fn with_pixels(mut self, pixels: u64) -> Self {
        let floor = ((pixels * 2) / 5).clamp(u64::from(self.min_bps), 3_000_000) as u32;
        self.min_bps = floor.min(self.start_bps).min(self.max_bps);
        self
    }

    /// Apply an optional bitrate ceiling without lifting the floor above it.
    pub fn with_cap(mut self, cap_bps: Option<u64>) -> Self {
        if let Some(bps) = cap_bps {
            let cap = bps.clamp(1, u32::MAX as u64) as u32;
            self.max_bps = self.max_bps.min(cap);
            self.start_bps = self.start_bps.min(self.max_bps);
            self.min_bps = self.min_bps.min(self.start_bps);
        }
        self
    }
}

const QUEUE_HIGH: f64 = 0.050;
const QUEUE_LOW: f64 = 0.020;
const DECREASE_FACTOR: f64 = 0.85;
const BWE_HEADROOM: f64 = 0.9;
const RAMP_PER_SEC: f64 = 0.08;
const FAST_RAMP_PER_SEC: f64 = 0.35;
/// Conservative initial bitrate for a cold `MODE_VIDEO` session before link capacity is proven.
pub const COLD_START_BPS: u32 = 8_000_000;
/// Maximum unprobed target bitrate an idle desktop may ramp to without sustained wire traffic.
pub const IDLE_RAMP_CAP_BPS: u32 = 8_000_000;
/// Minimum resumed target across in-session renegotiations unless `cfg.max_bps` is lower.
pub const RESUME_FLOOR_BPS: u32 = 2_500_000;
const MIN_DECREASE_GAP: Duration = Duration::from_millis(300);
const FIR_WINDOW: Duration = Duration::from_secs(2);
const FIR_BURST: usize = 3;
const FIR_FACTOR: f64 = 0.7;
/// Coalesce per-tile FIRs and in-flight repeats for the same unrecovered frame (scaled by RTT).
const FIR_SAME_EVENT: Duration = Duration::from_millis(180);
const SLI_BURST_WINDOW: Duration = Duration::from_secs(4);
const SLI_BURST: usize = 2;
const SLI_BURST_SAME_EVENT: Duration = Duration::from_millis(200);
const MAX_RTT_DECREASE_GAP: f64 = 0.800;
const MAX_RTT_SLI_SAME_EVENT: f64 = 1.000;
const OWRD_FLOOR_WINDOW: Duration = Duration::from_secs(10);
const RR_LOSS_HIGH: u8 = 5;
const ACK_SAMPLE_GAP: Duration = Duration::from_millis(50);
const ACK_MIN_SAMPLES: usize = 4;
const FEEDBACK_TTL: Duration = Duration::from_secs(1);
// A probe needs renewed load and a timely ACK within four sample intervals.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
const PROBE_TTL: Duration = Duration::from_secs(1);
// After a 12.5% probe, the same traffic can fill only 71% of the new
// target. Give active traffic room to sustain the probe without raising it.
const PROBE_LOAD: f64 = 0.8;
const SUSTAIN_LOAD: f64 = 0.7;
const PROBE_GAIN: f64 = 1.125;
const FAST_RECOVERY_GAIN: f64 = 1.5;
// Use hysteresis between probing, reducing the budget and halving it.
const PROBE_QUEUE: f64 = 0.015;
const SEVERE_QUEUE: f64 = 0.040;
const BUDGET_DECREASE: f64 = 0.75;
const SEVERE_BUDGET_DECREASE: f64 = 0.5;
// Bound a single loss report's effect while waiting for the next sample.
const MIN_DELIVERED_FRACTION: f64 = 0.1;
const MIN_BUDGET_BPS: f64 = 128_000.0;
// The wire pacer keeps 5% headroom. Leave 20% of the remainder for
// packet headers and variation in encoded frame sizes.
const ENCODER_SHARE: f64 = 0.95 * 0.8;
const JITTER_WINDOW: usize = 16;
const JITTER_MULTIPLIER: f64 = 4.0;
const FALLBACK_RAMP_HOLD: Duration = Duration::from_secs(1);
/// Hold upward probing longer after actual packet loss (SLI/RR) so policed relays settle cleanly.
const LOSS_RAMP_HOLD: Duration = Duration::from_millis(2500);
/// Suppress aggressive 35%/s fast-ramp after packet loss proves RCTL BWE overestimates a policer.
const LOSS_FAST_RAMP_COOLDOWN: Duration = Duration::from_secs(15);
/// Smaller target changes are not reported, so the encoder is not reconfigured constantly.
const REPORT_STEP: f64 = 0.05;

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

    fn floor(&self) -> Option<f64> {
        (!self.samples.is_empty()).then(|| {
            self.samples
                .iter()
                .map(|&(_, d)| d)
                .fold(f64::INFINITY, f64::min)
        })
    }
}

/// Coalesces per-tile / in-flight duplicate feedback packets within `same_event` and counts
/// distinct loss/refresh events inside a sliding `window`.
#[derive(Default)]
struct BurstWindow {
    events: VecDeque<Duration>,
}

impl BurstWindow {
    fn prune(&mut self, now: Duration, window: Duration) {
        while self
            .events
            .front()
            .is_some_and(|&t| now.saturating_sub(t) > window)
        {
            self.events.pop_front();
        }
    }

    fn has_recent(&self, now: Duration, window: Duration) -> bool {
        self.events
            .back()
            .is_some_and(|&t| now.saturating_sub(t) <= window)
    }

    /// Records an event if at least `same_event` has elapsed since the previous one,
    /// returning the updated event count in `window` (or `0` when coalesced as a duplicate).
    fn record(&mut self, now: Duration, same_event: Duration, window: Duration) -> usize {
        if self
            .events
            .back()
            .is_some_and(|&t| now.saturating_sub(t) < same_event)
        {
            return 0;
        }
        self.prune(now, window);
        self.events.push_back(now);
        self.events.len()
    }

    fn retain_newest(&mut self, max_len: usize) {
        while self.events.len() > max_len {
            self.events.pop_front();
        }
    }

    fn clear(&mut self) {
        self.events.clear();
    }
}

/// Time constant for decaying measured wire transmit bitrate during idle pauses.
const TX_RATE_DECAY_TAU_SECS: f64 = 2.0;

pub struct RateController {
    cfg: RateConfig,
    target: f64,
    reported: f64,
    seen_rctl: bool,
    last_bwe_bps: u32,
    // In receiver BWE units. The wire pacer applies its own 95% headroom.
    adaptive_bwe: Option<f64>,
    receiver_constrained: bool,
    // Encoder ceiling earned by busy, timely delivery above the receiver estimate.
    probe_target: f64,
    probe_expires: Duration,
    submitted_bps: f64,
    next_probe: Duration,
    next_cut: Duration,
    fallback_max: f64,
    tx_bps: Option<f64>,
    socket_failed: bool,
    last_feedback: Option<Duration>,
    last_decrease: Option<Duration>,
    last_loss_cut: Option<Duration>,
    last_fallback_ramp: Option<Duration>,
    firs: BurstWindow,
    slis: BurstWindow,
    owrd_window: DelayWindow,
    ack_ewma: Option<f64>,
    ack_jitter: f64,
    last_ack_sample: Option<Duration>,
    ack_window: DelayWindow,
    rtt_ewma: Option<f64>,
}

impl RateController {
    pub fn new(cfg: RateConfig) -> Self {
        let start = f64::from(cfg.start_bps.clamp(cfg.min_bps, cfg.max_bps));
        Self::build(cfg, start, start)
    }

    /// Creates a session rate controller: cold sessions start conservatively at up to
    /// [`COLD_START_BPS`] and ramp quickly whenever proven headroom exceeds 2x target, while
    /// renegotiated streams within the same session resume at their last converged target
    /// (floored at [`RESUME_FLOOR_BPS`]).
    pub fn new_session(cfg: RateConfig, remembered_bps: Option<u32>) -> Self {
        let fallback_max = f64::from(cfg.start_bps.clamp(cfg.min_bps, cfg.max_bps));
        let initial = match remembered_bps {
            Some(prev) => prev.max(RESUME_FLOOR_BPS).clamp(cfg.min_bps, cfg.max_bps),
            None => cfg
                .start_bps
                .min(COLD_START_BPS)
                .clamp(cfg.min_bps, cfg.max_bps),
        };
        Self::build(cfg, f64::from(initial), fallback_max)
    }

    fn build(cfg: RateConfig, start: f64, fallback_max: f64) -> Self {
        RateController {
            cfg,
            target: start,
            reported: start,
            seen_rctl: false,
            last_bwe_bps: 0,
            adaptive_bwe: None,
            receiver_constrained: false,
            probe_target: 0.0,
            probe_expires: Duration::ZERO,
            submitted_bps: 0.0,
            next_probe: Duration::ZERO,
            next_cut: Duration::ZERO,
            fallback_max,
            tx_bps: None,
            socket_failed: false,
            last_feedback: None,
            last_decrease: None,
            last_loss_cut: None,
            last_fallback_ramp: None,
            firs: BurstWindow::default(),
            slis: BurstWindow::default(),
            owrd_window: DelayWindow::default(),
            ack_ewma: None,
            ack_jitter: 0.0,
            last_ack_sample: None,
            ack_window: DelayWindow::default(),
            rtt_ewma: None,
        }
    }

    pub fn target_bps(&self) -> u32 {
        self.reported as u32
    }

    /// Last receiver estimate, suppressed after loss. Use `pacing_feedback`
    /// for the live wire ceiling, which also accounts for backoff and probes.
    pub fn effective_bwe_bps(&self, now: Duration) -> u32 {
        if self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN) {
            0
        } else {
            self.last_bwe_bps
        }
    }

    fn loss_limited(&self, now: Duration, hold: Duration) -> bool {
        self.slis.has_recent(now, SLI_BURST_WINDOW)
            || self
                .last_loss_cut
                .is_some_and(|t| now.saturating_sub(t) < hold)
    }

    fn fresh_feedback(&self, now: Duration) -> bool {
        self.last_feedback
            .is_some_and(|t| now.saturating_sub(t) <= FEEDBACK_TTL)
    }

    // Leave room for the pacer's 95% limit and the encoder's 80% share.
    fn floor_bwe(&self) -> f64 {
        f64::from(self.cfg.min_bps) / ENCODER_SHARE
    }

    fn has_estimate(&self, now: Duration) -> bool {
        self.last_bwe_bps != 0 && self.fresh_feedback(now)
    }

    fn pacing_bwe(&self, now: Duration) -> f64 {
        // A missing receiver estimate invalidates its hint, but provides
        // no evidence that a local loss or delay limit can be lifted.
        if !self.has_estimate(now) {
            return self.adaptive_bwe.unwrap_or(0.0);
        }
        let ceiling = f64::from(self.last_bwe_bps)
            .max(self.floor_bwe())
            .max(self.probe_target / ENCODER_SHARE);
        self.adaptive_bwe.map_or(ceiling, |b| b.min(ceiling))
    }

    /// Unquantized transport target, pacing ceiling and loss/stale suppression.
    /// Unlike `target_bps()`, this is not delayed by the 5% encoder report hysteresis.
    pub fn pacing_feedback(&self, now: Duration) -> (u32, u32, bool) {
        (
            self.target as u32,
            self.pacing_bwe(now) as u32,
            self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN)
                || (self.seen_rctl && !self.fresh_feedback(now)),
        )
    }

    /// Feeds a primary-only socket submission sample and whether any send failed in the window.
    /// A window with local socket failures inhibits upward ramp until a clean sample arrives.
    pub fn on_socket_sample(&mut self, primary_bps: u32, failed: bool, dt: Duration) {
        self.submitted_bps = f64::from(primary_bps);
        self.socket_failed = failed;
        self.on_tx_sample(primary_bps, dt);
    }

    /// Feeds a wall-clock wire transmit bitrate sample over `dt` (instant upward attack,
    /// exponential `TX_RATE_DECAY_TAU_SECS` decay during idle pauses) so a static desktop
    /// cannot inflate `target_bps` in the dark without sustained wire traffic.
    /// Callers should pass successful original RTP submissions only (excluding repairs).
    pub fn on_tx_sample(&mut self, sent_bps: u32, dt: Duration) {
        let sample = f64::from(sent_bps);
        self.tx_bps = Some(match self.tx_bps {
            Some(prev) if sample >= prev => sample,
            Some(prev) => {
                let alpha = (-dt.as_secs_f64().max(0.0) / TX_RATE_DECAY_TAU_SECS).exp();
                prev * alpha + sample * (1.0 - alpha)
            }
            None => sample,
        });
    }

    /// Convenience wrapper for fixed-step tests (assumes a 250 ms sample window).
    pub fn on_tx_rate(&mut self, sent_bps: u32) {
        self.on_tx_sample(sent_bps, Duration::from_millis(250));
    }

    /// Feeds an RTCP SR/RR round-trip time sample in milliseconds so loss backoff and SLI
    /// burst deduplication scale with actual path RTT on high-latency WAN/cellular links.
    pub fn on_rtt(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let rtt = (rtt_ms / 1000.0).min(2.0);
        self.rtt_ewma = Some(match self.rtt_ewma {
            Some(prev) => prev * 0.75 + rtt * 0.25,
            None => rtt,
        });
    }

    fn min_decrease_gap(&self) -> Duration {
        let rtt_scale = if self.seen_rctl { 1.0 } else { 1.75 };
        MIN_DECREASE_GAP.max(Duration::from_secs_f64(
            (self.rtt_ewma.unwrap_or(0.0) * rtt_scale).min(MAX_RTT_DECREASE_GAP),
        ))
    }

    fn fir_same_event_gap(&self) -> Duration {
        FIR_SAME_EVENT.max(Duration::from_secs_f64(
            (self.rtt_ewma.unwrap_or(0.0) * 2.0).min(MAX_RTT_SLI_SAME_EVENT),
        ))
    }

    fn sli_same_event_gap(&self) -> Duration {
        SLI_BURST_SAME_EVENT.max(Duration::from_secs_f64(
            (self.rtt_ewma.unwrap_or(0.0) * 1.25).min(MAX_RTT_SLI_SAME_EVENT),
        ))
    }

    /// Feeds one RTCP event received at `now` (any monotonic clock). Returns the new encoder
    /// bitrate when it changed enough to be worth applying.
    pub fn on_event(&mut self, ev: &RtcpEvent, now: Duration) -> Option<u32> {
        match ev {
            RtcpEvent::RateControl { data, .. } => {
                let fb = RateFeedback::parse(data)?;
                self.on_feedback(&fb, now);
            }
            RtcpEvent::KeyframeRequest { .. } => {
                // Under RCTL, congestion is measured directly via BWE/OWRD/RR/SLI; FIR is purely
                // decoder reference recovery and must not falsely slash bitrate on clean links.
                if !self.seen_rctl {
                    self.on_keyframe_request(now);
                }
            }
            RtcpEvent::SliceLoss { .. } => {
                if self.seen_rctl {
                    self.on_sli_rctl(now);
                } else {
                    self.fallback_backoff(now);
                }
            }
            RtcpEvent::ReceiverReport { blocks, .. } | RtcpEvent::SenderReport { blocks, .. } => {
                if !blocks.is_empty() {
                    // Average fraction_lost across reported tile SSRCs so a single lost packet on
                    // an idle strip of a 4-tile stream does not masquerade as 25% link-wide loss.
                    let sum_loss: u32 = blocks.iter().map(|b| u32::from(b.fraction_lost)).sum();
                    let n = blocks.len() as u32;
                    let avg_loss = ((sum_loss + n / 2) / n) as u8;
                    if avg_loss >= RR_LOSS_HIGH {
                        // When entire frames are lost there may be no frame ACKs.
                        let delivered = 1.0 - f64::from(avg_loss) / 256.0;
                        let factor = delivered.clamp(MIN_DELIVERED_FRACTION, BUDGET_DECREASE);
                        self.cut_budget(now, factor);
                        self.loss_backoff(delivered.clamp(FIR_FACTOR, DECREASE_FACTOR), now);
                    } else if !self.seen_rctl && self.ack_queueing().is_none_or(|q| q < QUEUE_LOW) {
                        self.fallback_ramp(now);
                    }
                }
            }
            _ => return None,
        }
        self.report()
    }

    // Back off from actual load, including below the encoder quality floor.
    // Multiple ACKs and reports can describe the same queue.
    fn cut_budget(&mut self, now: Duration, factor: f64) {
        let budget = self.pacing_bwe(now);
        if budget == 0.0 || self.submitted_bps == 0.0 || now < self.next_cut {
            return;
        }
        let load = self.submitted_bps.max(f64::from(self.cfg.min_bps));
        self.probe_target = 0.0;
        let reduced = (budget.min(load) * factor).max(MIN_BUDGET_BPS);
        self.adaptive_bwe = Some(reduced.min(budget));
        self.next_cut = now + self.min_decrease_gap();
        self.next_probe = now + PROBE_INTERVAL * 2;
    }

    // Allow four times the smoothed ACK variation, keeping the delay
    // threshold between 20 and 40 ms. Discard stale jitter after a pause.
    fn jitter_margin(&self, now: Duration) -> f64 {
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

    fn try_probe(&mut self, now: Duration) {
        if self.socket_failed {
            return;
        }
        let estimated = self.has_estimate(now);
        // Renew against the earned ceiling, since RCTL may have raised the
        // encoder target since the last probe. Renewal does not delay growth.
        if estimated
            && self.probe_target > 0.0
            && self.submitted_bps >= SUSTAIN_LOAD * self.probe_target
        {
            self.probe_expires = now + PROBE_TTL;
        }
        if now < self.next_probe {
            return;
        }
        if let Some(budget) = self.adaptive_bwe {
            let recent_loss = self.loss_limited(now, LOSS_RAMP_HOLD);
            // Without an estimate, wait out the loss hold and recover only
            // in small steps on ACKs from a sender filling the budget.
            if self.submitted_bps < SUSTAIN_LOAD * budget || (!estimated && recent_loss) {
                return;
            }
            let fast = budget < self.floor_bwe() * 0.5
                && estimated
                && f64::from(self.last_bwe_bps) >= self.floor_bwe()
                && !recent_loss;
            let probe = budget * if fast { FAST_RECOVERY_GAIN } else { PROBE_GAIN };
            if probe < self.floor_bwe() {
                self.adaptive_bwe = Some(probe);
            } else {
                // Resume the normal ramp at the rate just probed.
                self.adaptive_bwe = None;
                self.target = self.target.min(probe * ENCODER_SHARE);
            }
        } else if estimated && self.can_ramp(now) && self.submitted_bps >= PROBE_LOAD * self.target
        {
            self.probe_target = (self.target * PROBE_GAIN).min(self.fallback_max);
            self.probe_expires = now + PROBE_TTL;
        } else {
            return;
        }
        self.next_probe = now + PROBE_INTERVAL;
    }

    /// Feeds one matched `DON_ACK` send-to-ack delay in milliseconds.
    pub fn on_ack_delay(&mut self, delay_ms: f64, now: Duration) -> Option<u32> {
        if !delay_ms.is_finite() || delay_ms < 0.0 {
            return None;
        }
        if self
            .last_ack_sample
            .is_some_and(|t| now.saturating_sub(t) < ACK_SAMPLE_GAP)
        {
            return None;
        }
        self.last_ack_sample = Some(now);
        let delay = delay_ms / 1000.0;
        let prior = self
            .ack_window
            .samples
            .back()
            .filter(|(at, _)| now.saturating_sub(*at) <= PROBE_INTERVAL)
            .map(|&(_, d)| d);
        let floor = self.ack_window.push_and_floor(now, delay);
        if self.seen_rctl {
            self.update_jitter(delay, prior);
            let baseline = floor + self.jitter_margin(now);
            let queue = delay - baseline;
            let sustained = queue >= QUEUE_LOW && prior.is_some_and(|d| d - baseline >= QUEUE_LOW);
            let probing = self.probe_target > f64::from(self.last_bwe_bps) * BWE_HEADROOM;
            if self.has_estimate(now) && sustained && (self.receiver_constrained || probing) {
                let factor = if queue >= SEVERE_QUEUE {
                    SEVERE_BUDGET_DECREASE
                } else {
                    BUDGET_DECREASE
                };
                self.cut_budget(now, factor);
            } else if queue < PROBE_QUEUE {
                self.try_probe(now);
            }
            return self.report();
        }
        self.ack_ewma = Some(match self.ack_ewma {
            Some(prev) => prev * 0.75 + delay * 0.25,
            None => delay,
        });
        let queueing = self.ack_queueing()?;
        if queueing > QUEUE_HIGH {
            self.fallback_backoff(now);
        } else if queueing < QUEUE_LOW {
            self.fallback_ramp(now);
        }
        self.report()
    }

    fn on_feedback(&mut self, fb: &RateFeedback, now: Duration) {
        self.seen_rctl = true;
        self.last_bwe_bps = fb.bwe_bps;
        let dt = self
            .last_feedback
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_feedback = Some(now);

        let floor = self.owrd_window.push_and_floor(now, fb.owrd);
        let queueing = (fb.owrd - floor - self.jitter_margin(now)).max(0.0);
        // A frame ACK can be sparse because we are already pacing slowly.
        // Only a rise in measured ACK delay can corroborate receiver queueing.
        self.receiver_constrained =
            queueing >= QUEUE_LOW || (fb.bwe_bps != 0 && f64::from(fb.bwe_bps) < self.floor_bwe());
        if fb.bwe_bps == 0 || self.socket_failed || now >= self.probe_expires {
            self.probe_target = 0.0;
        }

        let ceiling = if fb.bwe_bps == 0 {
            f64::from(self.cfg.max_bps)
        } else {
            (f64::from(fb.bwe_bps) * BWE_HEADROOM)
                .max(self.probe_target)
                .clamp(f64::from(self.cfg.min_bps), f64::from(self.cfg.max_bps))
        };
        let before = self.target;
        self.adjust(ceiling, fb.bwe_bps > 0, queueing, dt, now);
        tracing::debug!(
            bwe_kbps = fb.bwe_bps / 1000,
            owrd_ms = (fb.owrd * 1e3).round(),
            floor_ms = (floor * 1e3).round(),
            queueing_ms = (queueing * 1e3).round(),
            before_kbps = (before / 1e3).round(),
            target_kbps = (self.target / 1e3).round(),
            "RCTL"
        );
    }

    fn can_decrease(&self, now: Duration) -> bool {
        let gap = self.min_decrease_gap();
        self.last_decrease
            .is_none_or(|t| now.saturating_sub(t) >= gap)
    }

    fn can_ramp(&self, now: Duration) -> bool {
        !self.socket_failed
            && !self.loss_limited(now, LOSS_RAMP_HOLD)
            && self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= FALLBACK_RAMP_HOLD)
    }

    fn ramp_toward(&mut self, ceiling: f64, allow_fast: bool, dt: f64, now: Duration) {
        let ramp_cap = self.tx_bps.map_or(ceiling, |tx| {
            (tx * 2.0).max(f64::from(IDLE_RAMP_CAP_BPS)).min(ceiling)
        });
        if self.target < ramp_cap {
            let recent_loss = self
                .last_loss_cut
                .is_some_and(|t| now.saturating_sub(t) < LOSS_FAST_RAMP_COOLDOWN);
            let ramp = if allow_fast && !recent_loss && self.target < ceiling * 0.5 {
                FAST_RAMP_PER_SEC
            } else {
                RAMP_PER_SEC
            };
            self.target = (self.target * (1.0 + ramp * dt)).min(ramp_cap);
        }
    }

    fn adjust(&mut self, ceiling: f64, has_bwe: bool, queueing: f64, dt: f64, now: Duration) {
        self.slis.prune(now, SLI_BURST_WINDOW);
        if queueing > QUEUE_HIGH {
            if self.can_decrease(now) {
                self.decrease_to((self.target * DECREASE_FACTOR).min(ceiling), now);
            } else {
                // Cooldown throttles multiplicative cuts, not a newly advertised hard ceiling.
                self.target = self.target.min(ceiling);
            }
        } else {
            // Follow receiver BWE drops immediately without an extra -15% penalty or 1s ramp
            // freeze when queueing is low, avoiding sawtooth cuts on normal Wi-Fi BWE jitter.
            if ceiling < self.target {
                self.target = ceiling;
            }
            if queueing < QUEUE_LOW && self.can_ramp(now) {
                self.ramp_toward(ceiling, has_bwe, dt, now);
            }
        }
        self.clamp();
    }

    fn on_keyframe_request(&mut self, now: Duration) {
        // The receiver sends one FIR per tile and repeats every ~250 ms while waiting for an IDR.
        if self.firs.record(now, self.fir_same_event_gap(), FIR_WINDOW) >= FIR_BURST {
            self.firs.clear();
            if self.can_decrease(now) {
                self.decrease_to(self.target * FIR_FACTOR, now);
                self.clamp();
                tracing::debug!(target_kbps = (self.target / 1e3).round(), "FIR burst cut");
            }
        }
    }

    fn on_sli_rctl(&mut self, now: Duration) {
        if self
            .slis
            .record(now, self.sli_same_event_gap(), SLI_BURST_WINDOW)
            >= SLI_BURST
        {
            // Retain the newest SLI so ongoing 1/sec loss continues stepping down monotonically.
            self.slis.retain_newest(SLI_BURST - 1);
            self.cut_budget(now, BUDGET_DECREASE);
            if self.can_decrease(now) {
                self.decrease_to(self.target * FIR_FACTOR, now);
                self.last_loss_cut = Some(now);
                self.clamp();
                tracing::debug!(target_kbps = (self.target / 1e3).round(), "SLI burst cut");
            }
        }
    }

    fn ack_queueing(&self) -> Option<f64> {
        if self.ack_window.len() < ACK_MIN_SAMPLES {
            return None;
        }
        Some(self.ack_ewma? - self.ack_window.floor()?)
    }

    fn fallback_backoff(&mut self, now: Duration) {
        self.loss_backoff(DECREASE_FACTOR, now);
    }

    fn loss_backoff(&mut self, factor: f64, now: Duration) {
        if self.can_decrease(now) {
            self.decrease_to(self.target * factor, now);
            self.last_loss_cut = Some(now);
            self.clamp();
        }
    }

    fn fallback_ramp(&mut self, now: Duration) {
        self.slis.prune(now, SLI_BURST_WINDOW);
        if !self.can_ramp(now) {
            self.last_fallback_ramp = Some(now);
            return;
        }
        let dt = self
            .last_fallback_ramp
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_fallback_ramp = Some(now);
        let ceiling = self.fallback_max.min(f64::from(self.cfg.max_bps));
        let allow_fast = self.ack_queueing().is_some_and(|q| q < QUEUE_LOW);
        self.ramp_toward(ceiling, allow_fast, dt, now);
        self.clamp();
    }

    fn decrease_to(&mut self, bps: f64, now: Duration) {
        if bps < self.target {
            self.target = bps;
            self.last_decrease = Some(now);
        }
    }

    fn clamp(&mut self) {
        self.target = self
            .target
            .clamp(f64::from(self.cfg.min_bps), f64::from(self.cfg.max_bps));
    }

    fn report(&mut self) -> Option<u32> {
        // Reserve 20% of the paced wire budget for headers and frame-size variation.
        let target = self
            .adaptive_bwe
            .map_or(self.target, |b| self.target.min(b * ENCODER_SHARE));
        let at_bound = (target == f64::from(self.cfg.min_bps)
            || target == f64::from(self.cfg.max_bps))
            && (target as u32) != (self.reported as u32);
        if (target - self.reported).abs() >= self.reported * REPORT_STEP || at_bound {
            self.reported = target;
            Some(self.reported as u32)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hp::rtcp::parse;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Every 40th RCTL from an unconstrained 20 s run (~5.5 Mbit/s stream).
    const FREE: &[(u64, &str)] = &[
        (
            111,
            "80cc000723d17ae65243544c850000040009000000000006931600030046ea60",
        ),
        (
            2157,
            "80cc000723d17ae65243544c8500000400c90000000000069b4500120529ea60",
        ),
        (
            4212,
            "80cc000723d17ae65243544c85000004018900000000000aa37e00140a73ea60",
        ),
        (
            6313,
            "80cc000723d17ae65243544c85000004024e000000000009abe400120fe8ea61",
        ),
        (
            8305,
            "80cc000723d17ae65243544c85000004030a000000000001b3dc00130532ea60",
        ),
        (
            10308,
            "80cc000723d17ae65243544c8500000403c5000000000004bbe000140a02ea60",
        ),
        (
            12358,
            "80cc000723d17ae65243544c850000040485000000000006c413000f0ee4abc0",
        ),
        (
            14404,
            "80cc000723d17ae65243544c850000040544000000000012cc42001103c4abc0",
        ),
        (
            16454,
            "80cc000723d17ae65243544c850000040606000000000002d47600100933abc0",
        ),
        (
            18454,
            "80cc000723d17ae65243544c8500000406c1000000000001dc7500110e6babc0",
        ),
    ];

    /// Every 40th RCTL with the sender capped at 3 Mbit/s (queue builds, BWE ~3.07 Mbit/s).
    const CAPPED: &[(u64, &str)] = &[
        (
            150,
            "80cc00071a1f48d55243544c85000004000600000000000cf98a001400320c00",
        ),
        (
            2197,
            "80cc00071a1f48d55243544c85000004007500000000001501b9188a02fc0c01",
        ),
        (
            4245,
            "80cc00071a1f48d55243544c8500000400df00000000001809eb34a305bb0c09",
        ),
        (
            6242,
            "80cc00071a1f48d55243544c85000004014000000000001411e852b8086a0c10",
        ),
        (
            8250,
            "80cc00071a1f48d55243544c8500000401a200000000000019f071ad0b1c0c21",
        ),
        (
            10247,
            "80cc00071a1f48d55243544c85000004020500000000000b21ed8edc0dd70c39",
        ),
    ];

    fn run(seq: &[(u64, &str)], rc: &mut RateController) -> Vec<u32> {
        let mut changes = Vec::new();
        for &(ms, pkt) in seq {
            for ev in parse(&hex(pkt)).unwrap() {
                // Recorded every ~2 s; replay each sample 40 times at 50 ms like the receiver.
                for k in 0..40 {
                    let now = Duration::from_millis(ms + k * 50);
                    changes.extend(rc.on_event(&ev, now));
                }
            }
        }
        changes
    }

    #[test]
    fn parse_rctl() {
        let ev = parse(&hex(CAPPED[2].1)).unwrap();
        let RtcpEvent::RateControl { data, .. } = &ev[0] else {
            panic!("{ev:?}")
        };
        let fb = RateFeedback::parse(data).unwrap();
        assert_eq!(fb.bwe_bps, 3_081_000);
        assert_eq!(fb.echo_ts, 0xdf);
        assert!((fb.owrd - f64::from(0x34a3u16) / 8192.0).abs() < 1e-9);
        assert_eq!((fb.bursty_loss, fb.rx_packets), (0, 0x5bb));
        assert!(RateFeedback::parse(&data[..19]).is_none());
    }

    #[test]
    fn ramps_up_when_unconstrained_and_follows_bwe() {
        let mut rc = RateController::new(RateConfig::default());
        let changes = run(&FREE[..6], &mut rc);
        assert!(changes.windows(2).all(|w| w[1] > w[0]), "{changes:?}");
        let peak = rc.target_bps();
        assert!(peak > 30_000_000 && peak <= 54_000_000, "{peak}");
        run(&FREE[6..], &mut rc);
        assert!(
            rc.target_bps() <= 44_000_000 * 9 / 10 + 1,
            "follows BWE drop to 44 Mbit/s"
        );
    }

    #[test]
    fn receiver_headroom_precedes_the_server_cap() {
        let cap = 8_000_000;
        let mut rc = RateController::new(RateConfig {
            min_bps: 1_000_000,
            start_bps: cap,
            max_bps: cap,
        });
        let ev = parse(&hex(CAPPED[2].1)).unwrap();
        let RtcpEvent::RateControl { data, .. } = &ev[0] else {
            unreachable!()
        };
        let mut fb = RateFeedback::parse(data).unwrap();
        for (bps, expected) in [(0, cap), (4_336_000, 3_902_400), (10_352_000, cap)] {
            fb.bwe_bps = bps;
            for _ in 0..200 {
                let now = rc.last_feedback.unwrap_or_default() + Duration::from_millis(100);
                rc.on_feedback(&fb, now);
                rc.report();
            }
            assert_eq!(rc.target_bps(), expected);
        }
    }

    #[test]
    fn backs_off_to_capacity() {
        let mut rc = RateController::new(RateConfig::default());
        let first = run(&CAPPED[..1], &mut rc);
        assert!(first[0] <= 3_000_000, "{first:?}");
        run(&CAPPED[1..], &mut rc);
        assert!(
            rc.target_bps() < 1_100_000,
            "the emulated link queue never drains, so OWRD keeps pushing towards the floor"
        );
    }

    #[test]
    fn zero_bwe_is_no_estimate() {
        let mut rc = RateController::new(RateConfig::default());
        let fb = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.0,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 0,
        };
        for ms in (0..3000).step_by(50) {
            rc.on_feedback(&fb, Duration::from_millis(ms));
        }
        assert!(rc.target_bps() >= 20_000_000, "{}", rc.target_bps());
    }

    #[test]
    fn fir_burst_backs_off() {
        let mut rc = RateController::new(RateConfig::default());
        let fir = RtcpEvent::KeyframeRequest { ssrc: 1 };
        for ms in [0, 1, 2, 3] {
            assert_eq!(
                rc.on_event(&fir, Duration::from_millis(ms)),
                None,
                "one FIR per tile is one event"
            );
        }
        assert_eq!(rc.on_event(&fir, Duration::from_millis(500)), None);
        assert_eq!(
            rc.on_event(&fir, Duration::from_millis(900)),
            Some(14_000_000)
        );
        assert_eq!(rc.on_event(&fir, Duration::from_millis(5000)), None);
    }

    #[test]
    fn rate_config_low_bandwidth_and_with_cap() {
        let low = RateConfig::low_bandwidth();
        assert_eq!((low.min_bps, low.start_bps, low.max_bps), (1_000_000, 6_000_000, 20_000_000));

        let uncapped = RateConfig::default().with_cap(None);
        assert_eq!(
            (uncapped.min_bps, uncapped.start_bps, uncapped.max_bps),
            (1_000_000, 20_000_000, 60_000_000)
        );

        let below_min = RateConfig::default().with_cap(Some(500_000));
        assert_eq!((below_min.min_bps, below_min.start_bps, below_min.max_bps), (500_000, 500_000, 500_000));

        let below_start = RateConfig::default().with_cap(Some(8_000_000));
        assert_eq!((below_start.min_bps, below_start.start_bps, below_start.max_bps), (1_000_000, 8_000_000, 8_000_000));

        let mid = RateConfig::default().with_cap(Some(35_000_000));
        assert_eq!((mid.min_bps, mid.start_bps, mid.max_bps), (1_000_000, 20_000_000, 35_000_000));

        let above_max = RateConfig::default().with_cap(Some(100_000_000));
        assert_eq!((above_max.min_bps, above_max.start_bps, above_max.max_bps), (1_000_000, 20_000_000, 60_000_000));
    }

    #[test]
    fn queue_high_50ms_backs_off_for_rctl() {
        let mut rc = RateController::new(RateConfig::default());
        let base = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.010,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 30_000_000,
        };
        assert_eq!(rc.target_bps(), 20_000_000);
        rc.on_feedback(&base, Duration::from_millis(0));
        assert_eq!(rc.report(), None);

        // 55 ms above floor (> 50 ms QUEUE_HIGH) backs off without waiting for 100 ms.
        let queued = RateFeedback {
            owrd: 0.065,
            ..base
        };
        rc.on_feedback(&queued, Duration::from_millis(500));
        assert_eq!(rc.report(), Some(17_000_000));
    }

    #[test]
    fn non_rctl_sli_and_rr_loss_back_off_and_recover_to_start() {
        let mut rc = RateController::new(RateConfig::default());
        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        assert_eq!(
            rc.on_event(&sli, Duration::from_millis(100)),
            Some(17_000_000)
        );
        // Backoff is rate-limited to MIN_DECREASE_GAP (300 ms).
        assert_eq!(rc.on_event(&sli, Duration::from_millis(200)), None);

        let lossy_rr = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                ssrc: 2,
                fraction_lost: 5,
                ..Default::default()
            }],
        };
        assert_eq!(
            rc.on_event(&lossy_rr, Duration::from_millis(500)),
            Some(14_450_000)
        );

        let clean_rr = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                ssrc: 2,
                fraction_lost: 0,
                ..Default::default()
            }],
        };
        // Hold off for FALLBACK_RAMP_HOLD, then ramp gently back up toward fallback_max (20 Mbps).
        let mut t = 1_600;
        let mut ramped = false;
        while t <= 8_000 {
            if let Some(new_bps) = rc.on_event(&clean_rr, Duration::from_millis(t)) {
                assert!(new_bps > 14_450_000);
                ramped = true;
            }
            t += 1_000;
        }
        assert!(ramped);
        assert!(rc.target_bps() <= 20_000_000);
    }

    #[test]
    fn non_rctl_ack_delay_ignores_single_spike_and_backs_off_on_sustained_queue() {
        let mut rc = RateController::new(RateConfig::default());
        for i in 0..4 {
            assert_eq!(rc.on_ack_delay(5.0, Duration::from_millis(i * 50)), None);
        }
        // Single 150 ms spike raises EWMA to ~41 ms (below 50 ms QUEUE_HIGH) -> no cut.
        assert_eq!(rc.on_ack_delay(150.0, Duration::from_millis(200)), None);

        // Sustained 120 ms queue pushes EWMA well past baseline + 50 ms -> back off.
        let mut cut = None;
        for i in 5..12 {
            if let Some(bps) = rc.on_ack_delay(120.0, Duration::from_millis(i * 50)) {
                cut = Some(bps);
                break;
            }
        }
        assert_eq!(cut, Some(17_000_000));
    }

    #[test]
    fn rctl_takes_precedence_over_fallback_signals() {
        let mut rc = RateController::new(RateConfig::default());
        let rctl = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.010,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 30_000_000,
        };
        rc.on_feedback(&rctl, Duration::from_millis(100));

        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        // A single isolated SLI does not override RCTL.
        assert_eq!(rc.on_event(&sli, Duration::from_millis(500)), None);
        assert_eq!(rc.on_ack_delay(200.0, Duration::from_millis(600)), None);
        assert_eq!(rc.target_bps(), 20_000_000);

        // Sustained SLI bursts still back off even when RCTL reports high BWE / low OWRD.
        assert_eq!(
            rc.on_event(&sli, Duration::from_millis(1600)),
            Some(14_000_000)
        );

        // High ReceiverReport packet loss also backs off under RCTL, scaled by loss severity.
        let heavy_loss_rr = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                ssrc: 2,
                fraction_lost: 64, // 25% loss -> 0.75x
                ..Default::default()
            }],
        };
        assert_eq!(
            rc.on_event(&heavy_loss_rr, Duration::from_millis(2200)),
            Some(10_500_000)
        );
    }

    #[test]
    fn high_rtt_coalesces_single_drop_trailing_slis_and_paces_decreases() {
        let mut rc = RateController::new(RateConfig::default());
        rc.on_rtt(280.0); // 1.25 * 280 ms = 350 ms same-event SLI window
        let rctl = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.010,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 30_000_000,
        };
        rc.on_feedback(&rctl, Duration::from_millis(100));

        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        assert_eq!(rc.on_event(&sli, Duration::from_millis(200)), None);
        // Trailing SLI 260 ms later (< 350 ms recovery RTT) is the same in-flight drop.
        assert_eq!(rc.on_event(&sli, Duration::from_millis(460)), None);
        // Genuine second drop after recovery (> 350 ms later) triggers SLI burst cut.
        assert_eq!(
            rc.on_event(&sli, Duration::from_millis(600)),
            Some(14_000_000)
        );
    }

    #[test]
    fn session_slow_start_probes_fast_once_bwe_arrives_and_renegotiation_preserves_target() {
        let cfg = RateConfig::default();
        let mut cold = RateController::new_session(cfg, None);
        assert_eq!(cold.target_bps(), COLD_START_BPS);

        // Before BWE arrives (bwe_bps == 0), slow-start does not sprint past 8 Mbps.
        let warmup = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.005,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 0,
        };
        for ms in (0..=1000).step_by(50) {
            cold.on_feedback(&warmup, Duration::from_millis(ms));
            cold.report();
        }
        assert!(cold.target_bps() < 9_000_000, "{}", cold.target_bps());

        // Once high BWE arrives with low queueing, slow-start reaches >25 Mbps within ~3.5 s.
        let fast_lan = RateFeedback {
            bwe_bps: 60_000_000,
            ..warmup
        };
        for ms in (1050..=4500).step_by(50) {
            cold.on_feedback(&fast_lan, Duration::from_millis(ms));
            cold.report();
        }
        assert!(cold.target_bps() > 25_000_000, "{}", cold.target_bps());

        // Renegotiation preserves converged rate, floors 1 Mbps crash to RESUME_FLOOR_BPS,
        // and still allows non-RCTL fallback ramp back up toward 20 Mbps.
        let resumed_mid = RateController::new_session(cfg, Some(6_500_000));
        assert_eq!(resumed_mid.target_bps(), 6_500_000);

        let mut resumed_floor = RateController::new_session(cfg, Some(1_000_000));
        assert_eq!(resumed_floor.target_bps(), RESUME_FLOOR_BPS);
        let clean_rr = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                ssrc: 2,
                fraction_lost: 0,
                ..Default::default()
            }],
        };
        for sec in 1..=30 {
            resumed_floor.on_event(&clean_rr, Duration::from_secs(sec));
        }
        assert!(resumed_floor.target_bps() > 10_000_000);
    }

    #[test]
    fn four_tile_compound_rr_and_fir_do_not_double_cut_and_minor_wireless_loss_still_ramps() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_rtt(140.0);
        // 4-tile RR where only one idle tile had a small loss spike (12/256), others 0 -> avg 3 < 5:
        // must not cut bitrate and still permits fallback ramp once hold expires.
        let one_tile_blip = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![
                crate::hp::rtcp::ReportBlock {
                    ssrc: 10,
                    fraction_lost: 12,
                    ..Default::default()
                },
                crate::hp::rtcp::ReportBlock {
                    ssrc: 11,
                    fraction_lost: 0,
                    ..Default::default()
                },
                crate::hp::rtcp::ReportBlock {
                    ssrc: 12,
                    fraction_lost: 0,
                    ..Default::default()
                },
                crate::hp::rtcp::ReportBlock {
                    ssrc: 13,
                    fraction_lost: 0,
                    ..Default::default()
                },
            ],
        };
        assert_eq!(rc.on_event(&one_tile_blip, Duration::from_millis(100)), None);

        // Compound [heavy RR, FIR] in the same packet (and 250 ms waiting repeats) cuts only once.
        let heavy_rr = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![
                crate::hp::rtcp::ReportBlock {
                    ssrc: 10,
                    fraction_lost: 56,
                    ..Default::default()
                };
                4
            ],
        };
        let fir = RtcpEvent::KeyframeRequest { ssrc: 1 };
        rc.on_event(&fir, Duration::from_millis(200));
        rc.on_event(&fir, Duration::from_millis(600));
        let cut = rc.on_event(&heavy_rr, Duration::from_millis(1000)).unwrap();
        assert_eq!(cut, 6_250_000);
        assert_eq!(
            rc.on_event(&fir, Duration::from_millis(1000)),
            None,
            "compound [RR, FIR] must not double-slash bitrate in the same RTT"
        );
    }

    #[test]
    fn rctl_ignores_fir_cuts_caps_idle_ramp_and_recovers_fast_after_spike() {
        let retina_cfg = RateConfig::default().with_pixels(3148 * 2040);
        assert_eq!(retina_cfg.min_bps, 2_568_768);
        assert_eq!(retina_cfg.with_cap(Some(1_500_000)).min_bps, 1_500_000);

        let mut rc = RateController::new_session(retina_cfg, None);
        rc.on_tx_rate(200_000); // static desktop (~200 kbps wire traffic)
        let rctl = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.004,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 60_000_000,
        };
        for ms in (0..=4000).step_by(50) {
            rc.on_feedback(&rctl, Duration::from_millis(ms));
            rc.report();
        }
        // Idle desktop parks at IDLE_RAMP_CAP_BPS (8 Mbps) instead of inflating to 54 Mbps.
        let parked = rc.target_bps();
        assert_eq!(parked, IDLE_RAMP_CAP_BPS);

        // FIR bursts under RCTL never cut bitrate when BWE/OWRD are clean.
        let fir = RtcpEvent::KeyframeRequest { ssrc: 1 };
        for ms in [4100, 4500, 4900, 5300] {
            assert_eq!(rc.on_event(&fir, Duration::from_millis(ms)), None);
        }
        assert_eq!(rc.target_bps(), parked);

        // Ongoing 1/sec SLI loss under optimistic 60 Mbps RCTL steps bitrate DOWN monotonically
        // instead of ramping upward between SLI cuts.
        rc.on_tx_rate(15_000_000);
        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        let mut t_ms = 5500;
        rc.on_event(&sli, Duration::from_millis(t_ms));
        for _ in 0..20 {
            t_ms += 50;
            rc.on_feedback(&rctl, Duration::from_millis(t_ms));
        }
        assert_eq!(
            rc.target_bps(),
            parked,
            "pending SLI must pause upward ramping"
        );
        let cut1 = rc.on_event(&sli, Duration::from_millis(t_ms)).unwrap();
        assert_eq!(cut1, 5_600_000);
        for _ in 0..22 {
            t_ms += 50;
            rc.on_feedback(&rctl, Duration::from_millis(t_ms));
        }
        let cut2 = rc.on_event(&sli, Duration::from_millis(t_ms)).unwrap();
        assert!((3_919_999..=3_920_000).contains(&cut2), "{cut2}");

        // Pure OWRD congestion cut (no packet loss) still recovers past 18 Mbps in ~6.5 s.
        let mut rc_owrd = RateController::new_session(retina_cfg, Some(12_000_000));
        rc_owrd.on_tx_rate(15_000_000);
        rc_owrd.on_feedback(
            &RateFeedback {
                bwe_bps: 3_300_000,
                owrd: 0.120,
                ..rctl
            },
            Duration::from_millis(6000),
        );
        rc_owrd.report();
        assert!(rc_owrd.target_bps() <= 3_000_000);

        for ms in (6050..=12_500).step_by(50) {
            rc_owrd.on_feedback(
                &RateFeedback {
                    bwe_bps: 45_000_000,
                    owrd: 0.004,
                    ..rctl
                },
                Duration::from_millis(ms),
            );
            rc_owrd.report();
        }
        assert!(rc_owrd.target_bps() > 18_000_000, "{}", rc_owrd.target_bps());
    }

    #[test]
    fn bwe_jitter_clamping_loss_validated_bwe_wall_clock_tx_decay_and_min_snap() {
        let cfg = RateConfig {
            min_bps: 2_000_000,
            start_bps: 18_000_000,
            max_bps: 40_000_000,
        };
        let mut rc = RateController::new(cfg);
        let base_rctl = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.004,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 20_000_000,
        };

        // 1. Minor Wi-Fi BWE dip (20 -> 19.5 Mbps => ceiling 17.55 Mbps < 18 Mbps) with low OWRD
        // clamps internal target directly to ceiling without a -15% slash, NVENC reconfigure spam,
        // or 1s ramp freeze.
        rc.on_feedback(&base_rctl, Duration::from_millis(0));
        rc.on_feedback(
            &RateFeedback {
                bwe_bps: 19_500_000,
                ..base_rctl
            },
            Duration::from_millis(50),
        );
        assert_eq!(rc.target as u32, 17_550_000);
        assert_eq!(rc.report(), None);

        // A >=5% low-OWRD BWE dip (20 -> 18 Mbps => ceiling 16.2 Mbps) reports 16.2 Mbps directly
        // (not 18 * 0.85 = 15.3 Mbps) and ramps right back up 50 ms later without a 1s lockout.
        rc.on_feedback(
            &RateFeedback {
                bwe_bps: 18_000_000,
                ..base_rctl
            },
            Duration::from_millis(100),
        );
        assert_eq!(rc.report(), Some(16_200_000));
        rc.on_feedback(
            &RateFeedback {
                bwe_bps: 30_000_000,
                ..base_rctl
            },
            Duration::from_millis(150),
        );
        assert!(rc.target as u32 > 16_200_000);

        // Even 50 ms after a real OWRD congestion cut (< 300 ms min_decrease_gap), a sudden
        // BWE ceiling drop is still respected immediately.
        rc.on_feedback(
            &RateFeedback {
                bwe_bps: 20_000_000,
                owrd: 0.080,
                ..base_rctl
            },
            Duration::from_millis(200),
        );
        assert!(rc.report().unwrap() < 16_000_000);
        rc.on_feedback(
            &RateFeedback {
                bwe_bps: 5_000_000,
                owrd: 0.004,
                ..base_rctl
            },
            Duration::from_millis(250),
        );
        assert_eq!(rc.report(), Some(4_500_000));

        // 2. effective_bwe_bps suppresses optimistic RCTL BWE on SLI / loss and restores after 15s.
        assert_eq!(rc.effective_bwe_bps(Duration::from_millis(250)), 5_000_000);
        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        rc.on_event(&sli, Duration::from_millis(300));
        assert_eq!(
            rc.effective_bwe_bps(Duration::from_millis(350)),
            0,
            "pending SLI suppresses unvalidated RCTL BWE"
        );
        rc.on_event(&sli, Duration::from_millis(1500));
        assert_eq!(
            rc.effective_bwe_bps(Duration::from_millis(10_000)),
            0,
            "recent loss cut keeps effective BWE suppressed during cooldown"
        );
        assert_eq!(
            rc.effective_bwe_bps(Duration::from_millis(17_000)),
            5_000_000
        );

        // 3. Wall-clock wire-rate decay is invariant to polling frequency and decays when idle (0 bps).
        let mut rc_fast_poll = RateController::new(cfg);
        let mut rc_slow_poll = RateController::new(cfg);
        rc_fast_poll.on_tx_sample(20_000_000, Duration::from_millis(250));
        rc_slow_poll.on_tx_sample(20_000_000, Duration::from_millis(250));
        for _ in 0..400 {
            rc_fast_poll.on_tx_sample(0, Duration::from_millis(5));
        }
        for _ in 0..8 {
            rc_slow_poll.on_tx_sample(0, Duration::from_millis(250));
        }
        let decayed_fast = rc_fast_poll.tx_bps.unwrap();
        let decayed_slow = rc_slow_poll.tx_bps.unwrap();
        assert!((decayed_fast - decayed_slow).abs() < 1.0);
        // After 1 tau (2.0 s) of silence, 20 Mbps decays to 20 Mbps / e (~7.357 Mbps).
        assert!((decayed_slow - 20_000_000.0 * (-1.0f64).exp()).abs() < 1_000.0);

        // 4. report() snaps cleanly to min_bps even when the remaining delta is < 5%.
        let mut rc_floor = RateController::new(RateConfig {
            min_bps: 2_000_000,
            start_bps: 2_050_000,
            max_bps: 10_000_000,
        });
        rc_floor.on_feedback(
            &RateFeedback {
                bwe_bps: 2_000_000,
                ..base_rctl
            },
            Duration::from_millis(50),
        );
        assert_eq!(rc_floor.report(), Some(2_000_000));
    }

    #[test]
    fn high_queue_bwe_drop_during_cooldown_and_stale_pacing_feedback() {
        let mut rc = RateController::new(RateConfig {
            min_bps: 1_000_000,
            start_bps: 20_000_000,
            max_bps: 60_000_000,
        });
        let fb = RateFeedback {
            loss_raw: 0,
            echo_ts: 0,
            ms_since_last_rx: 0,
            rx_time_1024: 0,
            owrd: 0.004,
            bursty_loss: 0,
            rx_packets: 0,
            bwe_bps: 30_000_000,
        };
        rc.on_feedback(&fb, Duration::ZERO);
        rc.on_feedback(
            &RateFeedback { owrd: 0.100, ..fb },
            Duration::from_millis(100),
        );
        assert_eq!(rc.report(), Some(17_000_000));
        rc.on_feedback(
            &RateFeedback {
                owrd: 0.100,
                bwe_bps: 5_000_000,
                ..fb
            },
            Duration::from_millis(150),
        );
        assert_eq!(rc.report(), Some(4_500_000));
        assert_eq!(
            rc.pacing_feedback(Duration::from_millis(150)),
            (4_500_000, 5_000_000, false)
        );
        assert_eq!(
            rc.pacing_feedback(Duration::from_millis(1151)),
            (4_500_000, 0, true)
        );
    }

    fn rctl(bwe_kbps: u16, delay_ms: u16) -> RtcpEvent {
        let mut data = vec![0; 20];
        data[0] = 0x85;
        data[3] = 4;
        let ticks = (u32::from(delay_ms) * 8192 / 1000) as u16;
        data[14..16].copy_from_slice(&ticks.to_be_bytes());
        data[18..].copy_from_slice(&bwe_kbps.to_be_bytes());
        RtcpEvent::RateControl {
            ssrc: 1,
            subtype: 0,
            data,
        }
    }

    #[test]
    fn jitter_margin_is_bounded_and_expires_during_idle() {
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), None);
        let ms = Duration::from_millis;
        let report = rctl(1200, 0);
        for i in 0..40 {
            let now = ms(i * 50);
            rc.on_event(&report, now);
            let delta = if i < 20 { 1.0 } else { 45.0 };
            rc.on_ack_delay(if i % 2 == 0 { 70.0 } else { 70.0 + delta }, now);
            if i < 20 {
                assert_eq!(rc.jitter_margin(now), 0.0);
            }
        }
        assert_eq!(rc.jitter_margin(ms(1950)), QUEUE_LOW);
        assert_eq!(rc.jitter_margin(ms(2250)), 0.0);
        rc.on_event(&report, ms(2250));
        rc.on_ack_delay(70.0, ms(2250));
        assert_eq!(rc.jitter_margin(ms(2250)), 0.0);
        rc.on_socket_sample(1_000_000, false, PROBE_INTERVAL);
        rc.on_ack_delay(95.0, ms(2300));
        rc.on_ack_delay(95.0, ms(2350));
        assert!(rc.target_bps() < 1_000_000);
    }

    #[test]
    fn cellular_jitter_allows_probing_but_a_sustained_queue_still_cuts() {
        let cfg = RateConfig::low_bandwidth();
        let mut rc = RateController::new_session(cfg, None);
        let ms = Duration::from_millis;
        let report = rctl(1200, 0);
        for i in 0..=200 {
            let now = ms(i * 50);
            if i % 5 == 0 {
                rc.on_socket_sample(rc.target_bps(), false, PROBE_INTERVAL);
            }
            rc.on_event(&report, now);
            // Ordinary ACK variation with pairs above the fixed 20 ms threshold.
            let delay = [70.0, 88.0, 96.0, 97.0, 80.0][i as usize % 5];
            rc.on_ack_delay(delay, now);
        }
        assert!(rc.target_bps() > 2_000_000, "{}", rc.target_bps());
        let before = rc.target_bps();
        rc.on_ack_delay(135.0, ms(10_050));
        rc.on_ack_delay(140.0, ms(10_100));
        assert!(rc.target_bps() < before);
    }

    #[test]
    fn cellular_ack_spikes_do_not_compound_when_reports_are_low() {
        let cfg = RateConfig::low_bandwidth();
        let mut rc = RateController::new_session(cfg, None);
        let ms = Duration::from_millis;
        rc.on_rtt(30.0);
        rc.on_event(&rctl(2193, 0), ms(0));
        rc.on_ack_delay(28.0, ms(0));
        for t in (50..=10_000).step_by(50) {
            rc.on_event(&rctl(712, 164), ms(t));
            if t % 250 == 0 {
                rc.on_socket_sample(rc.target_bps(), false, PROBE_INTERVAL);
            }
            let delay = if t % 500 == 0 { 148.0 } else { 35.0 };
            rc.on_ack_delay(delay, ms(t));
            assert!(rc.target_bps() >= cfg.min_bps, "cut on jitter at {t} ms");
        }
        // Delayed ACKs separated by a pause are independent samples.
        rc.on_event(&rctl(712, 164), ms(10_500));
        rc.on_ack_delay(100.0, ms(10_500));
        assert!(rc.target_bps() >= cfg.min_bps);
        rc.on_ack_delay(100.0, ms(10_600));
        assert!(rc.target_bps() < cfg.min_bps);
    }

    #[test]
    fn cellular_recovery_needs_delivery_before_using_a_higher_estimate() {
        let cfg = RateConfig::low_bandwidth();
        let mut rc = RateController::new_session(cfg, None);
        let ms = Duration::from_millis;
        rc.on_rtt(30.0);
        rc.on_event(&rctl(712, 0), ms(0));
        rc.on_ack_delay(28.0, ms(0));
        rc.on_socket_sample(1_000_000, false, PROBE_INTERVAL);
        for t in (100..=1000).step_by(100) {
            rc.on_event(&rctl(120, 220), ms(t));
            rc.on_ack_delay(100.0, ms(t));
        }
        let low = rc.target_bps();
        assert!(low < 150_000);
        for t in (1100..=2000).step_by(100) {
            rc.on_event(&rctl(30_088, 240), ms(t));
        }
        assert_eq!(rc.target_bps(), low);
        // A high estimate alone cannot clear backoff. Once the sender fills
        // the budget and timely ACKs resume, recover in bounded steps.
        for t in (2100..=5100).step_by(100) {
            rc.on_event(&rctl(30_088, 240), ms(t));
            let budget = rc.pacing_feedback(ms(t)).1;
            rc.on_socket_sample(budget * 9 / 10, false, PROBE_INTERVAL);
            let before = rc.target_bps();
            rc.on_ack_delay(35.0, ms(t));
            assert!(rc.target_bps() <= before * 3 / 2 + 1);
        }
        assert!(rc.target_bps() >= cfg.min_bps);
    }

    #[test]
    fn busy_sender_can_probe_past_a_stuck_receiver_estimate() {
        let cfg = RateConfig::default()
            .with_pixels(2752 * 2064)
            .with_cap(Some(8_000_000));
        let mut rc = RateController::new_session(cfg, None);
        let ms = Duration::from_millis;
        let low = rctl(2745, 0);
        rc.on_event(&low, ms(0));
        let initial = rc.target_bps();
        assert_eq!(initial, 2_470_500);
        for t in (50..=20_000).step_by(50) {
            if t % 250 == 0 {
                rc.on_socket_sample(rc.target_bps(), false, PROBE_INTERVAL);
            }
            rc.on_event(&low, ms(t));
            rc.on_ack_delay(10.0, ms(t));
            assert!(rc.target_bps() <= cfg.max_bps);
        }
        assert_eq!(rc.target_bps(), cfg.max_bps);
        assert!(rc.pacing_feedback(ms(20_000)).1 > cfg.max_bps);

        // A growing ACK delay during a probe must still force backoff.
        rc.on_ack_delay(60.0, ms(20_050));
        assert_eq!(rc.target_bps(), cfg.max_bps);
        rc.on_ack_delay(60.0, ms(20_100));
        assert!(rc.target_bps() < cfg.max_bps / 2);
        assert!(rc.pacing_feedback(ms(20_100)).1 < cfg.max_bps);
    }

    #[test]
    fn missing_estimate_preserves_loss_limits_until_delivery_recovers() {
        let ms = Duration::from_millis;
        let loss = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                fraction_lost: 224,
                ..Default::default()
            }],
        };
        for zero_report in [false, true] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
            rc.on_event(&rctl(20_000, 0), ms(0));
            rc.on_ack_delay(10.0, ms(0));
            rc.on_event(&loss, ms(100));
            let cut = rc.target_bps();
            let budget = rc.pacing_feedback(ms(100)).1;
            assert_eq!((cut, budget), (760_000, 1_000_000));
            if zero_report {
                rc.on_event(&rctl(0, 0), ms(150));
                assert_eq!(rc.target_bps(), cut);
                assert_eq!(rc.pacing_feedback(ms(150)).1, budget);
            }
            // Check the pacer even before the next ACK reaches the encoder.
            assert_eq!(rc.pacing_feedback(ms(1001)).1, budget);
            rc.on_socket_sample(800_000, false, PROBE_INTERVAL);
            rc.on_ack_delay(10.0, ms(1100));
            assert_eq!(rc.target_bps(), cut);
            // Fresh delivery can still unwind the limit if RCTL stays absent.
            rc.on_ack_delay(10.0, ms(3000));
            assert!(rc.target_bps() > cut && rc.target_bps() < 1_000_000);
            rc.on_event(&rctl(20_000, 0), ms(3050));
            assert!(rc.target_bps() < 1_000_000);
        }
    }

    #[test]
    fn idle_acks_do_not_renew_a_busy_probe() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let ms = Duration::from_millis;
        // Eight Mbps of video plus overhead should sustain its probe
        // even when the receiver starts reporting only three Mbps.
        for t in (0..=8000).step_by(250) {
            rc.on_socket_sample(8_500_000, false, PROBE_INTERVAL);
            rc.on_event(&rctl(if t <= 5000 { 20_000 } else { 3000 }, 0), ms(t));
            rc.on_ack_delay(10.0, ms(t));
            if t > 5000 {
                assert!(rc.target_bps() > 8_000_000);
            }
        }
        for t in (8250..=10_000).step_by(250) {
            rc.on_socket_sample(100_000, false, PROBE_INTERVAL);
            rc.on_event(&rctl(3000, 0), ms(t));
            rc.on_ack_delay(10.0, ms(t));
        }
        assert_eq!(rc.target_bps(), 2_700_000);
        assert_eq!(rc.pacing_feedback(ms(10_000)).1, 3_000_000);
    }

    #[test]
    fn idle_failed_and_unacknowledged_sends_cannot_sustain_a_probe() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let ms = Duration::from_millis;
        let low = rctl(2745, 0);
        rc.on_event(&low, ms(0));
        let initial = rc.target_bps();
        for t in (250..=5000).step_by(250) {
            let failed = t > 2500;
            let submitted = if failed { initial } else { 100_000 };
            rc.on_socket_sample(submitted, failed, PROBE_INTERVAL);
            rc.on_event(&low, ms(t));
            rc.on_ack_delay(10.0, ms(t));
            assert_eq!(rc.target_bps(), initial);
        }

        rc.on_socket_sample(initial, false, PROBE_INTERVAL);
        for t in (5250..=7000).step_by(250) {
            rc.on_event(&low, ms(t));
            rc.on_ack_delay(10.0, ms(t));
        }
        assert!(rc.target_bps() > initial);
        for t in (7250..=8500).step_by(250) {
            rc.on_event(&low, ms(t));
        }
        assert_eq!(rc.target_bps(), initial);
        assert_eq!(rc.pacing_feedback(ms(8500)).1, 2_745_000);
    }

    #[test]
    fn sparse_frame_acks_and_receiver_delay_cannot_starve_the_sender() {
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let ms = Duration::from_millis;
        for gap in [150, 500, 2000] {
            let mut rc = RateController::new_session(cfg, Some(9_600_000));
            rc.on_rtt(1.6);
            rc.on_socket_sample(1_800_000, false, PROBE_INTERVAL);
            rc.on_event(&rctl(19_952, 0), ms(0));
            rc.on_ack_delay(10.0, ms(0));
            // 50 ms reports continue while complete frames arrive infrequently.
            // The marker-to-ACK delay stays flat even as the reported BWE falls.
            for t in (50..=10_000).step_by(50) {
                let (kbps, delay) = match t {
                    ..=2000 => (11_008, 150),
                    2001..=4000 => (464, 273),
                    4001..=6000 => (105, 538),
                    _ => (41, 1968),
                };
                rc.on_event(&rctl(kbps, delay), ms(t));
                if t % gap == 0 {
                    rc.on_ack_delay(10.0, ms(t));
                }
                assert!(rc.target_bps() >= cfg.min_bps, "gap={gap} t={t}");
                assert!(
                    rc.pacing_feedback(ms(t)).1 >= cfg.min_bps,
                    "gap={gap} t={t}"
                );
            }
        }
    }

    #[test]
    fn backoff_requires_corroboration_and_probes_require_timely_acks() {
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let mut rc = RateController::new_session(cfg, None);
        let ms = Duration::from_millis;
        rc.on_socket_sample(2_400_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(8104, 0), ms(0));
        rc.on_ack_delay(8.0, ms(0));
        rc.on_ack_delay(68.0, ms(100));
        assert_eq!(rc.pacing_feedback(ms(100)).1, 8_104_000);

        rc.on_event(&rctl(1000, 60), ms(200));
        assert_eq!(rc.target_bps(), cfg.min_bps);
        rc.on_ack_delay(68.0, ms(200));
        let cut = rc.pacing_feedback(ms(200)).1;
        assert!(cut < cfg.min_bps);
        assert!(rc.target_bps() < cfg.min_bps);
        rc.on_ack_delay(8.0, ms(300));
        rc.on_event(&rctl(41, 150), ms(800));
        assert_eq!(rc.pacing_feedback(ms(800)).1, cut);

        rc.on_socket_sample(cut, true, PROBE_INTERVAL);
        rc.on_ack_delay(8.0, ms(850));
        assert_eq!(rc.pacing_feedback(ms(850)).1, cut);

        for t in (1000..=4000).step_by(250) {
            rc.on_event(&rctl(41, 150), ms(t));
            let budget = rc.pacing_feedback(ms(t)).1;
            rc.on_socket_sample(budget * 9 / 10, false, PROBE_INTERVAL);
            rc.on_ack_delay(8.0, ms(t));
        }
        assert_eq!(rc.target_bps(), cfg.min_bps);
        assert!(rc.pacing_feedback(ms(4000)).1 >= cfg.min_bps);

        let loss = RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                fraction_lost: 32,
                ..Default::default()
            }],
        };
        rc.on_event(&loss, ms(4050));
        assert!(rc.target_bps() < cfg.min_bps);
        let after_loss = rc.target_bps();
        rc.on_ack_delay(68.0, ms(4150));
        assert_eq!(rc.target_bps(), after_loss);
        let loss_budget = rc.pacing_feedback(ms(4150)).1;
        rc.on_ack_delay(8.0, ms(5100));
        assert_eq!(rc.pacing_feedback(ms(5100)).1, loss_budget);
        assert_eq!(rc.target_bps(), after_loss);
    }

    #[test]
    fn socket_failures_hold_ramp_and_idle_decay_does_not_force_encoder_cut() {
        let mut rc = RateController::new(RateConfig {
            min_bps: 1_000_000,
            start_bps: 8_000_000,
            max_bps: 60_000_000,
        });
        rc.on_socket_sample(8_000_000, true, Duration::from_millis(250));
        assert!(!rc.can_ramp(Duration::from_secs(1)));
        rc.on_socket_sample(0, false, Duration::from_secs(2));
        assert!(rc.can_ramp(Duration::from_secs(3)));
        assert!((rc.tx_bps.unwrap() - 8_000_000.0 / std::f64::consts::E).abs() < 1.0);
        rc.ramp_toward(60_000_000.0, true, 1.0, Duration::from_secs(3));
        assert_eq!(rc.target as u32, 8_000_000);
    }
}
