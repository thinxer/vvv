//! Decode and order receiver feedback before offering it to rate control.
//! A rejected report must not reset the traffic interval or update RTT.
use std::time::Duration;

use super::{PROBE_INTERVAL, RR_LOSS_HIGH, RR_MAX_GAP};
use crate::hp::rtcp::ReportBlock;

const RR_MAJOR_LOSS: u8 = 128; // half the packets in a report interval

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

#[derive(Debug)]
pub(crate) struct StaleFeedback;

pub(super) struct ReportSample {
    pub at: Duration,
    blocks: Vec<ReportBlock>,
    lossy: bool,
    pub clean_streak: u8,
    pub rtt: Option<f64>,
}

/// Only compare consecutive reports covering the same streams.
pub(super) struct Report {
    pub continuous: bool,
    pub clean: bool,
    pub loss: u8,
    pub repeated: bool,
    pub interval_bps: Option<f64>,
    pub rtt: Option<f64>,
    pub previous_rtt: Option<(Duration, f64)>,
}

#[derive(Default)]
pub(super) struct FeedbackHistory {
    receiver_clock: u16,
    pub last: Option<ReportSample>,
    pub pending_rtt: Option<f64>,
    tx_bits: f64,
    tx_time: Duration,
}

impl FeedbackHistory {
    pub fn validate_clock(
        &mut self,
        clock: u16,
        last: Option<Duration>,
        now: Duration,
    ) -> Result<(), StaleFeedback> {
        // The 16-bit receiver clock wraps every 64 s. After half a
        // period of silence, start a new epoch. Some viewers send zero.
        let delta = clock.wrapping_sub(self.receiver_clock) as i16;
        if last.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(32))
            && (delta < 0 || (delta == 0 && self.receiver_clock != 0))
        {
            return Err(StaleFeedback);
        }
        self.receiver_clock = clock;
        Ok(())
    }

    pub fn record_traffic(&mut self, primary_bps: f64, dt: Duration) {
        self.tx_bits += primary_bps * dt.as_secs_f64();
        self.tx_time += dt;
    }

    pub fn record_rtt(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let rtt = (rtt_ms / 1000.0).min(2.0);
        self.pending_rtt = Some(self.pending_rtt.map_or(rtt, |old| old.min(rtt)));
    }

    pub fn accept(
        &mut self,
        blocks: &[ReportBlock],
        has_rctl: bool,
        now: Duration,
    ) -> Result<Report, StaleFeedback> {
        debug_assert!(!blocks.is_empty());
        // Reports can list the same tile streams in a different order.
        let rtt = self.pending_rtt.take();
        let mut blocks = blocks.to_vec();
        blocks.sort_unstable_by_key(|b| b.ssrc);
        let previous = self.last.as_ref().filter(|prev| {
            blocks
                .iter()
                .map(|b| b.ssrc)
                .eq(prev.blocks.iter().map(|b| b.ssrc))
        });
        let mut repeated = false;
        let mut clean = false;
        if let Some(prev) = previous {
            let mut advanced = false;
            clean = true;
            for (block, old) in blocks.iter().zip(&prev.blocks) {
                let delta = block.highest_seq.wrapping_sub(old.highest_seq) as i32;
                if delta < 0 {
                    return Err(StaleFeedback);
                }
                advanced |= delta > 0;
                clean &= block.fraction_lost == 0 && block.cumulative_lost == old.cumulative_lost;
            }
            if !advanced && has_rctl {
                return Err(StaleFeedback);
            }
            repeated = advanced && prev.lossy;
        }
        // A gap ends a loss streak, but does not make old sequence
        // numbers current. Commit timing only after checking progress.
        let previous = previous.filter(|prev| now.saturating_sub(prev.at) <= RR_MAX_GAP);
        if previous.is_none() {
            clean = false;
            repeated = false;
        }
        // Average across tiles so an idle strip cannot dominate the loss estimate.
        let sum: u32 = blocks.iter().map(|b| u32::from(b.fraction_lost)).sum();
        let n = blocks.len() as u32;
        let loss = ((sum + n / 2) / n) as u8;
        let lossy = loss >= RR_LOSS_HIGH;
        let previous_rtt = previous
            .filter(|p| p.blocks.iter().all(|b| b.fraction_lost == 0))
            .and_then(|p| p.rtt.map(|rtt| (p.at, rtt)));
        // With a large, advancing single-stream sample, a nominal encoder
        // target may far exceed the actual rate of a simple desktop. Avoid
        // estimating capacity from one small or idle socket sample.
        let interval_bps = if loss >= RR_MAJOR_LOSS
            && n == 1
            && previous
                .is_some_and(|p| blocks[0].highest_seq.wrapping_sub(p.blocks[0].highest_seq) >= 64)
            && self.tx_time >= PROBE_INTERVAL * 2
            && self.tx_time <= RR_MAX_GAP
            && self.tx_bits > 0.0
        {
            Some(self.tx_bits / self.tx_time.as_secs_f64())
        } else {
            None
        };
        self.tx_bits = 0.0;
        self.tx_time = Duration::ZERO;
        let clean_streak = if clean {
            previous.map_or(1, |p| p.clean_streak.saturating_add(1))
        } else {
            0
        };
        let continuous = previous.is_some();
        self.last = Some(ReportSample {
            at: now,
            blocks,
            lossy,
            clean_streak,
            rtt,
        });
        Ok(Report {
            continuous,
            clean,
            loss,
            repeated,
            interval_bps,
            rtt,
            previous_rtt,
        })
    }
}
