//! Sender-side rate control driven by the receiver's RTCP feedback.
//!
//! The viewer runs its own bandwidth estimator and reports it in RTCP APP `RCTL` packets
//! about every 50 ms. This controller follows that estimate,
//! backs off on queueing delay (OWRD) growth and keyframe-request bursts, and ramps up
//! slowly otherwise.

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
const FALLBACK_RAMP_HOLD: Duration = Duration::from_secs(1);
/// Hold upward probing longer after actual packet loss (SLI/RR) so policed relays settle cleanly.
const LOSS_RAMP_HOLD: Duration = Duration::from_millis(2500);
/// Suppress aggressive 35%/s fast-ramp after packet loss proves RCTL BWE overestimates a policer.
const LOSS_FAST_RAMP_COOLDOWN: Duration = Duration::from_secs(15);
/// Smaller target changes are not reported, so the encoder is not reconfigured constantly.
const REPORT_STEP: f64 = 0.05;

pub struct RateController {
    cfg: RateConfig,
    target: f64,
    reported: f64,
    seen_rctl: bool,
    fallback_max: f64,
    tx_bps: Option<f64>,
    last_feedback: Option<Duration>,
    last_decrease: Option<Duration>,
    last_loss_cut: Option<Duration>,
    last_fallback_ramp: Option<Duration>,
    firs: VecDeque<Duration>,
    slis: VecDeque<Duration>,
    owrd_samples: VecDeque<(Duration, f64)>,
    ack_ewma: Option<f64>,
    last_ack_sample: Option<Duration>,
    ack_samples: VecDeque<(Duration, f64)>,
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
            fallback_max,
            tx_bps: None,
            last_feedback: None,
            last_decrease: None,
            last_loss_cut: None,
            last_fallback_ramp: None,
            firs: VecDeque::new(),
            slis: VecDeque::new(),
            owrd_samples: VecDeque::new(),
            ack_ewma: None,
            last_ack_sample: None,
            ack_samples: VecDeque::new(),
            rtt_ewma: None,
        }
    }

    pub fn target_bps(&self) -> u32 {
        self.reported as u32
    }

    /// Feeds measured wire transmit bitrate so an idle desktop cannot inflate `target_bps`
    /// to 54 Mbps without proving the network path carries sustained traffic.
    pub fn on_tx_rate(&mut self, sent_bps: u32) {
        let sample = f64::from(sent_bps);
        self.tx_bps = Some(match self.tx_bps {
            Some(prev) if sample >= prev => sample,
            Some(prev) => prev * 0.5 + sample * 0.5,
            None => sample,
        });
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
                        let factor = (1.0 - f64::from(avg_loss) / 256.0)
                            .clamp(FIR_FACTOR, DECREASE_FACTOR);
                        self.loss_backoff(factor, now);
                    } else if !self.seen_rctl
                        && self.ack_queueing().is_none_or(|q| q < QUEUE_LOW)
                    {
                        self.fallback_ramp(now);
                    }
                }
            }
            _ => return None,
        }
        self.report()
    }

    /// Feeds one matched `DON_ACK` send-to-ack delay in milliseconds for clients that omit `RCTL`.
    pub fn on_ack_delay(&mut self, delay_ms: f64, now: Duration) -> Option<u32> {
        if self.seen_rctl || !delay_ms.is_finite() || delay_ms < 0.0 {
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
        while self
            .ack_samples
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) > OWRD_FLOOR_WINDOW)
        {
            self.ack_samples.pop_front();
        }
        self.ack_samples.push_back((now, delay));
        self.ack_ewma = Some(match self.ack_ewma {
            Some(prev) => prev * 0.75 + delay * 0.25,
            None => delay,
        });
        let Some(queueing) = self.ack_queueing() else {
            return None;
        };
        if queueing > QUEUE_HIGH {
            self.fallback_backoff(now);
        } else if queueing < QUEUE_LOW {
            self.fallback_ramp(now);
        }
        self.report()
    }

    fn on_feedback(&mut self, fb: &RateFeedback, now: Duration) {
        self.seen_rctl = true;
        let dt = self
            .last_feedback
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_feedback = Some(now);

        while self
            .owrd_samples
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) > OWRD_FLOOR_WINDOW)
        {
            self.owrd_samples.pop_front();
        }
        self.owrd_samples.push_back((now, fb.owrd));
        let floor = self
            .owrd_samples
            .iter()
            .map(|&(_, d)| d)
            .fold(f64::INFINITY, f64::min);
        let queueing = fb.owrd - floor;

        let ceiling = if fb.bwe_bps == 0 {
            f64::from(self.cfg.max_bps)
        } else {
            (f64::from(fb.bwe_bps) * BWE_HEADROOM)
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

    fn ramp_ceiling(&self, ceiling: f64) -> f64 {
        self.tx_bps.map_or(ceiling, |tx| {
            (tx * 2.0).max(f64::from(IDLE_RAMP_CAP_BPS)).min(ceiling)
        })
    }

    fn adjust(&mut self, ceiling: f64, has_bwe: bool, queueing: f64, dt: f64, now: Duration) {
        while self
            .slis
            .front()
            .is_some_and(|&t| now.saturating_sub(t) > SLI_BURST_WINDOW)
        {
            self.slis.pop_front();
        }
        let gap = self.min_decrease_gap();
        if queueing > QUEUE_HIGH || ceiling < self.target {
            if self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= gap)
            {
                self.decrease_to((self.target * DECREASE_FACTOR).min(ceiling), now);
            }
        } else if queueing < QUEUE_LOW
            && self.slis.is_empty()
            && self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= FALLBACK_RAMP_HOLD)
            && self
                .last_loss_cut
                .is_none_or(|t| now.saturating_sub(t) >= LOSS_RAMP_HOLD)
        {
            let ramp_cap = self.ramp_ceiling(ceiling);
            if self.target < ramp_cap {
                let recent_loss = self
                    .last_loss_cut
                    .is_some_and(|t| now.saturating_sub(t) < LOSS_FAST_RAMP_COOLDOWN);
                let ramp = if has_bwe && !recent_loss && self.target < ceiling * 0.5 {
                    FAST_RAMP_PER_SEC
                } else {
                    RAMP_PER_SEC
                };
                self.target = (self.target * (1.0 + ramp * dt)).min(ramp_cap);
            }
        }
        self.clamp();
    }

    fn on_keyframe_request(&mut self, now: Duration) {
        // The receiver sends one FIR per tile and repeats every ~250 ms while waiting for an IDR.
        let same_event = self.fir_same_event_gap();
        if self
            .firs
            .back()
            .is_some_and(|&t| now.saturating_sub(t) < same_event)
        {
            return;
        }
        while self
            .firs
            .front()
            .is_some_and(|&t| now.saturating_sub(t) > FIR_WINDOW)
        {
            self.firs.pop_front();
        }
        self.firs.push_back(now);
        if self.firs.len() >= FIR_BURST {
            self.firs.clear();
            let gap = self.min_decrease_gap();
            if self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= gap)
            {
                self.decrease_to(self.target * FIR_FACTOR, now);
                self.clamp();
                tracing::debug!(target_kbps = (self.target / 1e3).round(), "FIR burst cut");
            }
        }
    }

    fn on_sli_rctl(&mut self, now: Duration) {
        let same_event = self.sli_same_event_gap();
        if self
            .slis
            .back()
            .is_some_and(|&t| now.saturating_sub(t) < same_event)
        {
            return;
        }
        while self
            .slis
            .front()
            .is_some_and(|&t| now.saturating_sub(t) > SLI_BURST_WINDOW)
        {
            self.slis.pop_front();
        }
        self.slis.push_back(now);
        if self.slis.len() >= SLI_BURST {
            // Keep the newest SLI in the window so ongoing 1/sec loss continues stepping down
            // instead of ignoring every odd SLI and ramping upward into a policed relay.
            while self.slis.len() >= SLI_BURST {
                self.slis.pop_front();
            }
            let gap = self.min_decrease_gap();
            if self
                .last_decrease
                .is_none_or(|t| now.saturating_sub(t) >= gap)
            {
                self.decrease_to(self.target * FIR_FACTOR, now);
                self.last_loss_cut = Some(now);
                self.clamp();
                tracing::debug!(target_kbps = (self.target / 1e3).round(), "SLI burst cut");
            }
        }
    }

    fn ack_queueing(&self) -> Option<f64> {
        if self.ack_samples.len() < ACK_MIN_SAMPLES {
            return None;
        }
        let ewma = self.ack_ewma?;
        let floor = self
            .ack_samples
            .iter()
            .map(|&(_, d)| d)
            .fold(f64::INFINITY, f64::min);
        Some(ewma - floor)
    }

    fn fallback_backoff(&mut self, now: Duration) {
        self.loss_backoff(DECREASE_FACTOR, now);
    }

    fn loss_backoff(&mut self, factor: f64, now: Duration) {
        let gap = self.min_decrease_gap();
        if self
            .last_decrease
            .is_none_or(|t| now.saturating_sub(t) >= gap)
        {
            self.decrease_to(self.target * factor, now);
            if self.seen_rctl {
                self.last_loss_cut = Some(now);
            }
            self.clamp();
        }
    }

    fn fallback_ramp(&mut self, now: Duration) {
        if self
            .last_decrease
            .is_some_and(|t| now.saturating_sub(t) < FALLBACK_RAMP_HOLD)
        {
            self.last_fallback_ramp = Some(now);
            return;
        }
        let dt = self
            .last_fallback_ramp
            .map_or(0.0, |t| now.saturating_sub(t).as_secs_f64().min(1.0));
        self.last_fallback_ramp = Some(now);
        let ceiling = self.fallback_max.min(f64::from(self.cfg.max_bps));
        let ramp_cap = self.ramp_ceiling(ceiling);
        if self.target < ramp_cap {
            let ramp = if self.target < ceiling * 0.5
                && self.ack_queueing().is_some_and(|q| q < QUEUE_LOW)
            {
                FAST_RAMP_PER_SEC
            } else {
                RAMP_PER_SEC
            };
            self.target = (self.target * (1.0 + ramp * dt)).min(ramp_cap);
        }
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
        if (self.target - self.reported).abs() >= self.reported * REPORT_STEP
            || (self.target == f64::from(self.cfg.max_bps) && self.target != self.reported)
        {
            self.reported = self.target;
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
}
