//! Sender-side rate control driven by the receiver's RTCP feedback.
//!
//! Use the viewer's RCTL bandwidth estimate and one-way relative delay for
//! the normal encoder ramp. A busy sender with timely frame ACKs can probe
//! above a low estimate. Light traffic can also earn a bounded probe on
//! a consistently fast path. Delay alone can reduce the rate to the quality floor.
//! Packet loss, delayed ACKs with a low estimate or recurring deep
//! bandwidth troughs under load can take production below that floor.
//! Loss, ACK delay and receiver queueing share one decrease timer.
//! SLI requests refresh the decoder and pause probing.
//!
//! Viewers that never send RCTL use the ACK-delay and loss fallback.

use std::collections::VecDeque;
use std::time::Duration;

use super::rtcp::{ReportBlock, RtcpEvent};
use super::stream::MAX_FRAME_GRACE;

mod bandwidth;
mod delay;
mod feedback;

use bandwidth::SustainableRate;
use delay::DelayHistory;
pub use feedback::RateFeedback;
use feedback::{FeedbackHistory, StaleFeedback};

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
const FAST_PATH_RTT: f64 = 0.010;
// A frame ACK includes receiver processing. Allow the same margin for RTT
// jitter once we have qualified the path.
const FAST_PATH_MAX_DELAY: f64 = 0.020;
const FAST_PATH_WINDOW: Duration = Duration::from_secs(2);
/// Minimum resumed target across in-session renegotiations unless `cfg.max_bps` is lower.
pub const RESUME_FLOOR_BPS: u32 = 2_500_000;
const MIN_DECREASE_GAP: Duration = Duration::from_millis(300);
// Bound delay-only backoff suppression if the viewer stops acknowledging.
const MAX_QUEUE_HOLD: Duration = Duration::from_secs(10);
const FIR_WINDOW: Duration = Duration::from_secs(2);
const FIR_BURST: usize = 3;
const FIR_FACTOR: f64 = 0.7;
/// Coalesce per-tile FIRs and in-flight repeats for the same unrecovered frame (scaled by RTT).
const FIR_SAME_EVENT: Duration = Duration::from_millis(180);
const REFRESH_HOLD: Duration = Duration::from_secs(1);
const MAX_FIR_GAP: f64 = 1.000;
const OWRD_FLOOR_WINDOW: Duration = Duration::from_secs(10);
const RR_LOSS_HIGH: u8 = 5;
// Continue sending about one full datagram per 30 Hz frame during a stall.
const STALL_BWE_BPS: u32 = 384_000;
const STALL_MIN: Duration = Duration::from_millis(150);
const ACK_SAMPLE_GAP: Duration = Duration::from_millis(50);
const ACK_MIN_SAMPLES: usize = 4;
const FEEDBACK_TTL: Duration = Duration::from_secs(1);
// These are lower bounds. Slower paths must have time to return feedback.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
const RR_RECOVERY_INTERVAL: Duration = Duration::from_secs(1);
const RR_MAX_GAP: Duration = Duration::from_secs(3);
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
// An isolated report can cover a short outage. Only a second lossy
// interval can reduce the budget in proportion to severe loss.
const RR_RETAIN: f64 = 0.70;
const RR_RESUME_GAIN: f64 = 1.25;
const MIN_DELIVERED_FRACTION: f64 = 0.1;
const MIN_BUDGET_BPS: f64 = 128_000.0;
// The wire pacer keeps 5% headroom. Leave 20% of the remainder for
// packet headers and variation in encoded frame sizes.
pub(crate) const PACER_SHARE: f64 = 0.95;
const ENCODER_SHARE: f64 = PACER_SHARE * 0.8;
const JITTER_WINDOW: usize = 16;
const JITTER_MULTIPLIER: f64 = 4.0;
const FALLBACK_RAMP_HOLD: Duration = Duration::from_secs(1);
/// Hold upward probing longer after reported packet loss.
const LOSS_RAMP_HOLD: Duration = Duration::from_millis(2500);
/// Suppress aggressive 35%/s fast-ramp after packet loss proves RCTL BWE overestimates a policer.
const LOSS_FAST_RAMP_COOLDOWN: Duration = Duration::from_secs(15);
/// Smaller target changes are not reported, so the encoder is not reconfigured constantly.
const REPORT_STEP: f64 = 0.05;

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

    fn clear(&mut self) {
        self.events.clear();
    }
}

/// Time constant for decaying measured wire transmit bitrate during idle pauses.
const TX_RATE_DECAY_TAU_SECS: f64 = 2.0;

#[derive(Clone, Copy)]
enum Backoff {
    ReceiverQueue,
    ProbeDelay,
    LowEstimate {
        severe: bool,
    },
    Loss {
        delivered: f64,
        repeated: bool,
        interval_bps: Option<f64>,
    },
    FallbackDelay,
    FirBurst,
}

/// One consistent snapshot for the encoder, frame scheduler and packet sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateDecision {
    /// Last target that crossed the encoder's reconfiguration threshold.
    pub encoder_bps: u32,
    /// Base rate for sizing frame bursts, before encoder hysteresis.
    pub pacing_base_bps: u32,
    /// Video bandwidth ceiling before the pacer's headroom reservation.
    pub bandwidth_bps: Option<u32>,
    pub allow_burst: bool,
}

impl RateDecision {
    #[cfg(test)]
    pub(crate) fn initial(encoder_bps: u32) -> Self {
        Self {
            encoder_bps,
            pacing_base_bps: encoder_bps,
            bandwidth_bps: None,
            allow_burst: true,
        }
    }
}

/// Ordinary ramping is time-based. Only evidence of delivery can release
/// backoff or authorize a temporary probe above the receiver estimate.
enum Growth {
    Ramp { ceiling: f64, fast: bool, dt: f64 },
    FrameAck { expires: Duration },
    PacketProgress,
}

pub struct RateController {
    cfg: RateConfig,
    // One learned rate in encoder bps, including recovery below the quality
    // floor. The last applied value is only for hysteresis and load checks.
    target: f64,
    reported: f64,
    recovering: bool,
    feedback: FeedbackHistory,
    last_bwe_bps: u32,
    // Temporary encoder ceiling earned by timely delivery above the receiver estimate.
    probe_target: f64,
    probe_expires: Duration,
    submitted_bps: f64,
    rx_packets: Option<u16>,
    packet_progress: Option<Duration>,
    stalled: bool,
    expected_finish: Duration,
    sustainable: SustainableRate,
    fresh_load: bool,
    next_probe: Duration,
    last_step: Option<Duration>,
    fallback_max: f64,
    // First clean report in a continuous run with low RTT and timely frame ACKs.
    fast_since: Option<Duration>,
    low_bandwidth: bool,
    tx_bps: Option<f64>,
    socket_failed: bool,
    last_feedback: Option<Duration>,
    // Wait for evidence that the peer has seen the reduced send rate.
    queue_hold_until: Option<Duration>,
    // A short-lived ceiling for recovery after isolated loss or delay.
    rr_resume: Option<(Duration, f64)>,
    rr_recoveries: u64,
    last_decrease: Option<Duration>,
    last_loss_cut: Option<Duration>,
    last_fallback_ramp: Option<Duration>,
    firs: BurstWindow,
    delay: DelayHistory,
    last_refresh: Option<Duration>,
}

impl RateController {
    pub fn new(cfg: RateConfig) -> Self {
        let start = f64::from(cfg.start_bps.clamp(cfg.min_bps, cfg.max_bps));
        Self::build(cfg, start, start, false)
    }

    /// Creates a session rate controller: cold sessions start conservatively at up to
    /// [`COLD_START_BPS`] and ramp quickly whenever proven headroom exceeds 2x target, while
    /// renegotiated streams within the same session resume at their last converged target
    /// (floored at [`RESUME_FLOOR_BPS`]).
    pub fn new_session(cfg: RateConfig, remembered_bps: Option<u32>) -> Self {
        Self::new_session_for_mode(cfg, remembered_bps, false)
    }

    pub(crate) fn new_session_for_mode(
        cfg: RateConfig,
        remembered_bps: Option<u32>,
        low_bandwidth: bool,
    ) -> Self {
        // A viewer switching to low-bandwidth mode after loss should not
        // undo the last decrease just because the media SSRC changed.
        let resume_floor = if low_bandwidth {
            cfg.min_bps
        } else {
            RESUME_FLOOR_BPS
        };
        let fallback_max = f64::from(cfg.start_bps.clamp(cfg.min_bps, cfg.max_bps));
        let initial = match remembered_bps {
            Some(prev) => prev.max(resume_floor).clamp(cfg.min_bps, cfg.max_bps),
            None => cfg
                .start_bps
                .min(COLD_START_BPS)
                .clamp(cfg.min_bps, cfg.max_bps),
        };
        Self::build(cfg, f64::from(initial), fallback_max, low_bandwidth)
    }

    fn build(cfg: RateConfig, start: f64, fallback_max: f64, low_bandwidth: bool) -> Self {
        RateController {
            cfg,
            target: start,
            reported: start,
            feedback: FeedbackHistory::default(),
            last_bwe_bps: 0,
            recovering: false,
            probe_target: 0.0,
            probe_expires: Duration::ZERO,
            submitted_bps: 0.0,
            rx_packets: None,
            packet_progress: None,
            stalled: false,
            expected_finish: Duration::ZERO,
            sustainable: SustainableRate::default(),
            fresh_load: false,
            next_probe: Duration::ZERO,
            last_step: None,
            fallback_max,
            fast_since: None,
            low_bandwidth,
            tx_bps: None,
            socket_failed: false,
            last_feedback: None,
            queue_hold_until: None,
            rr_resume: None,
            rr_recoveries: 0,
            last_decrease: None,
            last_loss_cut: None,
            last_fallback_ramp: None,
            firs: BurstWindow::default(),
            delay: DelayHistory::default(),
            last_refresh: None,
        }
    }

    pub fn target_bps(&self) -> u32 {
        self.reported as u32
    }

    /// Number of small recovery steps taken without a frame ACK.
    pub(crate) fn rr_recoveries(&self) -> u64 {
        self.rr_recoveries
    }

    /// Last receiver estimate, suppressed after loss. Use [Self::decision]
    /// for the live wire ceiling, which also accounts for backoff and probes.
    pub fn effective_bwe_bps(&self, now: Duration) -> u32 {
        if self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN) {
            0
        } else {
            self.last_bwe_bps
        }
    }

    fn loss_limited(&self, now: Duration, hold: Duration) -> bool {
        self.last_refresh
            .is_some_and(|t| now.saturating_sub(t) < REFRESH_HOLD)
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

    fn sustainable_budget(&self, now: Duration) -> Option<f64> {
        self.sustainable
            .limit(now)
            .map(|rate| f64::from(rate).max(MIN_BUDGET_BPS))
    }

    fn recovery_budget(&self) -> Option<f64> {
        self.recovering
            .then(|| (self.target / ENCODER_SHARE).ceil())
    }

    fn pacing_bwe(&self, now: Duration) -> Option<f64> {
        // A missing receiver estimate invalidates its hint, but provides
        // no evidence that a local loss or delay limit can be lifted.
        if !self.has_estimate(now) {
            return self.recovery_budget();
        }
        let ceiling = f64::from(self.last_bwe_bps)
            .max(self.floor_bwe())
            .max(self.probe_target / ENCODER_SHARE);
        Some(self.recovery_budget().map_or(ceiling, |b| b.min(ceiling)))
    }

    /// Time can expire a pacing restriction without changing encoder state.
    pub fn decision(&self, now: Duration) -> RateDecision {
        let stalled = self.delivery_stalled(now);
        let allow_burst = !stalled
            && !self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN)
            && (self.last_feedback.is_none() || self.fresh_feedback(now));
        let mut bandwidth_bps = self.pacing_bwe(now).map(|b| b as u32);
        let mut pacing_base_bps = (self.target as u32).max(self.cfg.min_bps);
        if stalled {
            // A temporary brake on queued packets must not lower the learned rate.
            bandwidth_bps = Some(bandwidth_bps.unwrap_or(STALL_BWE_BPS).min(STALL_BWE_BPS));
        } else if let Some(rate) = self.sustainable_budget(now) {
            // Produce for the trough, but drain large frames during peaks.
            pacing_base_bps = self.target_bps();
            if allow_burst
                && self.has_estimate(now)
                && self.recovery_budget().is_none_or(|b| b >= rate)
            {
                bandwidth_bps = bandwidth_bps.max(Some(self.last_bwe_bps));
            }
        }
        RateDecision {
            encoder_bps: self.target_bps(),
            pacing_base_bps,
            bandwidth_bps,
            allow_burst,
        }
    }

    /// Compatibility view of the transport settings. Prefer [Self::decision].
    pub fn pacing_feedback(&self, now: Duration) -> (u32, u32, bool) {
        let d = self.decision(now);
        (
            d.pacing_base_bps,
            d.bandwidth_bps.unwrap_or_default(),
            !d.allow_burst,
        )
    }

    // Compare primary traffic with the rate the encoder was actually
    // asked to produce. Reserved wire headroom is not video demand.
    fn has_video_load(&self) -> bool {
        !self.socket_failed && self.submitted_bps >= SUSTAIN_LOAD * self.reported
    }

    /// Feeds a primary-only socket submission sample and whether any send failed in the window.
    /// A window with local socket failures inhibits upward ramp until a clean sample arrives.
    pub fn on_socket_sample(&mut self, primary_bps: u32, failed: bool, dt: Duration) {
        self.submitted_bps = f64::from(primary_bps);
        self.feedback.record_traffic(self.submitted_bps, dt);
        if primary_bps == 0 || failed {
            self.packet_progress = None;
            self.stalled = false;
        }
        self.socket_failed = failed;
        if failed {
            self.fast_since = None;
        }
        self.fresh_load = self.has_video_load() && !self.stalled;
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

    /// Collect the lowest measured RTT across tiles of the next SR/RR.
    pub fn on_rtt(&mut self, rtt_ms: f64) {
        self.feedback.record_rtt(rtt_ms);
    }

    fn min_decrease_gap(&self) -> Duration {
        let rtt_scale = if self.last_feedback.is_some() {
            1.0
        } else {
            1.75
        };
        MIN_DECREASE_GAP.max(Duration::from_secs_f64(
            self.delay.rtt_ewma.unwrap_or(0.0) * rtt_scale,
        ))
    }

    fn fir_same_event_gap(&self) -> Duration {
        FIR_SAME_EVENT.max(Duration::from_secs_f64(
            (self.delay.rtt_ewma.unwrap_or(0.0) * 2.0).min(MAX_FIR_GAP),
        ))
    }

    /// Feeds one RTCP event received at `now` (any monotonic clock). Returns the new encoder
    /// bitrate when it changed enough to be worth applying.
    pub fn on_event(&mut self, ev: &RtcpEvent, now: Duration) -> Option<u32> {
        let before = self.target_bps();
        self.on_event_checked(ev, now, false).ok()?;
        (self.target_bps() != before).then(|| self.target_bps())
    }

    /// Return the validated RCTL sample for diagnostics and reject stale refresh timing.
    pub(crate) fn on_event_checked(
        &mut self,
        ev: &RtcpEvent,
        now: Duration,
        latest_packet_acked: bool,
    ) -> Result<Option<RateFeedback>, StaleFeedback> {
        let mut sample = None;
        let reason = match ev {
            RtcpEvent::RateControl { data, .. } => {
                let Some(fb) = RateFeedback::parse(data) else {
                    return Ok(None);
                };
                self.feedback
                    .validate_clock(fb.rx_time_1024, self.last_feedback, now)?;
                self.observe_delivery(&fb, now, latest_packet_acked);
                sample = Some(fb);
                self.on_feedback(&fb, now)
            }
            RtcpEvent::KeyframeRequest { .. } => {
                // Under RCTL, congestion is measured directly via BWE/OWRD/RR; FIR is purely
                // decoder reference recovery and must not falsely slash bitrate on clean links.
                if self.last_feedback.is_none() {
                    self.on_keyframe_request(now);
                }
                "fir_burst"
            }
            RtcpEvent::SliceLoss { .. } => {
                // The media loop handles decoder repair. An SLI alone says
                // nothing about the sustainable send rate.
                self.last_refresh = Some(now);
                self.rr_resume = None;
                return Ok(None);
            }
            RtcpEvent::ReceiverReport { blocks, .. } | RtcpEvent::SenderReport { blocks, .. } => {
                if !blocks.is_empty() {
                    self.on_reports(blocks, now)?;
                }
                "receiver_report"
            }
            _ => return Ok(None),
        };
        self.finish_update(now, reason);
        Ok(sample)
    }

    fn on_reports(&mut self, blocks: &[ReportBlock], now: Duration) -> Result<(), StaleFeedback> {
        let was_fast = self.fast_path(now);
        let report = self
            .feedback
            .accept(blocks, self.last_feedback.is_some(), now)?;
        if !report.continuous {
            self.rr_resume = None;
        } else if self.last_feedback.is_some() && self.packet_progress.is_some() {
            // An advancing RR confirms delivery even when RCTL counts
            // packets only at frame boundaries.
            self.packet_progress = Some(now);
            self.stalled = false;
        }
        if self.delay.observe_rtt(&report, now) {
            self.sustainable = SustainableRate::default();
        }
        // Missing SR timing cannot establish a fast path. Once qualified,
        // clean advancing reports and timely frame ACKs can maintain it.
        let fast_rtt = match report.rtt {
            Some(rtt) if was_fast => rtt < FAST_PATH_MAX_DELAY,
            Some(rtt) => rtt < FAST_PATH_RTT,
            None => was_fast,
        };
        if report.clean
            && fast_rtt
            && self.has_estimate(now)
            && self.timely_ack(now)
            && !self.socket_failed
            && !self.stalled
        {
            self.fast_since.get_or_insert(now);
        } else {
            self.fast_since = None;
        }

        if report.loss >= RR_LOSS_HIGH {
            self.backoff(
                now,
                Backoff::Loss {
                    delivered: 1.0 - f64::from(report.loss) / 256.0,
                    repeated: report.repeated,
                    interval_bps: report.interval_bps,
                },
            );
        } else if self.last_feedback.is_none() {
            if self.delay.ack_queueing().is_none_or(|q| q < QUEUE_LOW) {
                self.fallback_ramp(now);
            }
        } else if report.clean && blocks.len() == 1 {
            self.grow(now, Growth::PacketProgress);
        }
        Ok(())
    }

    // Charge one reduction per feedback interval against the last reported
    // encoder target. A short socket sample is not a capacity estimate.
    fn backoff(&mut self, now: Duration, signal: Backoff) {
        let loss = matches!(signal, Backoff::Loss { .. });
        if loss {
            self.last_loss_cut = Some(now);
            self.rr_resume = None;
        }
        let queue = matches!(
            signal,
            Backoff::ProbeDelay
                | Backoff::LowEstimate { .. }
                | Backoff::ReceiverQueue
                | Backoff::FallbackDelay
        );
        if !self.can_decrease(now) || (queue && self.waiting_for_delivery(now)) {
            return;
        }
        let floor = f64::from(self.cfg.min_bps);
        let mut base = self.reported;
        let (factor, allow_below_floor, reason) = match signal {
            Backoff::ReceiverQueue => (DECREASE_FACTOR, false, "rctl_queue"),
            Backoff::FallbackDelay => (DECREASE_FACTOR, false, "ack_fallback"),
            Backoff::FirBurst => (FIR_FACTOR, false, "fir_burst"),
            Backoff::ProbeDelay => (BUDGET_DECREASE, false, "probe_delay"),
            Backoff::LowEstimate { severe } => {
                let factor = if severe {
                    SEVERE_BUDGET_DECREASE
                } else {
                    BUDGET_DECREASE
                };
                (factor, true, "low_estimate")
            }
            Backoff::Loss {
                delivered,
                repeated,
                interval_bps,
            } => {
                // Repeated loss already applies a proportional cut.
                if !repeated && let Some(rate) = interval_bps {
                    base = base.min(rate.max(floor));
                }
                let retain = if repeated {
                    MIN_DELIVERED_FRACTION
                } else {
                    RR_RETAIN
                };
                let reason = if repeated {
                    "rr_loss_repeated"
                } else {
                    "rr_loss"
                };
                (delivered.clamp(retain, DECREASE_FACTOR), true, reason)
            }
        };
        let budget = self
            .pacing_bwe(now)
            .filter(|_| allow_below_floor && self.submitted_bps > 0.0);
        let limit_wire = budget.is_some();
        let minimum = if limit_wire {
            MIN_BUDGET_BPS * ENCODER_SHARE
        } else {
            floor
        };
        let next = (base * factor).ceil().max(minimum);
        if next >= self.reported {
            // At the floor we can still withdraw an unspent probe.
            if queue && self.probe_target > self.reported {
                self.probe_target = 0.0;
                self.defer_probe(now, PROBE_INTERVAL);
            }
            return;
        }
        // A small RTCP RTT can coexist with seconds of outstanding video.
        // Bound the wait if frame ACKs stop. A post-cut ACK releases it early.
        let wait = self
            .delay
            .recent_ack(now, FEEDBACK_TTL)
            .map_or(Duration::ZERO, Self::queue_wait);
        self.queue_hold_until = Some(now + wait);
        let isolated_delay =
            queue && wait > MIN_DECREASE_GAP && !self.loss_limited(now, LOSS_RAMP_HOLD);
        let resume = (isolated_delay
            || matches!(
                signal,
                Backoff::Loss {
                    repeated: false,
                    ..
                }
            ))
            && !self.recovering
            && self.has_estimate(now)
            && !self.socket_failed
            && self
                .delay
                .last_ack_sample
                .is_some_and(|t| now.saturating_sub(t) <= FEEDBACK_TTL)
            && self
                .tx_bps
                .is_some_and(|tx| tx >= self.reported * SUSTAIN_LOAD);
        self.rr_resume = resume.then(|| (now, self.reported.min(self.tx_bps.unwrap_or_default())));
        // Keep the reduced probe ceiling until its normal expiry. Clearing
        // it immediately could apply another cut on the very next RCTL.
        let next = budget.map_or(next, |b| next.min(b * ENCODER_SHARE));
        self.limit_rate(next, limit_wire);
        self.last_decrease = Some(now);
        self.defer_probe(now, (PROBE_INTERVAL * 2).max(self.min_decrease_gap()));
        tracing::debug!(
            target: "hp_video", reason, factor, base_bps = base as u32, old_bps = self.reported as u32,
            new_bps = next as u32, wire_bps = ?self.pacing_bwe(now).map(|b| b as u32),
            submitted_bps = self.submitted_bps as u32, queue_hold_ms = wait.as_millis() as u64, "congestion backoff"
        );
    }

    // Reclaim a recently busy rate only when a timely frame ACK and clean
    // reports confirm delivery and the queue has drained.
    fn resume_rate(&self, now: Duration) -> Option<f64> {
        let (at, prior) = self.rr_resume?;
        // Two clean intervals distinguish recovery from a gap between loss bursts.
        let needed = if self.last_loss_cut == Some(at) { 2 } else { 1 };
        let report = self.feedback.last.as_ref()?;
        if now.saturating_sub(at) > RR_MAX_GAP
            || self.last_feedback? <= at
            || report.at <= at
            || report.clean_streak < needed
            || self.delay.receiver_queue()? >= QUEUE_HIGH
        {
            return None;
        }
        let next = (self.reported * RR_RESUME_GAIN)
            .min(prior)
            .min(f64::from(self.last_bwe_bps) * BWE_HEADROOM);
        (next > self.reported).then_some(next)
    }

    fn defer_probe(&mut self, now: Duration, minimum: Duration) {
        self.last_step = Some(now);
        self.next_probe = now + minimum.max(self.path_rtt(now));
    }

    // Keep a probe alive only while the sender is filling it. An ACK for
    // a frame predating the last step cannot confirm the new rate.
    fn confirm_probe(&mut self, now: Duration, delay: f64) -> Option<Duration> {
        if self.socket_failed
            || self
                .last_step
                .is_some_and(|at| now.saturating_sub(at).as_secs_f64() < delay)
        {
            return None;
        }
        let expires = now
            + PROBE_TTL
                .max(self.path_rtt(now) * 2)
                .max(Duration::from_secs_f64(delay.min(2.0)) * 2);
        if self.has_estimate(now)
            && self.probe_target > 0.0
            && self.submitted_bps >= SUSTAIN_LOAD * self.probe_target
        {
            self.probe_expires = expires;
        }
        Some(expires)
    }

    fn grow(&mut self, now: Duration, evidence: Growth) {
        let floor = f64::from(self.cfg.min_bps);
        let estimated = self.has_estimate(now);
        // Continuous growth and delivery-based steps are mutually exclusive
        // during backoff. ACKs may still renew an existing probe on cooldown.
        if let Growth::Ramp { ceiling, fast, dt } = evidence {
            if self.recovering || !self.can_ramp(now) {
                return;
            }
            let cap = self.tx_bps.map_or(ceiling, |tx| {
                (tx * 2.0).max(f64::from(IDLE_RAMP_CAP_BPS)).min(ceiling)
            });
            let fast = fast
                && self.target < ceiling * 0.5
                && !self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN);
            let gain = if fast {
                FAST_RAMP_PER_SEC
            } else {
                RAMP_PER_SEC
            };
            if self.target < cap {
                self.target = (self.target * (1.0 + gain * dt)).min(cap);
            }
            return;
        }

        if now < self.next_probe || !self.has_video_load() {
            return;
        }
        let Growth::FrameAck { expires } = evidence else {
            // Progress without a frame ACK earns slow steps up to the floor.
            if !self.recovering
                || self.target >= floor
                || !self.can_ramp(now)
                || !estimated
                || self
                    .delay
                    .last_ack_sample
                    .is_none_or(|at| now.saturating_sub(at) < RR_RECOVERY_INTERVAL)
                || f64::from(self.last_bwe_bps) * ENCODER_SHARE < SUSTAIN_LOAD * self.target
                || self.delay.receiver_queue().is_none_or(|q| q >= QUEUE_HIGH)
            {
                return;
            }
            self.target = (self.target * PROBE_GAIN).min(floor);
            self.rr_recoveries += 1;
            self.defer_probe(now, RR_RECOVERY_INTERVAL);
            return;
        };

        if estimated && let Some(next) = self.resume_rate(now) {
            self.target = next;
            self.recovering = next < floor;
            if self.rr_resume.is_some_and(|(_, prior)| next >= prior) {
                self.rr_resume = None;
            }
        } else if self.recovering {
            let recent_loss = self.loss_limited(now, LOSS_RAMP_HOLD);
            if !estimated && recent_loss {
                return;
            }
            if self.target < floor {
                let fast = self.target < floor * 0.5
                    && estimated
                    && f64::from(self.last_bwe_bps) >= self.floor_bwe()
                    && !recent_loss;
                let gain = if fast { FAST_RECOVERY_GAIN } else { PROBE_GAIN };
                self.target = (self.target * gain).min(floor);
            }
            self.recovering = self.target < floor;
        } else if estimated && self.can_ramp(now) && self.submitted_bps >= PROBE_LOAD * self.target
        {
            self.probe_target = (self.target * PROBE_GAIN).min(self.fallback_max);
            self.probe_expires = expires;
        } else {
            return;
        }
        self.defer_probe(now, PROBE_INTERVAL);
    }

    /// Feeds one matched `DON_ACK` send-to-ack delay in milliseconds.
    pub fn on_ack_delay(&mut self, delay_ms: f64, now: Duration) -> Option<u32> {
        if !delay_ms.is_finite() || delay_ms < 0.0 {
            return None;
        }
        let delay = delay_ms / 1000.0;
        if let Some(cut) = self.last_decrease {
            if now.saturating_sub(cut).as_secs_f64() < delay {
                // A path switch may first become visible after the cut.
                // Never restart a hold that fresh delivery already cleared.
                if let Some(end) = &mut self.queue_hold_until {
                    *end = (*end).max(cut + Self::queue_wait(delay));
                }
                return None;
            }
            self.queue_hold_until = None;
        }
        self.stalled = false;
        let delay::AckSample {
            margin,
            baseline,
            sustained,
        } = self
            .delay
            .observe_ack(now, delay, self.last_feedback.is_some())?;
        if self.last_feedback.is_some() {
            let queue = delay - baseline;
            if self.has_estimate(now)
                && sustained
                && !self
                    .delay
                    .possible_path_change(now, self.feedback.last.as_ref())
            {
                let estimate = f64::from(self.last_bwe_bps);
                let probing = self.probe_target > estimate * BWE_HEADROOM;
                let receiver_queue = self.delay.receiver_queue().unwrap_or(0.0);
                // ACK jitter and receiver delay can rise together on a healthy
                // path. Require an estimate more than one step below both the
                // quality floor and the current rate before cutting below them.
                let low_estimate =
                    estimate < self.reported.min(f64::from(self.cfg.min_bps)) * BUDGET_DECREASE;
                let signal = if low_estimate {
                    Backoff::LowEstimate {
                        severe: queue >= SEVERE_QUEUE && receiver_queue >= QUEUE_HIGH,
                    }
                } else if probing && queue >= SEVERE_QUEUE {
                    Backoff::ProbeDelay
                } else if receiver_queue >= QUEUE_HIGH + margin {
                    Backoff::ReceiverQueue
                } else {
                    return None;
                };
                if self.can_decrease(now) && !self.waiting_for_delivery(now) {
                    tracing::debug!(
                        target: "hp_video", delay_ms, baseline_ms = baseline * 1e3,
                        queue_ms = queue * 1e3, receiver_queue_ms = receiver_queue * 1e3,
                        bwe_bps = self.last_bwe_bps, probing, low_estimate, "sustained ACK delay"
                    );
                }
                self.backoff(now, signal);
            } else if queue < PROBE_QUEUE
                && let Some(expires) = self.confirm_probe(now, delay)
            {
                self.grow(now, Growth::FrameAck { expires });
            }
            return self.finish_update(now, if sustained { "ack_queue" } else { "ack_probe" });
        }
        let queueing = self.delay.ack_queueing()?;
        if queueing > QUEUE_HIGH {
            self.backoff(now, Backoff::FallbackDelay);
        } else if queueing < QUEUE_LOW {
            self.fallback_ramp(now);
        }
        self.finish_update(now, "ack_fallback")
    }

    pub(crate) fn expect_frame_until(&mut self, finish: Duration) {
        self.expected_finish = finish;
    }

    fn delivery_stalled(&self, now: Duration) -> bool {
        self.stalled
            && self
                .last_feedback
                .is_some_and(|t| now.saturating_sub(t) <= PROBE_INTERVAL)
    }

    // RCTL continues during some forward-path outages. Look for an actual
    // counter change before relying on it, then require both clocks to
    // confirm the gap. Counter wrap counts as progress.
    fn observe_delivery(&mut self, fb: &RateFeedback, now: Duration, latest_packet_acked: bool) {
        let old = self.rx_packets.replace(fb.rx_packets);
        if !self.fresh_feedback(now) || self.submitted_bps == 0.0 || self.socket_failed {
            self.packet_progress = None;
        } else if old.is_some_and(|count| count != fb.rx_packets)
            || (latest_packet_acked && self.packet_progress.is_some())
        {
            // The last socket window can still include a fully delivered
            // frame. Exclude this idle time from the next packet's timeout.
            self.packet_progress = Some(now);
        }
        let wait = self.path_rtt(now).max(STALL_MIN);
        // A frame-granular viewer cannot acknowledge the last packet
        // before we send it. Bound the extension from the last *receiver*
        // progress so consecutive large frames cannot hide a real outage.
        let stalled = self.packet_progress.is_some_and(|at| {
            let grace = self.expected_finish.saturating_sub(at).min(MAX_FRAME_GRACE);
            let elapsed = now.saturating_sub(at);
            elapsed >= wait && (self.stalled || elapsed >= wait + grace)
        }) && Duration::from_millis(u64::from(fb.ms_since_last_rx)) >= wait
            && self
                .delay
                .last_ack_sample
                .is_none_or(|at| now.saturating_sub(at) >= wait);
        if stalled != self.stalled {
            tracing::debug!(target: "hp_video", stalled, rx_packets = fb.rx_packets,
                idle_ms = fb.ms_since_last_rx, submitted_bps = self.submitted_bps as u32,
                "receiver packet progress");
        }
        self.stalled = stalled;
    }

    // Quiet desktops can send a single frame just over a second apart.
    fn timely_ack(&self, now: Duration) -> bool {
        self.delay
            .recent_ack(now, FAST_PATH_WINDOW)
            .is_some_and(|d| d < FAST_PATH_MAX_DELAY)
    }

    fn fast_path(&self, now: Duration) -> bool {
        self.fast_since
            .zip(self.feedback.last.as_ref())
            .is_some_and(|(since, report)| {
                report.at.saturating_sub(since) >= FAST_PATH_WINDOW
                    && now.saturating_sub(report.at) <= RR_MAX_GAP
            })
    }

    // When the encoder isn't filling its budget, a low receiver estimate
    // and rising relative delay can just reflect sparse video. Let timely
    // delivery earn the configured start rate, never the full link ceiling.
    // Use the existing probe so the pacer gets matching headroom and a
    // burst must confirm delivery under load before the probe expires.
    pub(crate) fn can_probe_light_traffic(&self, now: Duration) -> bool {
        !self.low_bandwidth
            && self.fallback_max > f64::from(IDLE_RAMP_CAP_BPS)
            && self.fast_path(now)
            && self.has_estimate(now)
            && self.timely_ack(now)
            && self.tx_bps.is_some()
            && !self.has_video_load()
            && !self.recovering
            && self.can_ramp(now)
            && !self.loss_limited(now, LOSS_FAST_RAMP_COOLDOWN)
            && self.sustainable_budget(now).is_none()
    }

    fn on_feedback(&mut self, fb: &RateFeedback, now: Duration) -> &'static str {
        if !self.fresh_feedback(now) || fb.bwe_bps == 0 || self.stalled || !self.timely_ack(now) {
            self.fast_since = None;
        }
        // One independent load observation per socket interval. Avoid
        // learning a low ceiling from idle desktops or our own stall cap.
        let loaded = std::mem::take(&mut self.fresh_load) && !self.stalled && fb.bwe_bps > 0;
        if loaded {
            self.sustainable.observe(now, fb.bwe_bps);
        }
        self.last_bwe_bps = fb.bwe_bps;
        let dt = self
            .last_feedback
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_feedback = Some(now);

        let floor = self.delay.observe_owrd(now, fb.owrd);
        let queueing = (fb.owrd - floor - self.delay.jitter_margin(now)).max(0.0);
        let previous_probe = self.probe_target;
        if fb.bwe_bps == 0 || self.socket_failed || now >= self.probe_expires {
            self.probe_target = 0.0;
        }

        let before = self.target;
        let light_probe = self.can_probe_light_traffic(now);
        let ceiling = if fb.bwe_bps == 0 {
            f64::from(self.cfg.max_bps)
        } else {
            (f64::from(fb.bwe_bps) * BWE_HEADROOM)
                .max(self.probe_target)
                .clamp(f64::from(self.cfg.min_bps), f64::from(self.cfg.max_bps))
        };
        if !light_probe
            && queueing > QUEUE_HIGH
            && !self
                .delay
                .possible_path_change(now, self.feedback.last.as_ref())
        {
            self.backoff(now, Backoff::ReceiverQueue);
        } else if queueing < QUEUE_LOW {
            self.grow(
                now,
                Growth::Ramp {
                    ceiling,
                    fast: fb.bwe_bps > 0,
                    dt,
                },
            );
        }
        // A lower receiver ceiling applies even during a backoff cooldown.
        self.target = self.target.min(ceiling);
        if light_probe {
            // Take the larger step without compounding the two ramps.
            // Ordinary growth can carry us past the light-traffic limit.
            let next = (before * (1.0 + FAST_RAMP_PER_SEC * dt)).min(self.fallback_max);
            self.target = self.target.max(next);
            self.probe_target = self.probe_target.max(next);
            self.probe_expires = now + PROBE_TTL;
        }
        tracing::debug!(
            bwe_kbps = fb.bwe_bps / 1000,
            owrd_ms = (fb.owrd * 1e3).round(),
            floor_ms = (floor * 1e3).round(),
            queueing_ms = (queueing * 1e3).round(),
            before_kbps = (before / 1e3).round(),
            target_kbps = (self.target / 1e3).round(),
            "RCTL"
        );
        if light_probe && self.target >= before && self.target <= self.fallback_max {
            "light_probe"
        } else if self.target >= before {
            "rctl_ramp"
        } else if self.target < ceiling {
            "rctl_queue"
        } else if previous_probe > ceiling {
            "rctl_probe_ended"
        } else {
            "rctl_ceiling"
        }
    }

    fn path_rtt(&self, now: Duration) -> Duration {
        let latest = self
            .feedback
            .last
            .as_ref()
            .filter(|r| now.saturating_sub(r.at) <= RR_MAX_GAP)
            .and_then(|r| r.rtt)
            .unwrap_or_default();
        Duration::from_secs_f64(
            latest.max(
                self.delay
                    .rtt_ewma
                    .or(self.feedback.pending_rtt)
                    .unwrap_or(0.0),
            ),
        )
    }

    fn queue_wait(delay: f64) -> Duration {
        // Allow one sampling interval for the first new frame.
        Duration::from_secs_f64(
            (delay + ACK_SAMPLE_GAP.as_secs_f64()).min(MAX_QUEUE_HOLD.as_secs_f64()),
        )
    }

    fn waiting_for_delivery(&self, now: Duration) -> bool {
        self.queue_hold_until.is_some_and(|end| now < end)
    }

    fn can_decrease(&self, now: Duration) -> bool {
        let gap = self.min_decrease_gap().max(self.path_rtt(now));
        self.last_decrease
            .is_none_or(|t| now.saturating_sub(t) >= gap)
    }

    fn can_ramp(&self, now: Duration) -> bool {
        !self.socket_failed
            && !self.delivery_stalled(now)
            && !self.waiting_for_delivery(now)
            && !self.loss_limited(now, LOSS_RAMP_HOLD)
            && self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= FALLBACK_RAMP_HOLD)
    }

    fn on_keyframe_request(&mut self, now: Duration) {
        // The receiver sends one FIR per tile and repeats every ~250 ms while waiting for an IDR.
        if self.firs.record(now, self.fir_same_event_gap(), FIR_WINDOW) >= FIR_BURST {
            self.firs.clear();
            self.backoff(now, Backoff::FirBurst);
        }
    }

    fn fallback_ramp(&mut self, now: Duration) {
        let dt = self
            .last_fallback_ramp
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_fallback_ramp = Some(now);
        self.grow(
            now,
            Growth::Ramp {
                ceiling: self.fallback_max,
                fast: self.delay.ack_queueing().is_some_and(|q| q < QUEUE_LOW),
                dt,
            },
        );
    }

    fn limit_rate(&mut self, encoder_bps: f64, restrict_wire: bool) {
        self.target = self.target.min(encoder_bps);
        self.probe_target = self.probe_target.min(encoder_bps);
        self.recovering |= restrict_wire;
    }

    fn finish_update(&mut self, now: Duration, reason: &'static str) -> Option<u32> {
        let sustainable = self.sustainable_budget(now);
        if let Some(budget) = sustainable {
            // Expiry permits growth from here, never a jump to a previous peak.
            self.limit_rate(budget * ENCODER_SHARE, budget < self.floor_bwe());
        }
        let old_bps = self.target_bps();
        let new_bps = self.report()?;
        tracing::debug!(
            target: "hp_video", reason, old_bps, new_bps,
            base_bps = self.target as u32,
            sustainable_bps = ?sustainable.map(|b| b as u32),
            budget_bps = ?self.recovery_budget().map(|b| b as u32),
            bwe_bps = self.last_bwe_bps, submitted_bps = self.submitted_bps as u32,
            owrd_queue_ms = ?self.delay.receiver_queue().map(|q| (q * 1e3).round()),
            "encoder target"
        );
        Some(new_bps)
    }

    fn report(&mut self) -> Option<u32> {
        let target = self.target;
        let at_bound = (target == f64::from(self.cfg.min_bps)
            || target == f64::from(self.cfg.max_bps)
            || (target == self.fallback_max && self.probe_target == target))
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
            for mut ev in parse(&hex(pkt)).unwrap() {
                // Recorded every ~2 s. Advance the wrapping receiver clock
                // while replaying each sample at the normal 50 ms cadence.
                for k in 0..40 {
                    let now = Duration::from_millis(ms + k * 50);
                    if let RtcpEvent::RateControl { data, .. } = &mut ev
                        && k > 0
                    {
                        let clock = u16::from_be_bytes([data[12], data[13]]);
                        data[12..14].copy_from_slice(&clock.wrapping_add(51).to_be_bytes());
                    }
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
        assert_eq!(
            (low.min_bps, low.start_bps, low.max_bps),
            (1_000_000, 6_000_000, 20_000_000)
        );

        let uncapped = RateConfig::default().with_cap(None);
        assert_eq!(
            (uncapped.min_bps, uncapped.start_bps, uncapped.max_bps),
            (1_000_000, 20_000_000, 60_000_000)
        );

        let below_min = RateConfig::default().with_cap(Some(500_000));
        assert_eq!(
            (below_min.min_bps, below_min.start_bps, below_min.max_bps),
            (500_000, 500_000, 500_000)
        );

        let below_start = RateConfig::default().with_cap(Some(8_000_000));
        assert_eq!(
            (
                below_start.min_bps,
                below_start.start_bps,
                below_start.max_bps
            ),
            (1_000_000, 8_000_000, 8_000_000)
        );

        let mid = RateConfig::default().with_cap(Some(35_000_000));
        assert_eq!(
            (mid.min_bps, mid.start_bps, mid.max_bps),
            (1_000_000, 20_000_000, 35_000_000)
        );

        let above_max = RateConfig::default().with_cap(Some(100_000_000));
        assert_eq!(
            (above_max.min_bps, above_max.start_bps, above_max.max_bps),
            (1_000_000, 20_000_000, 60_000_000)
        );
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
    fn non_rctl_sli_holds_growth_and_rr_loss_backs_off_then_recovers() {
        let mut rc = RateController::new(RateConfig::default());
        let sli = RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        };
        for ms in [100, 200] {
            assert_eq!(rc.on_event(&sli, Duration::from_millis(ms)), None);
            assert!(!rc.can_ramp(Duration::from_millis(ms)));
        }
        assert_eq!(rc.target_bps(), 20_000_000);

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
            Some(17_000_000)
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
                assert!(new_bps > 17_000_000);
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

        // Even repeated refresh requests are not independent loss evidence.
        assert_eq!(rc.on_event(&sli, Duration::from_millis(1600)), None);
        assert_eq!(rc.target_bps(), 20_000_000);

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
            Some(15_000_000)
        );
    }

    #[test]
    fn high_rtt_prevents_multiple_loss_cuts_in_one_round_trip() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let ms = Duration::from_millis;
        rc.on_rtt(950.0);
        rc.on_event(&rctl(30_000, 0), ms(0));
        rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rr(10, 64), ms(100));
        let cut = rc.target_bps();
        assert_eq!(cut, 6_000_000);
        rc.on_event(&rr(30, 128), ms(940));
        assert_eq!(rc.target_bps(), cut);
        rc.on_event(&rr(50, 128), ms(1060));
        assert_eq!(rc.target_bps(), cut / 2);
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
        assert_eq!(
            rc.on_event(&one_tile_blip, Duration::from_millis(100)),
            None
        );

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

        // Refreshes pause new probes without compounding the bitrate cut.
        rc.on_tx_rate(15_000_000);
        for t in (5500..=8500).step_by(50) {
            let now = Duration::from_millis(t);
            if t % 500 == 0 {
                assert_eq!(rc.on_event(&refresh_request(), now), None);
            }
            rc.on_feedback(&rctl, now);
            rc.report();
            assert_eq!(rc.target_bps(), parked);
        }
        rc.on_feedback(&rctl, Duration::from_millis(9600));
        assert!(rc.report().unwrap() > parked);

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
        assert!(
            rc_owrd.target_bps() > 18_000_000,
            "{}",
            rc_owrd.target_bps()
        );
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
        assert_eq!(rc.effective_bwe_bps(Duration::from_millis(2600)), 5_000_000);
        rc.on_event(&rr(40, 64), Duration::from_millis(2700));
        assert_eq!(
            rc.effective_bwe_bps(Duration::from_millis(10_000)),
            0,
            "recent loss cut keeps effective BWE suppressed during cooldown"
        );
        assert_eq!(
            rc.effective_bwe_bps(Duration::from_millis(18_000)),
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
                assert_eq!(rc.delay.jitter_margin(now), 0.0);
            }
        }
        assert_eq!(rc.delay.jitter_margin(ms(1950)), QUEUE_LOW);
        assert_eq!(rc.delay.jitter_margin(ms(2250)), 0.0);
        rc.on_event(&report, ms(2250));
        rc.on_ack_delay(70.0, ms(2250));
        assert_eq!(rc.delay.jitter_margin(ms(2250)), 0.0);
        rc.on_socket_sample(1_000_000, false, PROBE_INTERVAL);
        let before = rc.target_bps();
        rc.on_event(&rctl(1200, 40), ms(2290));
        rc.on_ack_delay(95.0, ms(2300));
        rc.on_ack_delay(95.0, ms(2350));
        assert_eq!(
            rc.target_bps(),
            before,
            "moderate jitter with adequate capacity"
        );
        rc.on_event(&rctl(712, 40), ms(2400));
        rc.on_ack_delay(95.0, ms(2400));
        assert!(rc.target_bps() < 1_000_000);
    }

    #[test]
    fn loss_free_ack_jitter_preserves_encoder_and_wire_floors() {
        let ms = Duration::from_millis;
        let cfg = RateConfig::low_bandwidth();
        let mut rc = RateController::new_session(cfg, None);
        rc.on_event(&rctl(3352, 0), ms(0));
        rc.on_ack_delay(88.0, ms(0));
        let initial = rc.target_bps();
        // 14:32:04–17. Reconstruct pairs of late ACKs around each logged
        // sample. Every receiver report advanced with zero packet loss.
        for (t, delay, queue, bwe) in [
            (510, 186.0, 46, 8336),
            (984, 152.0, 47, 3352),
            (1349, 137.0, 47, 3352),
            (2134, 215.0, 47, 3352),
            (6478, 132.0, 41, 3352),
            (7050, 160.0, 41, 3352),
            (7447, 160.0, 44, 3352),
            (8115, 159.0, 60, 3352),
            (8745, 180.0, 94, 3352),
            (9336, 190.0, 106, 3352),
            (10673, 112.0, 136, 3352),
            (11050, 159.0, 125, 31808),
            (11607, 131.0, 138, 31808),
            (11913, 118.0, 144, 31808),
            (13631, 171.0, 213, 31808),
        ] {
            rc.on_socket_sample(rc.target_bps(), false, PROBE_INTERVAL);
            rc.on_rtt(100.0);
            rc.on_event(&rr(t as u32, 0), ms(t - 150));
            rc.on_event(&rctl(bwe, queue), ms(t - 110));
            rc.on_ack_delay(delay, ms(t - 60));
            rc.on_ack_delay(delay, ms(t));
            assert!(rc.target_bps() >= cfg.min_bps, "encoder at {t}");
            assert!(
                rc.pacing_feedback(ms(t)).1 >= rc.floor_bwe() as u32,
                "wire at {t}"
            );
        }
        assert!(
            rc.target_bps() < initial,
            "sustained queues still reduce rate"
        );
    }

    #[test]
    fn delay_can_cancel_an_unspent_probe_at_the_floor() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), None);
        rc.on_socket_sample(1_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(900, 0), ms(0));
        rc.on_ack_delay(90.0, ms(0));
        assert!(rc.probe_target > rc.reported);
        rc.on_ack_delay(180.0, ms(100));
        rc.on_ack_delay(180.0, ms(160));
        assert_eq!(rc.probe_target, 0.0);
        assert_eq!(rc.target_bps(), 1_000_000);
        assert!(!rc.recovering);
    }

    #[test]
    fn a_low_estimate_cannot_compound_cuts_below_its_own_rate() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), None);
        rc.on_socket_sample(1_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(712, 0), ms(0));
        rc.on_ack_delay(90.0, ms(0));
        for t in [500, 1000, 1500] {
            rc.on_event(&rctl(712, 35), ms(t));
            rc.on_ack_delay(180.0, ms(t));
            rc.on_ack_delay(180.0, ms(t + 60));
            assert_eq!(rc.target_bps(), 750_000);
        }
    }

    #[test]
    fn delayed_acks_need_a_low_estimate_or_loss_to_cross_the_floor() {
        let ms = Duration::from_millis;
        for cfg in [
            RateConfig::low_bandwidth(),
            RateConfig::default().with_pixels(2752 * 2064),
        ] {
            let mut rc = RateController::new_session(cfg, None);
            rc.on_event(&rctl(1000, 0), ms(0));
            rc.on_ack_delay(90.0, ms(0));
            rc.on_socket_sample(cfg.min_bps, false, PROBE_INTERVAL);
            rc.on_event(&rctl(3352, 140), ms(100));
            rc.on_ack_delay(165.0, ms(150));
            rc.on_ack_delay(170.0, ms(210));
            assert_eq!(rc.target_bps(), cfg.min_bps);
            assert!(!rc.recovering);
            rc.on_event(&rr(1000, 128), ms(750));
            assert!(rc.target_bps() < cfg.min_bps);
            let after_loss = rc.target_bps();
            rc.on_event(&rctl(3352, 200), ms(1150));
            rc.on_ack_delay(170.0, ms(1200));
            rc.on_ack_delay(170.0, ms(1260));
            assert_eq!(rc.target_bps(), after_loss);
        }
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
        let reduced = cfg.max_bps * 3 / 4;
        assert_eq!(rc.target_bps(), reduced);
        assert!(rc.pacing_feedback(ms(20_100)).1 < cfg.max_bps);
        rc.on_event(&low, ms(20_150));
        assert_eq!(rc.target_bps(), reduced);
    }

    #[test]
    fn missing_estimate_preserves_loss_limits_until_delivery_recovers() {
        let ms = Duration::from_millis;
        for zero_report in [false, true] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
            rc.on_event(&rctl(20_000, 0), ms(0));
            rc.on_ack_delay(10.0, ms(0));
            rc.on_event(&rr(100, 224), ms(100));
            rc.on_event(&rr(200, 224), ms(400));
            let cut = rc.target_bps();
            let budget = rc.pacing_feedback(ms(400)).1;
            assert_eq!((cut, budget), (700_000, 921_053));
            if zero_report {
                rc.on_event(&rctl(0, 0), ms(450));
                assert_eq!(rc.target_bps(), cut);
                assert_eq!(rc.pacing_feedback(ms(450)).1, budget);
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

    fn rr(seq: u32, loss: u8) -> RtcpEvent {
        RtcpEvent::ReceiverReport {
            ssrc: 1,
            blocks: vec![crate::hp::rtcp::ReportBlock {
                ssrc: 2,
                highest_seq: seq,
                fraction_lost: loss,
                ..Default::default()
            }],
        }
    }

    fn refresh_request() -> RtcpEvent {
        RtcpEvent::SliceLoss {
            ssrc: 1,
            media_ssrc: 2,
        }
    }

    // Like the media loop, sample the socket every 250 ms, even when
    // there's almost nothing to encode. A fast RCTL alone isn't proof.
    fn light_desktop(rc: &mut RateController, rtt_ms: f64, ack_ms: f64, bwe_kbps: u16) {
        for t in (0..=10_000).step_by(50) {
            let now = Duration::from_millis(t);
            if t % 250 == 0 {
                rc.on_socket_sample(200_000, false, PROBE_INTERVAL);
            }
            rc.on_event(&rctl(bwe_kbps, 0), now);
            rc.on_ack_delay(ack_ms, now);
            if t % 1000 == 0 {
                rc.on_rtt(rtt_ms);
                rc.on_event(&rr(t as u32, 0), now);
            }
            // The first advancing report arrives at 1 s. Two more
            // seconds of clean reports must precede the first probe.
            if t <= 3000 {
                assert!(rc.target_bps() <= COLD_START_BPS);
            }
        }
    }

    #[test]
    fn light_desktop_earns_the_standard_target_and_keeps_it_through_idle_and_scroll() {
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let mut rc = RateController::new_session(cfg, None);
        light_desktop(&mut rc, 1.8, 7.0, 60_000);
        assert_eq!(rc.target_bps(), 20_000_000);

        // The desktop idles at ~1 fps. OWRD rises even though the frame
        // ACKs remain quick. During scrolling the hint drops to 3.3 Mbps.
        for t in (10_050..=30_000).step_by(50) {
            let now = Duration::from_millis(t);
            let idle = t <= 25_000;
            if t % 250 == 0 {
                let load = if !idle {
                    1_100_000
                } else if t % 1000 == 0 {
                    4000
                } else {
                    0
                };
                rc.on_socket_sample(load, false, PROBE_INTERVAL);
            }
            let delay = ((t - 10_000) / 50).min(340) as u16;
            rc.on_event(&rctl(if idle { 8976 } else { 3305 }, delay), now);
            if !idle || t % 1000 == 0 {
                rc.on_ack_delay(if idle { 9.5 } else { 6.5 }, now);
            }
            if t % 1000 == 0 {
                rc.on_rtt(if t == 27_000 { 12.9 } else { 1.6 });
                rc.on_event(&rr(t as u32, 0), now);
            }
            let decision = rc.decision(now);
            assert_eq!(decision.encoder_bps, 20_000_000, "t={t}");
            assert!(f64::from(decision.bandwidth_bps.unwrap()) * PACER_SHARE > 20e6);
        }
    }

    #[test]
    fn fast_desktop_keeps_probing_through_missing_rtt_on_advancing_reports() {
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let mut rc = RateController::new_session(cfg, None);
        light_desktop(&mut rc, 1.5, 7.4, 25_321);
        // The viewer kept advancing at ~4 fps without usable SR timing.
        // Its relative delay climbed by 128 ms in 10 s while ACKs stayed fast.
        for t in (10_050..=30_000).step_by(50) {
            let now = Duration::from_millis(t);
            if t % 250 == 0 {
                rc.on_socket_sample(12_000, false, PROBE_INTERVAL);
                rc.on_ack_delay(7.7, now);
            }
            if t % 1000 == 0 {
                rc.on_event(&rr(10_000 + (t as u32 - 10_000) / 250, 0), now);
            }
            let delay = ((t - 10_000) * 128 / 10_000).min(200) as u16;
            rc.on_event(&rctl(25_321, delay), now);
            assert!(rc.can_probe_light_traffic(now), "t={t}");
            assert_eq!(rc.target_bps(), 20_000_000, "t={t}");
        }

        // A measured slow RTT must still revoke qualification. Missing
        // timing on subsequent clean reports cannot qualify the path anew.
        rc.on_rtt(35.0);
        for t in (30_050..=35_000).step_by(50) {
            let now = Duration::from_millis(t);
            rc.on_ack_delay(7.7, now);
            rc.on_event(&rctl(3305, 200), now);
            if t % 1000 == 0 {
                rc.on_event(&rr(t as u32, 0), now);
                assert!(!rc.can_probe_light_traffic(now));
            }
        }
        assert_eq!(rc.target_bps(), 2_974_500);
    }

    #[test]
    fn light_probes_require_fast_delivery_and_respect_mode_and_cap() {
        let cfg = RateConfig::default();
        for (rtt, ack) in [(80.0, 7.0), (1.0, 35.0), (0.0, 7.0)] {
            let mut rc = RateController::new_session(cfg, None);
            light_desktop(&mut rc, rtt, ack, 3305);
            assert_eq!(rc.target_bps(), 2_974_500);
        }
        let mut low = RateController::new_session_for_mode(RateConfig::low_bandwidth(), None, true);
        light_desktop(&mut low, 1.6, 7.0, 3305);
        assert_eq!(low.target_bps(), 2_974_500);
        let mut capped = RateController::new_session(cfg.with_cap(Some(12_000_000)), None);
        light_desktop(&mut capped, 1.6, 7.0, 3305);
        assert_eq!(capped.target_bps(), 12_000_000);
    }

    #[test]
    fn light_probe_expires_without_both_fresh_reports_and_timely_acks() {
        for (rtt, ack) in [
            (None, Some(7.0)),
            (Some(1.6), None),
            (Some(80.0), Some(7.0)),
            (Some(1.6), Some(65.0)),
        ] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            light_desktop(&mut rc, 1.6, 7.0, 3305);
            assert_eq!(rc.target_bps(), 20_000_000);
            for t in (10_050..=15_000).step_by(50) {
                let now = Duration::from_millis(t);
                if t % 1000 == 0
                    && let Some(rtt) = rtt
                {
                    rc.on_rtt(rtt);
                    rc.on_event(&rr(t as u32, 0), now);
                }
                if let Some(ack) = ack {
                    rc.on_ack_delay(ack, now);
                }
                rc.on_event(&rctl(3305, 0), now);
            }
            let decision = rc.decision(Duration::from_secs(15));
            assert_eq!(decision.encoder_bps, 2_974_500);
            assert_eq!(decision.bandwidth_bps, Some(3_305_000));
        }
    }

    #[test]
    fn light_probe_yields_to_loss_queueing_and_failed_sends() {
        let ms = Duration::from_millis;
        let qualified = || {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            light_desktop(&mut rc, 1.6, 7.0, 3305);
            assert_eq!(rc.target_bps(), 20_000_000);
            rc
        };
        let mut loss = qualified();
        loss.on_rtt(1.6);
        loss.on_event(&rr(11_000, 128), ms(10_050));
        assert!(!loss.decision(ms(10_050)).allow_burst);
        assert!(loss.target_bps() < 20_000_000);

        let mut queue = qualified();
        queue.on_socket_sample(19_000_000, false, PROBE_INTERVAL);
        queue.on_event(&rctl(3305, 100), ms(10_050));
        assert!(queue.target_bps() < 20_000_000);

        let mut socket = qualified();
        socket.on_socket_sample(0, true, PROBE_INTERVAL);
        for (cause, mut rc) in [("loss", loss), ("queue", queue), ("socket", socket)] {
            for t in (10_100..=11_500).step_by(50) {
                rc.on_event(&rctl(3305, 0), ms(t));
            }
            assert!(rc.target_bps() <= 2_974_500, "{cause}");
            assert!(
                rc.decision(ms(11_500)).bandwidth_bps.unwrap() <= 3_305_000,
                "{cause}"
            );
        }
    }

    #[test]
    fn clean_motion_can_grow_past_the_light_desktop_budget() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        light_desktop(&mut rc, 1.6, 7.0, 60_000);
        for t in (10_050..=14_000).step_by(50) {
            let now = Duration::from_millis(t);
            if t % 250 == 0 {
                rc.on_socket_sample(13_000_000, false, PROBE_INTERVAL);
            }
            if t % 1000 == 0 {
                rc.on_rtt(1.6);
                rc.on_event(&rr(t as u32, 0), now);
            }
            rc.on_ack_delay(7.0, now);
            rc.on_event(&rctl(60_000, 0), now);
        }
        assert!(rc.target_bps() > 24_000_000);
    }

    #[test]
    fn mixed_signals_share_one_cut_per_rtt() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), None);
        rc.on_rtt(550.0);
        rc.on_event(&rctl(6392, 0), ms(0));
        rc.on_ack_delay(45.0, ms(0));
        // Reproduce the 13:30:22 short sample during a probe.
        rc.on_socket_sample(6_000_000, false, PROBE_INTERVAL);
        rc.on_ack_delay(45.0, ms(250));
        rc.on_socket_sample(1_912_003, false, PROBE_INTERVAL);
        rc.on_event(&rctl(6392, 13), ms(300));
        rc.on_ack_delay(141.0, ms(310));
        let before = rc.target_bps();
        rc.on_ack_delay(142.0, ms(370));
        let cut = rc.target_bps();
        assert_eq!((before, cut), (6_000_000, 4_500_000));
        let budget = rc.pacing_feedback(ms(370)).1;
        for (t, ev) in [
            (390, refresh_request()),
            (450, rr(150, 83)),
            (680, rctl(6392, 180)),
            (850, refresh_request()),
        ] {
            rc.on_event(&ev, ms(t));
            assert_eq!(rc.target_bps(), cut);
            assert_eq!(rc.pacing_feedback(ms(t)).1, budget);
        }
        rc.on_event(&rr(200, 180), ms(950));
        assert!(rc.target_bps() < cut);
    }

    #[test]
    fn receiver_queue_and_loss_cannot_stack_in_one_interval() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(30_000, 0), ms(0));
        rc.on_ack_delay(18.0, ms(0));
        rc.on_event(&rctl(30_000, 100), ms(500));
        let cut = rc.target_bps();
        assert_eq!(cut, 6_800_000);
        rc.on_event(&rr(100, 220), ms(510));
        rc.on_ack_delay(130.0, ms(550));
        rc.on_ack_delay(135.0, ms(620));
        assert_eq!(rc.target_bps(), cut);
        assert!(
            rc.pacing_feedback(ms(620)).2,
            "still suppress bursts after loss"
        );
        rc.on_event(&rr(200, 220), ms(900));
        assert!(rc.target_bps() < cut / 3);
    }

    #[test]
    fn probes_wait_for_delivery_on_a_long_path() {
        let ms = Duration::from_millis;
        for rtt in [350, 800, 1500] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            let report = rctl(3000, 0);
            rc.on_rtt(rtt as f64);
            rc.on_socket_sample(3_500_000, false, PROBE_INTERVAL);
            rc.on_event(&report, ms(2000));
            rc.on_ack_delay(rtt as f64 + 10.0, ms(2000));
            let first = rc.probe_target;
            assert!(first > rc.target);
            // ACKs for packets sent before the probe cannot justify another.
            for t in (50..=rtt).step_by(50) {
                rc.on_event(&report, ms(2000 + t));
                rc.on_ack_delay(rtt as f64 + 10.0, ms(2000 + t));
                assert_eq!(rc.probe_target, first, "RTT={rtt}, elapsed={t}");
            }
            rc.on_ack_delay(rtt as f64 + 10.0, ms(2050 + rtt));
            assert!(rc.probe_target > first);
            rc.on_socket_sample(0, false, PROBE_INTERVAL);
            rc.on_event(&report, ms(7050 + rtt));
            assert_eq!(rc.probe_target, 0.0, "idle probes must expire");
        }
    }

    #[test]
    fn direct_to_relay_and_back_tracks_new_ack_baseline() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(4_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(4000, 0), ms(0));
        rc.on_rtt(20.0);
        rc.on_event(&rr(10, 0), ms(0));
        rc.on_ack_delay(28.0, ms(50));

        // RTT and decode delay vary more than 20 ms on this path. A queued
        // last frame must not hide the earlier prompt ACK in the same interval.
        for t in (1000..=3000).step_by(50) {
            rc.on_event(&rctl(4000, 200), ms(t));
            rc.on_ack_delay(if t == 2000 { 590.0 } else { 465.0 }, ms(t));
            if t == 1000 || t == 2000 {
                rc.on_rtt(if t == 1000 { 430.0 } else { 460.0 });
                rc.on_event(&rr(t as u32, 0), ms(t));
            }
        }
        assert_eq!(rc.delay.ack_floor(), Some(0.465));
        assert!(rc.target_bps() >= 2_700_000, "{}", rc.target_bps());
        rc.on_ack_delay(29.0, ms(3100));
        assert_eq!(rc.delay.ack_floor(), Some(0.029));
    }

    #[test]
    fn sustained_queue_during_path_change_still_backs_off() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(4_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(4000, 0), ms(0));
        rc.on_rtt(20.0);
        rc.on_event(&rr(10, 0), ms(0));
        rc.on_ack_delay(28.0, ms(50));

        rc.on_rtt(430.0);
        rc.on_event(&rr(20, 0), ms(1000));
        rc.on_ack_delay(465.0, ms(1000));
        let before = rc.target_bps();
        rc.on_event(&rctl(4000, 200), ms(1010));
        rc.on_ack_delay(590.0, ms(1050));
        assert_eq!(rc.target_bps(), before);
        rc.on_ack_delay(590.0, ms(1100));
        assert!(rc.target_bps() < before);
    }

    #[test]
    fn high_latency_alone_does_not_lower_rate_or_mask_real_loss() {
        for rtt in [140, 450, 900, 1500] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            let ms = Duration::from_millis;
            let initial = rc.target_bps();
            for t in (0..=5000).step_by(50) {
                rc.on_event(&rctl(30_000, 0), ms(t));
                if t % 1000 == 0 {
                    rc.on_rtt(rtt as f64);
                    rc.on_event(&rr(100 + t as u32, 0), ms(t));
                }
                rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
                rc.on_ack_delay((rtt + 8 + (t / 50) % 9) as f64, ms(t));
                assert!(rc.target_bps() >= initial, "RTT={rtt}, t={t}");
            }
            let before = rc.target_bps();
            rc.on_event(&rr(6100, 180), ms(6000));
            let cut = rc.target_bps();
            assert!(cut < before);
            rc.on_event(&rr(6200, 180), ms(6000 + rtt / 2));
            assert_eq!(rc.target_bps(), cut);
            rc.on_event(&rr(8300, 180), ms(8200));
            assert!(rc.target_bps() < cut / 2);
        }
    }

    #[test]
    fn stable_new_rtt_replaces_obsolete_delay_floor() {
        let ms = Duration::from_millis;
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let mut rc = RateController::new_session(cfg, Some(2_500_000));
        rc.on_socket_sample(2_486_238, false, PROBE_INTERVAL);
        rc.on_event(&rctl(1760, 0), ms(0));
        rc.on_rtt(18.0);
        rc.on_event(&rr(100, 0), ms(100));
        rc.on_ack_delay(24.0, ms(200));
        for (t, ack) in [(300, 77.0), (400, 77.2), (600, 270.8), (700, 142.1)] {
            rc.on_event(&rctl(1760, if t < 600 { 7 } else { 62 }), ms(t));
            rc.on_ack_delay(ack, ms(t));
        }
        rc.on_rtt(134.0);
        rc.on_event(&rr(200, 0), ms(800));
        assert!(
            rc.delay.ack_floor().unwrap() < 0.030,
            "one spike is insufficient"
        );
        for t in (900..=4000).step_by(100) {
            rc.on_event(&rctl(1760, 170), ms(t));
            rc.on_ack_delay(142.0, ms(t));
            if t % 1000 == 800 {
                rc.on_rtt(136.0);
                rc.on_event(&rr(t as u32, 0), ms(t));
            }
        }
        assert!(rc.delay.ack_floor().unwrap() >= 0.125);
        assert!(
            rc.target_bps() >= cfg.min_bps * 7 / 10,
            "{}",
            rc.target_bps()
        );
    }

    #[test]
    fn delay_spikes_and_lost_reports_do_not_raise_the_baseline() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), None);
        rc.on_event(&rctl(2000, 0), ms(0));
        rc.on_ack_delay(24.0, ms(0));
        for (i, (rtt, loss, ack)) in [
            (18.0, 0, 24.0),
            (140.0, 0, 146.0),
            (18.0, 0, 24.0),
            (140.0, 40, 146.0),
            (142.0, 40, 146.0),
            (142.0, 0, 275.0),
            (142.0, 0, 275.0),
        ]
        .into_iter()
        .enumerate()
        {
            let t = (i as u64 + 1) * 600;
            rc.on_ack_delay(ack, ms(t - 50));
            rc.on_rtt(rtt);
            rc.on_event(&rr(t as u32, loss), ms(t));
            assert_eq!(rc.delay.ack_floor(), Some(0.024));
        }
    }

    #[test]
    fn low_bandwidth_switch_preserves_backoff() {
        let cfg = RateConfig::low_bandwidth();
        for (previous, expected) in [
            (None, 6_000_000),
            (Some(2_243_419), 2_243_419),
            (Some(850_000), cfg.min_bps),
        ] {
            let rc = RateController::new_session_for_mode(cfg, previous, true);
            assert_eq!(rc.target_bps(), expected);
        }
        let normal =
            RateController::new_session_for_mode(RateConfig::default(), Some(2_243_419), false);
        assert_eq!(normal.target_bps(), RESUME_FLOOR_BPS);
    }

    fn packet_feedback(t: u16, packets: u16, idle_ms: u16) -> RtcpEvent {
        let mut event = rctl(60_000, 0);
        let RtcpEvent::RateControl { data, .. } = &mut event else {
            unreachable!()
        };
        data[10..12].copy_from_slice(&idle_ms.to_be_bytes());
        data[12..14].copy_from_slice(&t.to_be_bytes());
        data[16..18].copy_from_slice(&packets.to_be_bytes());
        event
    }

    #[test]
    fn stalled_delivery_slows_wire_before_rr_and_releases_on_progress() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
        rc.on_rtt(130.0);
        rc.on_event(&rr(30299, 0), ms(1000));
        rc.on_event(&packet_feedback(1000, 4076, 0), ms(1000));
        rc.on_event(&packet_feedback(1050, 4095, 0), ms(1050));
        rc.on_ack_delay(140.0, ms(1050));
        for dt in (50..=450).step_by(50) {
            rc.on_event(
                &packet_feedback(1050 + dt, 4095, dt),
                ms(1050 + u64::from(dt)),
            );
        }
        let (target, wire, limited) = rc.pacing_feedback(ms(1500));
        assert!(limited && wire > 0 && wire <= 500_000, "wire={wire}");
        assert!(target >= 8_000_000, "stall must not charge a loss cut");
        assert!(rc.last_loss_cut.is_none());
        // A delayed report cannot release the brake. A real counter wrap can.
        rc.on_event(&packet_feedback(1200, 4020, 0), ms(1510));
        assert_eq!(rc.pacing_feedback(ms(1510)).1, wire);
        rc.on_event(&packet_feedback(1550, 0, 0), ms(1550));
        assert!(rc.pacing_feedback(ms(1550)).1 >= 8_000_000);
    }

    #[test]
    fn packet_progress_and_high_rtt_are_independent_of_frame_ack_frequency() {
        let ms = Duration::from_millis;
        for rtt in [130, 850] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            rc.on_rtt(rtt as f64);
            rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
            for t in (50..=1000).step_by(50) {
                rc.on_event(&packet_feedback(t, t, 0), ms(u64::from(t)));
                assert!(!rc.pacing_feedback(ms(u64::from(t))).2);
            }
            // During a path change the feedback can be delayed by a full RTT.
            if rtt == 850 {
                for t in (1050..=1650).step_by(50) {
                    rc.on_event(&packet_feedback(t, 1000, t - 1000), ms(u64::from(t)));
                    assert!(!rc.pacing_feedback(ms(u64::from(t))).2);
                }
            }
        }
    }

    #[test]
    fn idle_stale_and_unsupported_packet_feedback_cannot_pin_the_pacer() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
        // No functioning counter yet.
        for t in (50..=500).step_by(50) {
            rc.on_event(&packet_feedback(t, 0, t), ms(u64::from(t)));
            assert!(!rc.pacing_feedback(ms(u64::from(t))).2);
        }
        rc.on_event(&packet_feedback(550, 10, 0), ms(550));
        rc.on_socket_sample(0, false, PROBE_INTERVAL);
        rc.on_event(&packet_feedback(800, 10, 250), ms(800));
        assert!(!rc.pacing_feedback(ms(800)).2);
        rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
        rc.on_event(&packet_feedback(850, 20, 0), ms(850));
        rc.on_event(&packet_feedback(1050, 20, 200), ms(1050));
        assert!(rc.pacing_feedback(ms(1050)).2);
        assert!(!rc.pacing_feedback(ms(1400)).2, "no new stall evidence");
        rc.on_event(&packet_feedback(1450, 20, 600), ms(1450));
        rc.on_ack_delay(100.0, ms(1460));
        assert!(!rc.pacing_feedback(ms(1460)).2);
    }

    #[test]
    fn major_loss_limits_the_rate_actually_sent() {
        let ms = Duration::from_millis;
        let mut rc =
            RateController::new_session(RateConfig::default().with_pixels(2752 * 2064), None);
        rc.on_event(&rctl(60_000, 0), ms(0));
        rc.on_event(&rr(30445, 0), ms(1000));
        // 18:46:17. A 30% cut from the nominal target still allowed
        // several times the amount of video actually on the wire.
        for rate in [2_000_000, 2_100_000, 1_900_000, 1_976_000] {
            rc.on_socket_sample(rate, false, PROBE_INTERVAL);
        }
        rc.on_event(&rctl(60_000, 0), ms(1950));
        rc.on_event(&rr(30768, 200), ms(2000));
        assert!(rc.pacing_feedback(ms(2000)).1 <= 2_100_000);
        assert!(rc.target_bps() >= 1_000_000);
    }

    #[test]
    fn one_clean_interval_between_large_losses_does_not_restore_the_old_rate() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), Some(3_000_000));
        rc.on_event(&rctl(3944, 0), ms(0));
        rc.on_event(&rr(36194, 0), ms(1000));
        rc.on_socket_sample(3_050_000, false, PROBE_INTERVAL);
        rc.on_ack_delay(138.0, ms(1900));
        rc.on_event(&rctl(3944, 0), ms(1950));
        rc.on_event(&rr(36561, 215), ms(2000));
        let cut = rc.target_bps();
        rc.on_event(&rctl(3944, 0), ms(2950));
        rc.on_event(&rr(36817, 0), ms(3000));
        rc.on_ack_delay(138.0, ms(3080));
        rc.on_event(&refresh_request(), ms(3350));
        rc.on_ack_delay(138.0, ms(3570));
        assert_eq!(rc.target_bps(), cut);
        rc.on_event(&rr(37018, 1), ms(4000));
        rc.on_event(&rr(37390, 198), ms(5000));
        assert!(rc.target_bps() < cut);
    }

    fn drag_loss() -> RateController {
        // 12:34:13 trace: the preceding second ran at ~2.4 Mbps on the wire,
        // but the final socket sample before the RR was only 967 kbps.
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), Some(2_500_000));
        rc.on_rtt(123.0);
        rc.on_event(&rr(52_725, 0), ms(0));
        rc.on_event(&rctl(1744, 0), ms(0));
        rc.on_socket_sample(2_400_000, false, PROBE_INTERVAL);
        rc.on_event(
            &RtcpEvent::SliceLoss {
                ssrc: 1,
                media_ssrc: 2,
            },
            ms(623),
        );
        rc.on_event(&rctl(1376, 22), ms(650));
        rc.on_ack_delay(131.0, ms(853));
        rc.on_socket_sample(967_141, false, PROBE_INTERVAL);
        assert_eq!(rc.target_bps(), 1_238_400);
        rc.on_event(&rr(52_975, 220), ms(1000)); // 215 of 250 packets
        rc
    }

    #[test]
    fn isolated_drag_loss_limits_cut_then_recovers_on_clean_delivery() {
        let ms = Duration::from_millis;
        let mut rc = drag_loss();
        let cut = rc.target_bps();
        assert!((866_880..=928_800).contains(&cut), "target {cut}");
        assert!(rc.pacing_feedback(ms(1000)).1 >= 1_376_000 * 7 / 10);
        rc.on_socket_sample(1_050_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(1376, 10), ms(1950));
        rc.on_event(&rr(53_100, 0), ms(2000));
        assert_eq!(rc.target_bps(), cut, "report alone cannot restore the rate");
        rc.on_ack_delay(132.0, ms(2010));
        assert!(rc.target_bps() > cut && rc.target_bps() <= cut * 5 / 4 + 1);
        rc.on_socket_sample(1_200_000, false, PROBE_INTERVAL);
        rc.on_ack_delay(132.0, ms(2260));
        assert!(
            rc.target_bps() <= 1_000_000,
            "one clean interval only restores the floor"
        );
        rc.on_event(&rctl(1376, 10), ms(2950));
        rc.on_event(&rr(53_225, 0), ms(3000));
        rc.on_ack_delay(132.0, ms(3010));
        assert_eq!(rc.target_bps(), 1_238_400);
    }

    #[test]
    fn faster_resume_needs_fresh_feedback_busy_sender_and_timely_acks() {
        let ms = Duration::from_millis;
        for (estimate, delay, load, failed, ack_ms) in [
            (0, 0, 1_050_000, false, 132.0),      // no estimate
            (1376, 100, 1_050_000, false, 132.0), // queued
            (1376, 0, 100_000, false, 132.0),     // idle
            (1376, 0, 1_050_000, true, 132.0),    // failed socket
            (1376, 0, 1_050_000, false, 200.0),   // late ACK
        ] {
            let mut rc = drag_loss();
            let cut = rc.target_bps();
            rc.on_socket_sample(load, failed, PROBE_INTERVAL);
            rc.on_event(&rr(53_100, 0), ms(2000));
            rc.on_event(&rctl(estimate, delay), ms(2950));
            rc.on_event(&rr(53_225, 0), ms(3000));
            rc.on_ack_delay(ack_ms, ms(3010));
            // Ordinary probing is still allowed on a timely ACK.
            assert!(rc.target_bps() <= cut * 9 / 8 + 1);
        }
    }

    #[test]
    fn old_video_acks_and_receiver_queue_share_the_same_backoff() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), Some(2_500_000));
        rc.on_socket_sample(3_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(2960, 0), ms(0));
        rc.on_event(&rctl(2960, 0), ms(3000));
        rc.on_ack_delay(2510.0, ms(3000));
        for t in [3700, 5000, 5900] {
            rc.on_event(&rctl(2960, 19), ms(t));
        }
        let before = rc.target_bps();
        assert_eq!(before, 2_997_000);
        rc.on_ack_delay(5379.0, ms(5900));
        rc.on_ack_delay(5479.0, ms(6000));
        let cut = rc.target_bps();
        assert_eq!(cut, (before * 3).div_ceil(4));

        // Five high queue reports followed the ACK cut within two seconds.
        // A short RTCP round trip does not prove the video backlog drained.
        rc.on_rtt(148.0);
        rc.on_event(&rr(25652, 0), ms(6527));
        for (t, queue) in [
            (6527, 665),
            (6861, 981),
            (7278, 1299),
            (7612, 1299),
            (7939, 1299),
        ] {
            rc.on_event(&rctl(3168, queue), ms(t));
            assert_eq!(rc.target_bps(), cut);
        }
        // A delayed ACK cannot cause a second cut even after the hold expires.
        rc.on_event(&rctl(3168, 0), ms(11450));
        rc.on_event(&rctl(3168, 35), ms(11500));
        rc.on_ack_delay(10500.0, ms(11500));
        rc.on_ack_delay(10510.0, ms(11560));
        assert_eq!(rc.target_bps(), cut);
    }

    #[test]
    fn delayed_frames_cannot_trigger_a_train_of_queue_cuts() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::low_bandwidth(), Some(3_000_000));
        rc.on_socket_sample(3_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(4000, 0), ms(0));
        rc.on_ack_delay(2510.0, ms(3000));
        rc.on_rtt(148.0);
        rc.on_event(&rr(24998, 0), ms(5500));
        rc.on_event(&rctl(4000, 0), ms(5900));
        rc.on_ack_delay(5479.0, ms(6000));
        // The 14:07:30 burst. Feedback is arriving, but it still describes
        // frames sent many seconds before the encoder's first reduction.
        rc.on_event(&rctl(4000, 665), ms(6527));
        let cut = rc.target_bps();
        assert!(cut < 3_000_000);
        for (t, queue) in [(6861, 981), (7278, 1299), (7612, 1299), (7939, 1299)] {
            rc.on_event(&rctl(4000, queue), ms(t));
            rc.on_ack_delay(t as f64 * 0.9, ms(t));
            rc.on_ack_delay(t as f64 * 0.9 + 40.0, ms(t + 60));
            assert_eq!(rc.target_bps(), cut, "repeated cut at {t} ms");
        }

        // Fresh delivery on the faster path releases the hold early.
        rc.on_event(&rctl(4000, 0), ms(8000));
        rc.on_rtt(150.0);
        rc.on_event(&rr(25652, 0), ms(8100));
        let before = rc.target_bps();
        rc.on_ack_delay(165.0, ms(8110));
        assert!(rc.target_bps() > before);
        assert!(rc.target_bps() <= 3_000_000);
        rc.on_ack_delay(7800.0, ms(8300)); // reordered after fresh delivery
        rc.on_event(&rctl(4000, 250), ms(8500));
        assert!(rc.target_bps() < before);
    }

    #[test]
    fn queue_hold_expires_without_acks_and_does_not_mask_loss() {
        let ms = Duration::from_millis;
        for loss in [false, true] {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            rc.on_event(&rctl(20_000, 0), ms(0));
            rc.on_ack_delay(6500.0, ms(7000));
            rc.on_event(&rctl(20_000, 600), ms(7000));
            let cut = rc.target_bps();
            rc.on_event(&rctl(20_000, 700), ms(7500));
            assert_eq!(rc.target_bps(), cut);
            if loss {
                rc.on_event(&rr(200, 100), ms(7600));
            } else {
                rc.on_event(&rctl(20_000, 800), ms(8800));
                rc.on_event(&rctl(20_000, 900), ms(9100));
                rc.on_event(&rctl(20_000, 1200), ms(14000));
            }
            assert!(rc.target_bps() < cut);
        }
    }

    #[test]
    fn reordered_reports_cannot_pollute_rtt_even_after_a_gap() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_event(&rctl(20_000, 0), ms(0));
        rc.on_rtt(150.0);
        rc.on_event(&rr(28090, 0), ms(100));
        let before = rc.target_bps();
        for (t, seq) in [(500, 28090), (4200, 25652)] {
            rc.on_rtt(11502.0);
            rc.on_event(&rr(seq, 245), ms(t));
            assert_eq!(rc.path_rtt(ms(t)), ms(150));
            assert_eq!(rc.target_bps(), before);
            assert!(rc.last_loss_cut.is_none());
        }
        rc.on_rtt(160.0);
        rc.on_event(&rr(28214, 128), ms(4300));
        assert!(rc.target_bps() < before);
    }

    #[test]
    fn receiver_clock_wrap_and_reordering_do_not_reapply_old_estimates() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let timed = |clock: u16, bwe, queue| {
            let mut event = rctl(bwe, queue);
            let RtcpEvent::RateControl { data, .. } = &mut event else {
                unreachable!()
            };
            data[12..14].copy_from_slice(&clock.to_be_bytes());
            event
        };
        rc.on_event(&timed(65500, 5000, 0), ms(0));
        rc.on_event(&timed(20, 4000, 0), ms(55));
        let before = rc.target_bps();
        assert_eq!(before, 3_600_000);
        rc.on_event(&timed(20, 4000, 0), ms(600));
        rc.on_event(&timed(65520, 800, 1200), ms(800));
        assert_eq!(rc.target_bps(), before);
        assert_eq!(rc.pacing_feedback(ms(800)).1, 4_000_000);
        assert!(!rc.fresh_feedback(ms(1100)));
        // After half the clock period the ordering is ambiguous.
        rc.on_event(&timed(45000, 2000, 0), ms(44000));
        assert_eq!(rc.target_bps(), 1_800_000);
    }

    #[test]
    fn duplicate_and_reordered_reports_do_not_confirm_loss() {
        let ms = Duration::from_millis;
        let mut rc = drag_loss();
        let cut = rc.target_bps();
        rc.on_event(&rr(52_975, 220), ms(1500));
        rc.on_event(&rr(52_930, 220), ms(1800));
        assert_eq!(rc.target_bps(), cut);
        rc.on_event(&rr(53_100, 220), ms(2000));
        assert!(
            rc.target_bps() < cut / 3,
            "sustained severe loss still cuts"
        );
    }

    #[test]
    fn reordered_tile_list_and_sequence_wrap_still_confirm_new_loss() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(8_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(20_000, 0), ms(0));
        let tile = |ssrc, highest_seq| ReportBlock {
            ssrc,
            highest_seq,
            fraction_lost: 220,
            ..Default::default()
        };
        let reports = |blocks| RtcpEvent::ReceiverReport { ssrc: 1, blocks };
        rc.on_event(&reports(vec![tile(2, 10), tile(3, u32::MAX)]), ms(100));
        let cut = rc.target_bps();
        assert!(cut >= 5_600_000);
        rc.on_event(&reports(vec![tile(3, u32::MAX), tile(2, 10)]), ms(500));
        assert_eq!(rc.target_bps(), cut);
        rc.on_event(&reports(vec![tile(3, 5), tile(2, 20)]), ms(900));
        assert!(rc.target_bps() < cut / 3);
    }

    #[test]
    fn clean_report_or_gap_breaks_the_loss_streak() {
        let ms = Duration::from_millis;
        for gap in [false, true] {
            let mut rc = drag_loss();
            let cut = rc.target_bps();
            if !gap {
                rc.on_event(&rr(53_000, 0), ms(1600));
            }
            rc.on_event(&rr(53_100, 220), ms(if gap { 4100 } else { 2100 }));
            assert!(rc.target_bps() >= cut * 7 / 10);
            assert!(rc.target_bps() < cut);
        }
    }

    #[test]
    fn advancing_reports_can_slowly_recover_a_stalled_stream() {
        let ms = Duration::from_millis;
        let cfg = RateConfig::default().with_pixels(2752 * 2064);
        let mut rc = RateController::new_session(cfg, None);
        rc.on_rtt(125.0);
        rc.on_socket_sample(3_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rctl(3048, 30), ms(0));
        rc.on_ack_delay(125.0, ms(0));
        rc.on_event(&rr(9, 224), ms(100));
        rc.on_event(&rr(10, 224), ms(400));
        let cut = rc.target_bps();
        assert!(cut < 300_000);
        // No more frame ACKs. Video packets still reach the receiver.
        for i in 1..=24 {
            let now = ms(1000 * i);
            let budget = rc.pacing_feedback(now).1;
            rc.on_socket_sample(budget * 9 / 10, false, PROBE_INTERVAL);
            rc.on_event(&rctl(3048, 30), now);
            let before = rc.target_bps();
            rc.on_event(&rr(10 + i as u32 * 30, 0), now);
            if i <= 2 {
                assert_eq!(rc.target_bps(), cut);
            } else if before < cfg.min_bps {
                assert!(rc.target_bps() > before, "report {i}");
                assert!(rc.target_bps() <= before * 9 / 8 + 1);
            }
            assert!(rc.target_bps() <= cfg.min_bps);
        }
        assert_eq!(rc.target_bps(), cfg.min_bps);
        // A high estimate cannot build up a hidden ramp behind the cut.
        for t in (24_050..24_500).step_by(50) {
            rc.on_event(&rctl(60_000, 30), ms(t));
            let d = rc.decision(ms(t));
            assert_eq!(d.encoder_bps, cfg.min_bps);
            assert_eq!(d.pacing_base_bps, cfg.min_bps);
        }
        // Only a matched frame ACK can return to ordinary ramping.
        rc.on_ack_delay(125.0, ms(24_500));
        assert_eq!(rc.target_bps(), cfg.min_bps);
        rc.on_event(&rctl(6000, 30), ms(25_000));
        assert!(rc.target_bps() > cfg.min_bps);
    }

    #[test]
    fn stalled_stream_requires_fresh_clean_delivery() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_event(&rctl(2000, 30), ms(0));
        rc.on_ack_delay(125.0, ms(0));
        rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
        rc.on_event(&rr(99, 224), ms(100));
        rc.on_event(&rr(100, 224), ms(400));
        let cut = rc.target_bps();
        for (i, (seq, loss, delay, load, failed)) in [
            (110, 0, 30, 220_000, false),  // baseline after a long gap
            (110, 0, 30, 220_000, false),  // duplicate
            (109, 0, 30, 220_000, false),  // reordered
            (110, 0, 30, 220_000, false),  // still a duplicate
            (120, 1, 30, 220_000, false),  // even minor loss blocks recovery
            (130, 0, 200, 220_000, false), // queue building
            (140, 0, 30, 20_000, false),   // idle
            (150, 0, 30, 220_000, true),   // local failure
        ]
        .into_iter()
        .enumerate()
        {
            let now = ms(5000 + 500 * i as u64);
            rc.on_socket_sample(load, failed, PROBE_INTERVAL);
            rc.on_event(&rctl(329, delay), now);
            rc.on_event(&rr(seq, loss), now);
            assert_eq!(rc.target_bps(), cut, "seq={seq}");
        }
        rc.on_socket_sample(220_000, false, PROBE_INTERVAL);
        rc.on_event(&rr(160, 0), ms(10_000)); // stale estimate
        assert_eq!(rc.target_bps(), cut);
        rc.on_event(&rctl(329, 30), ms(10_500));
        rc.on_event(&rr(170, 0), ms(10_500));
        assert!(rc.target_bps() > cut);
        rc.on_socket_sample(260_000, false, PROBE_INTERVAL);
        rc.on_event(&rr(180, 0), ms(10_700));
        assert_eq!(rc.rr_recoveries(), 1);
        rc.on_ack_delay(125.0, ms(11_400));
        rc.on_event(&rctl(329, 30), ms(11_500));
        rc.on_event(&rr(190, 0), ms(11_500));
        assert_eq!(rc.rr_recoveries(), 1);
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
        rc.grow(
            Duration::from_secs(3),
            Growth::Ramp {
                ceiling: 60_000_000.0,
                fast: true,
                dt: 1.0,
            },
        );
        assert_eq!(rc.target as u32, 8_000_000);
    }

    #[test]
    fn local_frames_cannot_lift_an_existing_stall() {
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        rc.on_socket_sample(2_000_000, false, PROBE_INTERVAL);
        rc.on_event(&packet_feedback(100, 100, 0), ms(100));
        rc.on_event(&packet_feedback(150, 115, 0), ms(150));
        rc.on_event(&packet_feedback(350, 115, 200), ms(350));
        assert!(rc.delivery_stalled(ms(350)));
        rc.expect_frame_until(ms(850));
        rc.on_event(&packet_feedback(400, 115, 250), ms(400));
        assert!(rc.delivery_stalled(ms(400)));
        rc.on_event(&packet_feedback(450, 118, 0), ms(450));
        assert!(!rc.delivery_stalled(ms(450)));
    }

    #[test]
    fn slow_frame_grace_matches_marionette_and_cannot_mask_an_outage() {
        use crate::hp::stream::FramePolicy;
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let mut frames = FramePolicy::default();
        rc.on_socket_sample(550_000, false, PROBE_INTERVAL);
        rc.on_rtt(125.0);
        rc.on_event(&rr(29111, 0), ms(3260));
        rc.on_event(&packet_feedback(3900, 2385, 0), ms(3900));
        rc.on_event(&packet_feedback(3950, 2396, 0), ms(3950));
        // 19:14:44. An RR advanced midway through frame 1731 while
        // RCTL reported progress in whole-frame increments of 11,16,26.
        for (start, bytes, packets, t, idle) in [
            (3979, 18_925, 2396, 4110, 182),
            (4271, 29_999, 2407, 4310, 187),
            (4271, 29_999, 2423, 4419, 0),
            (4271, 29_999, 2423, 4663, 244),
            (4823, 27_808, 2449, 5219, 233),
        ] {
            if t != 4419 && t != 4663 {
                frames.begin(ms(start), bytes, 560_803, 30, false);
                rc.expect_frame_until(frames.expected_finish);
            }
            rc.on_event(&packet_feedback(t, packets, idle), ms(t.into()));
            assert!(!rc.delivery_stalled(ms(t.into())));
            if t == 4110 {
                rc.on_event(&rr(29172, 0), ms(4261));
                assert_eq!(rc.packet_progress, Some(ms(4261)));
            }
        }
        // No further delivery despite new local work.
        for t in (5269..=5969).step_by(50) {
            rc.expect_frame_until(ms(u64::from(t) + 500));
            rc.on_event(&packet_feedback(t, 2449, t - 5219), ms(t.into()));
        }
        assert_eq!(rc.pacing_feedback(ms(5969)).1, STALL_BWE_BPS);
        rc.on_event(&rr(29220, 0), ms(6000));
        assert!(!rc.delivery_stalled(ms(6000)));
    }

    #[test]
    fn variable_link_holds_the_trough_and_recovers_via_probes() {
        let mut rc =
            RateController::new_session(RateConfig::default().with_pixels(2752 * 2064), None);
        for i in 0..120 {
            let now = PROBE_INTERVAL * i;
            let rate = if i >= 48 {
                10_000
            } else if i % 8 < 4 {
                500
            } else {
                2000
            };
            let before = rc.target_bps();
            rc.on_socket_sample(before, false, PROBE_INTERVAL);
            rc.on_event(&rctl(rate, 0), now);
            rc.on_ack_delay(200.0, now);
            if (12..48).contains(&i) {
                let (target, wire, _) = rc.pacing_feedback(now);
                assert_eq!(target, 380_000, "sample {i}");
                assert_eq!(wire, u32::from(rate) * 1000);
            }
            if i >= 48 {
                assert!(rc.target_bps() <= before * 3 / 2 + 1, "step at {i}");
            }
        }
        assert!(rc.target_bps() > 3_000_000);
    }

    #[test]
    fn transient_hint_does_not_starve_the_pacer_but_loss_still_cuts() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        for i in 0..16 {
            rc.on_socket_sample(rc.target_bps(), false, PROBE_INTERVAL);
            rc.on_event(
                &rctl(if i % 8 < 4 { 500 } else { 2000 }, 0),
                PROBE_INTERVAL * i,
            );
        }
        let now = Duration::from_secs(4);
        rc.on_event(&rctl(41, 0), now);
        assert_eq!(rc.pacing_feedback(now), (380_000, 500_000, false));
        rc.on_event(&rr(1200, 128), now);
        let (target, wire, limited) = rc.pacing_feedback(now);
        assert!(limited && wire < 500_000 && target < 380_000);
        assert!(f64::from(target) <= f64::from(wire) * ENCODER_SHARE + 1.0);
    }

    #[test]
    fn idle_desktops_and_socket_failures_do_not_teach_a_low_capacity() {
        let mut rc = RateController::new_session(RateConfig::default(), None);
        for i in 0..40 {
            rc.on_socket_sample(
                if i % 2 == 0 { 10_000 } else { 8_000_000 },
                i % 2 == 1,
                PROBE_INTERVAL,
            );
            rc.on_event(
                &rctl(if i % 8 < 4 { 500 } else { 2000 }, 0),
                PROBE_INTERVAL * i,
            );
            assert_eq!(rc.sustainable.limit(PROBE_INTERVAL * i), None);
        }
    }

    fn after_variable_link(feedback: bool, load_percent: u32) -> RateController {
        let mut rc =
            RateController::new_session(RateConfig::default().with_pixels(2752 * 2064), None);
        for i in 0..=288 {
            let now = PROBE_INTERVAL * i;
            let before = rc.target_bps();
            let load = if i < 48 {
                before
            } else {
                before * load_percent / 100
            };
            rc.on_socket_sample(load, false, PROBE_INTERVAL);
            if i < 48 {
                rc.on_event(&rctl(if i % 8 < 4 { 500 } else { 2000 }, 0), now);
            } else if feedback {
                rc.on_event(&rctl(10_000, 0), now);
            }
            if i % 4 == 0 {
                rc.on_rtt(25.0);
                rc.on_event(&rr(i * 10, 0), now);
            }
            rc.on_ack_delay(25.0, now);
            if i == 47 {
                assert_eq!(rc.target_bps(), 380_000);
            } else if i >= 48 {
                assert!(
                    rc.target_bps() <= before * 3 / 2 + 1,
                    "unbounded step at {i}"
                );
            }
        }
        rc
    }

    #[test]
    fn recovery_after_troughs_without_more_rctl() {
        let rc = after_variable_link(false, 100);
        assert!(
            rc.target_bps() >= rc.cfg.min_bps,
            "stuck at {}",
            rc.target_bps()
        );
    }

    #[test]
    fn recovery_after_troughs_uses_video_load_and_ignores_idle() {
        let rc = after_variable_link(true, 85);
        assert!(
            rc.target_bps() >= rc.cfg.min_bps,
            "stuck at {}",
            rc.target_bps()
        );
        assert_eq!(after_variable_link(true, 10).target_bps(), 380_000);
    }
}
