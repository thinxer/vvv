// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! The High Performance media pipeline: capture, encode, packetize, SRTP, and RTCP handling.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use tracing::{debug, info, warn};

use crate::capture::FrameBuffer;

use crate::capture::monotonic_now;
use crate::encode::{Encoder, EncoderFactory, TileLayout};
use crate::hp::packetizer::{Packetizer, PacketizerConfig, rtp_timestamp};
use crate::hp::ratecontrol::{RateConfig, RateController, RateFeedback};
use crate::hp::rtcp::{self, RtcpEvent};
use crate::hp::srtp::{self, SrtpContext};
use crate::hp::udp_mux::{InboundRtcp, MuxRx, MuxTx};
use crate::rfb::media::KEY_LEN;

mod ack_timing;
use ack_timing::SentTiles;
use std::time::SystemTime;

const FIRST_RTCP_TIMEOUT: Duration = Duration::from_secs(15);
const RTCP_SILENCE_TIMEOUT: Duration = Duration::from_secs(10);
/// Brief wait for the client's initial UDP packet (native SRTCP or RootShell's NAT keepalive)
/// before falling back to the TCP peer's advertised UDP port.
const INITIAL_LATCH_GRACE: Duration = Duration::from_millis(250);
const MAX_RTCP_BATCH: usize = 32;
/// The viewer repeats FIR (one per tile, every ~250 ms) until a refresh decodes; one refresh
/// per window answers them all. Consecutive unacknowledged refreshes back off gently up to
/// `FIR_DEDUPE_MAX` (750 ms) so non-NACK 4-tile viewers recover quickly without multi-second freezes.
const FIR_DEDUPE: Duration = Duration::from_millis(400);
const FIR_DEDUPE_MAX: Duration = Duration::from_millis(750);
const FIR_BACKOFF_RESET: Duration = Duration::from_secs(3);
/// A 4K refresh is several MB sent back to back. Linux caps this at `net.core.wmem_max`.
pub(super) const SEND_BUFFER: usize = 8 << 20;

pub(super) struct MediaParams<B: FrameBuffer> {
    pub(super) tx: MuxTx,
    pub(super) rx: MuxRx,
    pub(super) external: Arc<dyn super::ExternalScreen<B>>,
    pub(super) peer: SocketAddr,
    pub(super) port: u16,
    pub(super) encoder: Arc<dyn EncoderFactory<B>>,
    /// Optional ceiling for the adaptive encoder target.
    pub(super) bitrate_cap: Option<u64>,
    pub(super) remembered_target_bps: Option<u32>,
    pub(super) live_target_bps: Arc<AtomicU32>,
    pub(super) activated: Arc<AtomicBool>,
    pub(super) low_bandwidth: bool,
    pub(super) ssrc: u32,
    pub(super) remote_ssrc: u32,
    pub(super) payload_type: u8,
    pub(super) stream_size: (u32, u32),
    pub(super) fps: u32,
    pub(super) tiles: u8,
    pub(super) send_key: [u8; KEY_LEN],
    pub(super) recv_key: [u8; KEY_LEN],
}

/// Main-thread counters (capture, RTCP).
#[derive(Default)]
struct Stats {
    frames: u64,
    firs: u64,
    sli: u64,
    acks: u64,
    ack_ms: Vec<f64>,
    report_rtt_ms: Vec<f64>,
    last_ack_arrival: Option<SystemTime>,
    ack_bursts: usize,
    burst_gaps_ms: Vec<f64>,
    unmatched: u64,
    other_rtcp: u64,
    nack_requests: u64,
    retransmitted: u64,
    last_nack: Option<Instant>,
    repair_ms: Vec<f64>,
    /// Latest receiver feedback (RCTL): bandwidth estimate and one-way relative delay.
    feedback: Option<RateFeedback>,
    last_refresh: Option<Instant>,
    rtt_ewma_ms: Option<f64>,
    unacked_refreshes: u32,
    /// Time from the capture being ready to `submit` returning (waiting for the encoder,
    /// diff and conversion).
    submit_ms: Vec<f64>,
    /// Compositor presentation to the captured frame reaching us.
    present_to_ready_ms: Vec<f64>,
    /// Captured frames replaced by a newer one while the encoder was busy.
    dropped: u64,
}

impl Stats {
    fn on_rtt(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let clamped = rtt_ms.min(2000.0);
        self.rtt_ewma_ms = Some(match self.rtt_ewma_ms {
            Some(prev) => prev * 0.75 + clamped * 0.25,
            None => clamped,
        });
    }

    fn refresh_dedupe_window(&self) -> Duration {
        let base_ms = (FIR_DEDUPE.as_secs_f64() * 1000.0)
            .max(self.rtt_ewma_ms.map_or(0.0, |rtt| rtt * 1.75));
        let scale = match self.unacked_refreshes {
            0 | 1 => 1.0,
            2 => 1.35,
            _ => 1.75,
        };
        let cap_ms = (FIR_DEDUPE_MAX.as_secs_f64() * 1000.0).max(base_ms);
        Duration::from_secs_f64((base_ms * scale).min(cap_ms) / 1000.0)
    }

    fn allow_refresh(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_refresh {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < self.refresh_dedupe_window() {
                return false;
            }
            if elapsed >= FIR_BACKOFF_RESET {
                self.unacked_refreshes = 0;
            }
        }
        self.last_refresh = Some(now);
        self.unacked_refreshes = self.unacked_refreshes.saturating_add(1);
        true
    }
}

struct RtcpFeedback {
    #[cfg(test)]
    rx: SrtpContext,
    last_received: Option<Instant>,
    received: u64,
    valid: u64,
    non_rtcp: u64,
    unprotect_failed: u64,
    malformed: u64,
    recv_errors: u64,
    last_recv_error: Option<std::io::ErrorKind>,
}

impl RtcpFeedback {
    fn new(_key: &[u8; KEY_LEN]) -> Self {
        Self {
            #[cfg(test)]
            rx: SrtpContext::new(_key),
            last_received: None,
            received: 0,
            valid: 0,
            non_rtcp: 0,
            unprotect_failed: 0,
            malformed: 0,
            recv_errors: 0,
            last_recv_error: None,
        }
    }

    #[cfg(test)]
    fn accept(&mut self, mut pkt: Vec<u8>, now: Instant) -> Vec<RtcpEvent> {
        self.received += 1;
        if !srtp::is_rtcp(&pkt) {
            self.non_rtcp += 1;
            return Vec::new();
        }
        if let Err(e) = self.rx.unprotect_rtcp(&mut pkt) {
            self.unprotect_failed += 1;
            if self.unprotect_failed == 1 {
                warn!(
                    "SRTCP unprotect failed: {e:#}; first occurrence, cumulative count in HP stats"
                );
            }
            return Vec::new();
        }
        let events = match rtcp::parse(&pkt) {
            Ok(events) => events,
            Err(e) => {
                self.malformed += 1;
                if self.malformed == 1 {
                    warn!(
                        "RTCP parse failed: {e:#}; first occurrence, cumulative count in HP stats"
                    );
                }
                return Vec::new();
            }
        };
        if self.last_received.is_none() {
            info!("first RTCP from viewer");
        }
        self.last_received = Some(now);
        self.valid += 1;
        events
    }

    fn accept_decrypted(&mut self, pkt: &[u8], now: Instant) -> Vec<RtcpEvent> {
        self.received += 1;
        let events = match rtcp::parse(pkt) {
            Ok(events) => events,
            Err(e) => {
                self.malformed += 1;
                if self.malformed == 1 {
                    warn!(
                        "RTCP parse failed: {e:#}; first occurrence, cumulative count in HP stats"
                    );
                }
                return Vec::new();
            }
        };
        if self.last_received.is_none() {
            info!("first RTCP from viewer");
        }
        self.last_received = Some(now);
        self.valid += 1;
        events
    }

    fn drain_mux(&mut self, mux_rx: &MuxRx) -> Vec<(RtcpEvent, Option<SystemTime>)> {
        let mut events = Vec::new();
        for _ in 0..MAX_RTCP_BATCH {
            match mux_rx.try_recv() {
                Ok(msg) if msg.authenticated => events.extend(
                    self.accept_decrypted(&msg.bytes, Instant::now())
                        .into_iter()
                        .map(|ev| (ev, msg.arrival)),
                ),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        events
    }

    #[cfg(test)]
    fn drain(&mut self, sock: &UdpSocket) -> Vec<(RtcpEvent, Option<SystemTime>)> {
        let mut events = Vec::new();
        let mut buf = [0u8; 2048];
        // A continuously readable socket must leave time for capture, timeout and stop checks.
        for _ in 0..MAX_RTCP_BATCH {
            match ack_timing::receive(sock, &mut buf) {
                Ok((n, arrival)) => events.extend(
                    self.accept(buf[..n].to_vec(), Instant::now())
                        .into_iter()
                        .map(|ev| (ev, arrival)),
                ),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.recv_errors += 1;
                    self.last_recv_error = Some(e.kind());
                    break;
                }
            }
        }
        events
    }

    fn check_timeout(&self, start: Instant, now: Instant) -> Result<()> {
        let (since, timeout, phase) = match self.last_received {
            Some(t) => (t, RTCP_SILENCE_TIMEOUT, "after feedback"),
            None => (start, FIRST_RTCP_TIMEOUT, "initial feedback"),
        };
        ensure!(
            now.duration_since(since) <= timeout,
            "no valid video RTCP for {timeout:?} ({phase}); HP stream totals: received={} valid={} non_rtcp={} unprotect_failed={} malformed={} recv_errors={} last_recv_error={:?}",
            self.received,
            self.valid,
            self.non_rtcp,
            self.unprotect_failed,
            self.malformed,
            self.recv_errors,
            self.last_recv_error,
        );
        Ok(())
    }
}

/// Counters kept by the send thread.
#[derive(Default)]
struct SendStats {
    frames_window: u64,
    bytes_window: u64,
    send_errors: u64,
    present_to_first_ms: Vec<f64>,
    present_to_sent_ms: Vec<f64>,
    diff_ms: Vec<f64>,
    convert_ms: Vec<f64>,
    encode_ms: Vec<f64>,
    send_ms: Vec<f64>,
    failed: Option<String>,
}

fn pct(v: &mut [f64], q: f64) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    v.get(((v.len() as f64 - 1.0) * q) as usize)
        .map(|x| (x * 10.0).round() / 10.0)
}

const PACER_BURST_BYTES: u64 = 3600;
const MAX_IN_FLIGHT_FRAMES: u64 = 2;
/// Desktop HEVC P-frames are dominated by skip CTUs, so step down capture FPS only under severe
/// bitrate starvation (~1.5 Mbps @ 1600x3474x60, ~4.5 Mbps @ 4Kx120) and floor at 30 Hz.
const FPS_STEP_DOWN_BPP: f64 = 0.0045;
const FPS_STEP_UP_BPP: f64 = 0.0065;
const MIN_ADAPTIVE_FPS: u32 = 30;
const FPS_UPGRADE_HOLD: Duration = Duration::from_secs(1);
/// Drain pace bounds and assembly window for multi-tile IDR refreshes when receiver BWE is absent
/// (`bwe_bps == 0`), pacing all 4 tiles evenly across `MAX_REFRESH_PACE` (~60 ms) so 4-tile
/// viewers (e.g. Ferry) assemble keyframes reliably without microbursting cellular queues.
const MAX_REFRESH_PACE: Duration = Duration::from_millis(60);
const NON_RCTL_MIN_REFRESH_DRAIN_BPS: f64 = 8_000_000.0;
const NON_RCTL_MAX_REFRESH_DRAIN_BPS: f64 = 16_000_000.0;

/// Selects an effective capture/encode frame rate in `[min(display_fps, 30), display_fps]`
/// so severely bitrate-starved high-DPI streams step down cleanly (e.g. 120 -> 60 -> 30 Hz)
/// with hysteresis while keeping interactive 60 Hz desktop responsiveness at normal bitrates.
fn adaptive_fps(display_fps: u32, current_fps: u32, pixels: u64, target_bps: u32) -> u32 {
    let cap = display_fps.clamp(1, 240);
    if cap <= MIN_ADAPTIVE_FPS || pixels == 0 {
        return cap;
    }
    let mut tiers = [MIN_ADAPTIVE_FPS, 60, cap];
    tiers.sort_unstable();
    let bpp_at = |fps: u32| f64::from(target_bps) / (pixels as f64 * f64::from(fps.max(1)));

    let mut chosen = current_fps.clamp(MIN_ADAPTIVE_FPS, cap);
    if bpp_at(chosen) < FPS_STEP_DOWN_BPP {
        chosen = MIN_ADAPTIVE_FPS;
        for &tier in tiers.iter().rev() {
            if tier <= cap && bpp_at(tier) >= FPS_STEP_DOWN_BPP {
                chosen = tier;
                break;
            }
        }
        return chosen;
    }
    for &tier in &tiers {
        if tier > chosen && tier <= cap && bpp_at(tier) >= FPS_STEP_UP_BPP {
            chosen = tier;
        }
    }
    chosen
}

/// Compute the wire pacing rate in bps: allow small headroom above CBR `target_bps`
/// for VBV variance and RTP/SRTP/IP/UDP overhead while tracking 95% of `bwe_bps`
/// inside `[1.10 * target_bps, 2.00 * target_bps]`.
fn effective_pace_bps(target_bps: u32, bwe_bps: u32) -> u32 {
    let min_pace = f64::from(target_bps) * 1.10;
    let max_pace = f64::from(target_bps) * 2.00;
    let raw = if bwe_bps > 0 {
        (f64::from(bwe_bps) * 0.95).clamp(min_pace, max_pace)
    } else {
        f64::from(target_bps) * 1.25
    };
    raw.round().clamp(1.0, f64::from(u32::MAX)) as u32
}

/// Upper bound on accelerated drain pacing for oversized frames/strips:
/// - With `RCTL` (`bwe_bps > 0`), bound bursts to `95%` of measured link BWE.
/// - Without `RCTL` (`bwe_bps == 0`), keep normal P-frames within `1.6x target_bps`, while
///   allowing infrequent IDR refreshes `[8 Mbps, 16 Mbps]` (`2.5x target_bps`) so 4-tile viewers
///   receive all 4 tiles within `MAX_REFRESH_PACE` without overflowing cellular buffers.
fn drain_pace_ceiling_bps(
    target_bps: u32,
    base_pace_bps: u32,
    bwe_bps: u32,
    is_refresh: bool,
) -> u32 {
    let base = f64::from(base_pace_bps);
    let raw = if bwe_bps > 0 {
        let factor = if is_refresh { 4.0 } else { 2.0 };
        let max_accel = (f64::from(target_bps) * factor).max(base);
        (f64::from(bwe_bps) * 0.95).clamp(base, max_accel)
    } else if is_refresh {
        (f64::from(target_bps) * 2.5)
            .clamp(NON_RCTL_MIN_REFRESH_DRAIN_BPS, NON_RCTL_MAX_REFRESH_DRAIN_BPS)
            .max(base)
    } else {
        (f64::from(target_bps) * 1.60).max(base)
    };
    raw.round().clamp(1.0, f64::from(u32::MAX)) as u32
}

fn max_frame_pace_duration(fps: u32) -> Duration {
    Duration::from_secs_f64((1.5 / f64::from(fps.max(1))).clamp(0.010, 0.035))
}

fn frame_drain_pace_bps(
    target_bps: u32,
    base_pace_bps: u32,
    bwe_bps: u32,
    is_refresh: bool,
    coded_bytes: usize,
    frame_elapsed: Duration,
    pace_window: Duration,
    tiles_left: usize,
) -> u32 {
    if coded_bytes <= PACER_BURST_BYTES as usize {
        return base_pace_bps;
    }
    let ceiling = f64::from(drain_pace_ceiling_bps(
        target_bps,
        base_pace_bps,
        bwe_bps,
        is_refresh,
    ));
    let est_wire_bits = coded_bytes as f64 * 1.08 * 8.0;
    let total_remaining = pace_window.saturating_sub(frame_elapsed);
    let remaining = (total_remaining / (tiles_left.max(1) as u32)).max(Duration::from_millis(2));
    let drain_bps = est_wire_bits / remaining.as_secs_f64();
    drain_bps
        .clamp(f64::from(base_pace_bps), ceiling)
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32
}

fn sleep_unless_stopped(dur: Duration, stop: &AtomicBool) -> bool {
    let mut remaining = dur;
    while !remaining.is_zero() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let slice = remaining.min(Duration::from_millis(5));
        std::thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
    !stop.load(Ordering::Relaxed)
}

/// Continuous token-bucket pacer across all strips and frames so large keyframes
/// or tiled bursts drain smoothly instead of flooding cellular/WAN queues.
struct Pacer {
    tokens: f64,
    last: Option<Instant>,
}

impl Pacer {
    fn new() -> Self {
        Self {
            tokens: PACER_BURST_BYTES as f64,
            last: None,
        }
    }

    fn wait_for(&mut self, wire_bytes: usize, pace_bps: u32, fps: u32, now: Instant) -> Duration {
        let rate_bytes = f64::from(pace_bps.max(1)) / 8.0;
        let dt = self
            .last
            .map_or(0.0, |prev| now.saturating_duration_since(prev).as_secs_f64());
        self.last = Some(now);
        self.tokens = (self.tokens + dt * rate_bytes).min(PACER_BURST_BYTES as f64);
        self.tokens -= wire_bytes as f64;
        if self.tokens >= 0.0 {
            return Duration::ZERO;
        }
        // Floor the single-packet wait cap at 25 ms so a standard ~1350 B MTU packet
        // still paces accurately at 1 Mbps even on 120-240 Hz displays.
        let max_wait = max_frame_pace_duration(fps)
            .max(Duration::from_millis(25))
            .as_secs_f64();
        let raw_wait = -self.tokens / rate_bytes;
        if raw_wait > max_wait {
            self.tokens = -(max_wait * rate_bytes);
            Duration::from_secs_f64(max_wait)
        } else {
            Duration::from_secs_f64(raw_wait)
        }
    }
}

struct Sender {
    stop: Arc<AtomicBool>,
    sent_frames: Arc<AtomicU64>,
    tx_mux: MuxTx,
    pacing_bps: Arc<AtomicU32>,
    bwe_bps: Arc<AtomicU32>,
    pacing_fps: Arc<AtomicU32>,
    ip_udp_overhead: usize,
    pacer: Pacer,
    pk: Packetizer,
    tx: SrtpContext,
    ssrc: u32,
    remote_ssrc: u32,
    tiles: usize,
    start: Instant,
    ts_offset: u32,
    frame_ts: u32,
    frame_send_time: Duration,
    packets: u32,
    octets: u32,
    last_sr: Instant,
    stats: Arc<Mutex<SendStats>>,
    send_errors_logged: u32,
    sent: Arc<Mutex<SentTiles>>,
}

impl Sender {
    /// Packetizes, encrypts and sends coded frames as the encoder finishes them, so the next
    /// frame's capture and submission never wait on the network path.
    fn run(mut self, frames: std::sync::mpsc::Receiver<Result<crate::encode::EncodedFrame>>) {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            match frames.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(out)) => {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    self.send_frame(out);
                }
                Ok(Err(e)) => {
                    self.stats.lock().unwrap().failed = Some(format!("{e:#}"));
                    return;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if self.last_sr.elapsed() >= Duration::from_secs(1) {
                let ntp = rtcp::ntp_now();
                let mut sr = rtcp::sender_report(
                    self.ssrc,
                    self.remote_ssrc,
                    ntp,
                    rtp_timestamp(self.start.elapsed(), self.ts_offset),
                    self.packets,
                    self.octets,
                );
                if self.tx.protect_rtcp(&mut sr).is_ok() {
                    let at = SystemTime::now();
                    if self.tx_mux.send_or_fallback(&sr).is_ok() {
                        self.sent.lock().unwrap().remember_report(
                            self.ssrc,
                            (ntp >> 16) as u32,
                            at,
                        );
                    }
                }
                self.last_sr = Instant::now();
            }
        }
    }

    fn send_frame(&mut self, out: crate::encode::EncodedFrame) {
        let t0 = Instant::now();
        let mut don = self.pk.next_don();
        let first = out.strip.is_none_or(|part| part.first);
        let last = out.strip.is_none_or(|part| part.last);
        if first {
            let elapsed = self.start.elapsed();
            let age = out.presented.map_or(Duration::ZERO, |capture| {
                monotonic_now().saturating_sub(capture)
            });
            self.frame_ts = rtp_timestamp(elapsed.saturating_sub(age), self.ts_offset);
            self.frame_send_time = Duration::ZERO;
        }
        let mut first_sent = None;
        let (mut bytes, mut errors) = (0u64, 0u64);
        let target_bps = self.pacing_bps.load(Ordering::Relaxed);
        let bwe_bps = self.bwe_bps.load(Ordering::Relaxed);
        let base_pace_bps = effective_pace_bps(target_bps, bwe_bps);
        let fps = self.pacing_fps.load(Ordering::Relaxed);
        let max_frame_pace = max_frame_pace_duration(fps);
        let ltr_mark_slot = (self.tiles == 1)
            .then(|| out.tiles.first().and_then(|t| t.ltr_mark_slot))
            .flatten();
        let is_refresh = out.strip.is_some_and(|p| p.refresh)
            || out.tiles.iter().any(|t| t.keyframe || t.ltr_refresh);
        let coded_bytes: usize = out.tiles.iter().map(|t| t.data.len()).sum();
        let pace_window = if is_refresh && self.tiles > 1 {
            MAX_REFRESH_PACE.max(max_frame_pace)
        } else {
            max_frame_pace
        };
        let tiles_left = if out.strip.is_some() && out.tiles.len() < usize::from(self.tiles) {
            let max_idx = out.tiles.iter().map(|t| usize::from(t.index)).max().unwrap_or(0);
            usize::from(self.tiles).saturating_sub(max_idx).max(1)
        } else {
            1
        };
        let pace_bps = frame_drain_pace_bps(
            target_bps,
            base_pace_bps,
            bwe_bps,
            is_refresh,
            coded_bytes,
            self.frame_send_time,
            pace_window,
            tiles_left,
        );
        let emit = |mut pkt: Vec<u8>| {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if self.tx.protect_rtp(&mut pkt).is_err() {
                errors += 1;
                return;
            }
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(pkt.len() as u32);
            let wire_bytes = pkt.len() + self.ip_udp_overhead;
            let wait = self.pacer.wait_for(wire_bytes, pace_bps, fps, Instant::now());
            if !wait.is_zero() && !sleep_unless_stopped(wait, &self.stop) {
                return;
            }
            bytes += pkt.len() as u64;
            // The marker is the last packet of this tile. Record only successful sends.
            let marker = pkt[1] & 0x80 != 0;
            let sent_at = marker.then(SystemTime::now);
            let len = pkt.len();
            let result = self.tx_mux.send_or_fallback(&pkt);
            let sent_ok = result.is_ok();
            if first && first_sent.is_none() && sent_ok {
                first_sent = Some(monotonic_now());
            }
            if sent_ok {
                let mut tracker = self.sent.lock().unwrap();
                if let Some(at) = sent_at {
                    // RootShell echoes the full RTP timestamp for a single-picture stream.
                    let key = if self.tiles == 1 {
                        self.frame_ts
                    } else {
                        u32::from(don)
                    };
                    tracker.sent_with_meta(key, at, ltr_mark_slot, is_refresh);
                }
                tracker.remember_rtp(pkt);
            }
            if marker {
                don = don.wrapping_add(1);
            }
            if let Err(e) = result {
                errors += 1;
                if errors == 1 && self.send_errors_logged < 10 {
                    self.send_errors_logged += 1;
                    warn!(
                        len,
                        frame_bytes = out.tiles.iter().map(|t| t.data.len()).sum::<usize>(),
                        "HP video send failed: {e}"
                    );
                }
            }
        };
        if let Some(part) = out.strip {
            let t = &out.tiles[0];
            self.pk.packetize_strip_with_ltr(
                t.index.into(),
                &t.data,
                self.frame_ts,
                part.refresh,
                t.ltr_refresh,
                part.last,
                emit,
            );
        } else if self.tiles == 1 && out.tiles.len() == 1 && out.tiles[0].ltr_refresh {
            let t = &out.tiles[0];
            self.pk.packetize_strip_with_ltr(
                t.index.into(),
                &t.data,
                self.frame_ts,
                false,
                true,
                true,
                emit,
            );
        } else {
            let mut tiles = vec![None; self.tiles];
            for t in &out.tiles {
                if let Some(slot) = tiles.get_mut(t.index as usize) {
                    *slot = Some(t.data.as_slice());
                }
            }
            self.pk.packetize_each(&tiles, self.frame_ts, emit);
        }
        self.frame_send_time += t0.elapsed();
        if last {
            self.sent_frames.fetch_add(1, Ordering::Release);
        }
        let now = monotonic_now();
        let mut st = self.stats.lock().unwrap();
        st.bytes_window += bytes;
        st.send_errors += errors;
        if let (Some(capture), Some(sent)) = (out.presented, first_sent) {
            st.present_to_first_ms
                .push(sent.saturating_sub(capture).as_secs_f64() * 1e3);
        }
        if !last {
            return;
        }
        st.frames_window += 1;
        if let Some(p) = out.presented.filter(|&p| now > p) {
            st.present_to_sent_ms.push((now - p).as_secs_f64() * 1e3);
        }
        st.diff_ms.push(out.timings.diff.as_secs_f64() * 1e3);
        st.convert_ms.push(out.timings.convert.as_secs_f64() * 1e3);
        st.encode_ms.push(out.timings.encode.as_secs_f64() * 1e3);
        st.send_ms.push(self.frame_send_time.as_secs_f64() * 1e3);
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum MediaEnd {
    Stopped,
    /// No frame at the new size has been sent to the viewer.
    OutputResized {
        width: u32,
        height: u32,
        first_frame_mismatch: bool,
    },
}

/// Query the connected socket so tunnel routes use their actual MTU.
fn video_payload_limit(sock: &UdpSocket, peer: SocketAddr) -> usize {
    use std::os::fd::AsRawFd;
    let v4 = peer.ip().to_canonical().is_ipv4();
    let (level, option) = if sock.local_addr().is_ok_and(|a| a.is_ipv6()) {
        (libc::IPPROTO_IPV6, libc::IPV6_MTU)
    } else {
        (libc::IPPROTO_IP, libc::IP_MTU)
    };
    let mut mtu: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&mtu) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            level,
            option,
            (&mut mtu as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    let path_mtu = if result == 0 && mtu >= 128 {
        mtu as usize
    } else {
        1280
    };
    // The packetizer adds five FU bytes after splitting the NAL into chunks.
    let overhead = (if v4 { 20 } else { 40 }) + 8 + 20 + srtp::TAG_LEN + 5;
    (path_mtu - overhead).min(crate::hp::packetizer::DEFAULT_MTU_PAYLOAD)
}

/// Query the route MTU to `peer` using a temporary connected UDP socket (no packets sent).
fn video_payload_limit_for_peer(peer: SocketAddr) -> usize {
    let bind: SocketAddr = if peer.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    if let Ok(tmp) = UdpSocket::bind(bind)
        && tmp.connect(peer).is_ok()
    {
        return video_payload_limit(&tmp, peer);
    }
    let v4 = peer.ip().to_canonical().is_ipv4();
    let overhead = (if v4 { 20 } else { 40 }) + 8 + 20 + srtp::TAG_LEN + 5;
    (1280 - overhead).min(crate::hp::packetizer::DEFAULT_MTU_PAYLOAD)
}

/// Wait briefly for the client's first UDP packet (authenticated SRTCP or RootShell's NAT
/// keepalive) so we latch its NAT-mapped address before sending the initial IDR. If nothing
/// arrives within `INITIAL_LATCH_GRACE`, return `Ok(Some(None))` to start sending to the
/// fallback address while still allowing SRTCP to re-latch once it arrives.
fn wait_for_initial_peer(
    mux_rx: &MuxRx,
    stop: &AtomicBool,
    grace: Duration,
) -> Option<Option<InboundRtcp>> {
    let deadline = Instant::now() + grace;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Some(None);
        }
        match mux_rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(msg) => return Some(Some(msg)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

pub(super) fn run_media<B: FrameBuffer>(p: MediaParams<B>, stop: Arc<AtomicBool>) -> Result<MediaEnd> {
    let local = p.tx.local_addr()?;
    info!(
        local_bind = %local,
        tcp_peer = %p.peer,
        port = p.port,
        "HP media waiting for client UDP latch"
    );

    let start = Instant::now();
    let mut cap = Source {
        screen: p.external.clone(),
        last: 0,
    };
    let Some(first) = first_frame(&mut cap, &stop)? else {
        return Ok(MediaEnd::Stopped);
    };
    let (w, h) = first.buffer.size();
    if (w, h) != p.stream_size {
        return Ok(MediaEnd::OutputResized {
            width: w,
            height: h,
            first_frame_mismatch: true,
        });
    }
    let layout = if p.tiles == 1 {
        TileLayout::single(w, h)
    } else {
        TileLayout::new(w, h)
    };
    let initial_fps = p.fps.clamp(1, 240);
    let base = if p.low_bandwidth {
        RateConfig::low_bandwidth()
    } else {
        RateConfig::default()
    };
    let rate_cfg = base.with_cap(p.bitrate_cap);
    let mut rc = RateController::new_session(rate_cfg, p.remembered_target_bps);
    p.live_target_bps.store(rc.target_bps(), Ordering::Relaxed);
    let mut enc = p
        .encoder
        .open_with_config(layout, initial_fps, Some(u64::from(rc.target_bps())))?;
    ensure!(
        enc.layout() == layout,
        "encoder returned a different HEVC strip layout"
    );
    enc.set_bitrate(rc.target_bps() as u64);
    ensure!(
        usize::from(p.tiles) == layout.tile_count,
        "answer has {} tiles, encoder produces {}",
        p.tiles,
        layout.tile_count
    );
    let mut rx = RtcpFeedback::new(&p.recv_key);
    info!(
        width = w,
        height = h,
        fps = initial_fps,
        target_bps = rc.target_bps(),
        low_bandwidth = p.low_bandwidth,
        layout = ?enc.layout(),
        "HP encoder ready"
    );

    // Overlap encoder initialization with the TCP flush, then wait until the 1010 type-2
    // MediaAnswer has actually been written before emitting SRTP packets with the new SSRC/key.
    while !p.activated.load(Ordering::Acquire) {
        if stop.load(Ordering::Relaxed) {
            return Ok(MediaEnd::Stopped);
        }
        std::thread::park_timeout(Duration::from_millis(10));
    }

    let (peer, first_events, first_arrival) = if let Some(known) = p.rx.latched_peer() {
        (known, Vec::new(), None)
    } else {
        let Some(initial) = wait_for_initial_peer(&p.rx, &stop, INITIAL_LATCH_GRACE) else {
            return Ok(MediaEnd::Stopped);
        };
        match initial {
            Some(msg) if msg.authenticated => (
                msg.peer,
                rx.accept_decrypted(&msg.bytes, Instant::now()),
                msg.arrival,
            ),
            Some(msg) => (msg.peer, Vec::new(), None),
            None => (p.peer, Vec::new(), None),
        }
    };

    let send_stats = Arc::new(Mutex::new(SendStats::default()));
    let (frame_tx, frame_rx) = std::sync::mpsc::channel();
    enc.set_stream_output(frame_tx.clone());
    let sent = Arc::new(Mutex::new(SentTiles::new()));
    let mut packet_config =
        PacketizerConfig::new(p.ssrc, p.payload_type, p.tiles, (w as u16, h as u16));
    packet_config.mtu_payload = video_payload_limit_for_peer(peer);
    info!(
        latched_peer = %peer,
        payload_limit = packet_config.mtu_payload,
        "HP video packet sizing"
    );
    let pacing_bps = p.live_target_bps;
    pacing_bps.store(rc.target_bps(), Ordering::Relaxed);
    let bwe_bps = Arc::new(AtomicU32::new(0));
    let pacing_fps = Arc::new(AtomicU32::new(initial_fps));
    let sent_frames = Arc::new(AtomicU64::new(0));
    let sender = Sender {
        stop: stop.clone(),
        sent_frames: sent_frames.clone(),
        pacing_bps: pacing_bps.clone(),
        bwe_bps: bwe_bps.clone(),
        pacing_fps: pacing_fps.clone(),
        ip_udp_overhead: if peer.ip().to_canonical().is_ipv4() {
            28
        } else {
            48
        },
        pacer: Pacer::new(),
        sent: sent.clone(),
        tx_mux: p.tx.clone(),
        pk: Packetizer::new(packet_config),
        tx: SrtpContext::new(&p.send_key),
        ssrc: p.ssrc,
        remote_ssrc: p.remote_ssrc,
        tiles: p.tiles as usize,
        start,
        ts_offset: rand::random(),
        frame_ts: 0,
        frame_send_time: Duration::ZERO,
        packets: 0,
        octets: 0,
        last_sr: Instant::now(),
        stats: send_stats.clone(),
        send_errors_logged: 0,
    };
    let send_thread = std::thread::Builder::new()
        .name("hp-send".into())
        .spawn(move || sender.run(frame_rx))?;

    let r = media_loop(
        &stop,
        &p.tx,
        &p.rx,
        &mut cap,
        &mut enc,
        &mut rc,
        &pacing_bps,
        &bwe_bps,
        &pacing_fps,
        &sent_frames,
        initial_fps,
        &mut rx,
        first_events,
        first_arrival,
        first,
        start,
        &send_stats,
        &sent,
    );
    // Dropping the encoder and the last sender closes the frame channel and ends the send thread.
    drop(frame_tx);
    drop(enc);
    let _ = send_thread.join();
    r
}

struct Source<B: FrameBuffer> {
    screen: Arc<dyn super::ExternalScreen<B>>,
    last: u64,
}

impl<B: FrameBuffer> Source<B> {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<crate::capture::Frame<B>>> {
        let frame = self.screen.next_frame(self.last, timeout);
        if let Some(f) = &frame {
            self.last = f.seq;
        }
        Ok(frame)
    }
}

/// `None` if `stop` was set first.
fn first_frame<B: FrameBuffer>(
    cap: &mut Source<B>,
    stop: &AtomicBool,
) -> Result<Option<crate::capture::Frame<B>>> {
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(f) = cap.next_frame(Duration::from_millis(500))? {
            return Ok(Some(f));
        }
    }
}

fn next_capture_wait(
    busy: bool,
    pace_until_next_slot: bool,
    recent_input: bool,
    last_submit: Option<Instant>,
    frame_interval: Duration,
    now: Instant,
) -> Duration {
    if busy {
        return Duration::from_millis(2);
    }
    if pace_until_next_slot || recent_input {
        let remaining = last_submit
            .map(|t| frame_interval.saturating_sub(now.saturating_duration_since(t)))
            .unwrap_or(frame_interval);
        return remaining.clamp(Duration::from_millis(1), Duration::from_millis(20));
    }
    Duration::from_millis(20)
}

/// Replaces any held unsubmitted frame with `newer`, unioning incremental damage rectangles
/// when the resolution matches so skipped intermediate captures never lose dirty regions.
fn replace_held_frame<B: FrameBuffer>(
    held: &mut Option<crate::capture::Frame<B>>,
    mut newer: crate::capture::Frame<B>,
) -> bool {
    let Some(prev) = held.take() else {
        *held = Some(newer);
        return false;
    };
    if prev.buffer.size() == newer.buffer.size() && !prev.damage.is_empty() {
        newer.damage.extend(prev.damage);
    }
    *held = Some(newer);
    true
}

#[allow(clippy::too_many_arguments)]
fn media_loop<B: FrameBuffer>(
    stop: &AtomicBool,
    tx_mux: &MuxTx,
    mux_rx: &MuxRx,
    cap: &mut Source<B>,
    enc: &mut Encoder<B>,
    rc: &mut RateController,
    pacing_bps: &AtomicU32,
    bwe_bps: &AtomicU32,
    pacing_fps: &AtomicU32,
    sent_frames: &AtomicU64,
    initial_fps: u32,
    rx: &mut RtcpFeedback,
    first_events: Vec<RtcpEvent>,
    first_arrival: Option<SystemTime>,
    first: crate::capture::Frame<B>,
    start: Instant,
    send_stats: &Mutex<SendStats>,
    sent: &Mutex<SentTiles>,
) -> Result<MediaEnd> {
    let mut stats = Stats::default();
    let mut last_log = Instant::now();
    let mut last_forced_idr: Option<Instant> = None;
    let layout_pixels = {
        let l = enc.layout();
        u64::from(l.width) * u64::from(l.height)
    };
    let mut current_fps = adaptive_fps(
        initial_fps.max(1),
        initial_fps.max(1),
        layout_pixels,
        rc.target_bps(),
    );
    if current_fps != initial_fps.max(1) {
        pacing_fps.store(current_fps, Ordering::Relaxed);
        enc.set_fps(current_fps);
    }
    let mut last_fps_change: Option<Instant> = None;
    let mut last_submit: Option<Instant> = None;
    apply_rtcp_events(
        first_events.into_iter().map(|ev| (ev, first_arrival)),
        tx_mux,
        enc,
        rc,
        start,
        &mut stats,
        sent,
    );
    // Latest-frame policy: while the encoder is busy only the newest capture is kept, so a
    // frame is never encoded after a newer one exists. Nothing is lost by dropping frames:
    // change detection compares against the last submitted frame.
    let mut held = Some(first);
    // A static screen produces no captures, but keyframe requests and heartbeats still need a
    // source, so the last submitted frame is kept for resubmission.
    let mut last: Option<crate::capture::Frame<B>> = None;

    while !stop.load(Ordering::Relaxed) {
        let display_fps = cap.screen.refresh_hz().clamp(1, 240);
        let desired_fps = adaptive_fps(display_fps, current_fps, layout_pixels, rc.target_bps());
        if desired_fps != current_fps
            && (desired_fps < current_fps
                || desired_fps > display_fps
                || last_fps_change.is_none_or(|t| t.elapsed() >= FPS_UPGRADE_HOLD))
        {
            debug!(
                from_fps = current_fps,
                to_fps = desired_fps,
                display_fps,
                target_bps = rc.target_bps(),
                "adaptive FPS adjusted"
            );
            current_fps = desired_fps;
            last_fps_change = Some(Instant::now());
            pacing_fps.store(current_fps, Ordering::Relaxed);
            enc.set_fps(current_fps);
        }
        let frame_interval = Duration::from_secs_f64(1.0 / f64::from(current_fps));
        let in_flight = enc
            .coded_frames()
            .saturating_sub(sent_frames.load(Ordering::Acquire));
        let can_submit = enc.can_submit() && in_flight < MAX_IN_FLIGHT_FRAMES;
        let throttled = current_fps < display_fps;
        let urgent = enc.wants_frame();
        let cadence_due =
            !throttled || urgent || last_submit.is_none_or(|t| t.elapsed() >= frame_interval);
        let recent_input = cap
            .screen
            .last_input_elapsed()
            .is_some_and(|e| e < Duration::from_millis(250));
        let repeat_due =
            recent_input && last_submit.is_some_and(|t| t.elapsed() >= frame_interval);
        if held.is_none() && can_submit && (urgent || repeat_due) {
            held = last.as_ref().map(|f| repeat_frame(f, repeat_due));
        }
        if held.is_some() && can_submit && cadence_due {
            let frame = held.take().unwrap();
            let l = enc.layout();
            let size = frame.buffer.size();
            if size != (l.width, l.height) {
                // The viewer decodes a new size in-band but keeps its old window, so it would
                // stretch the picture. End here and let the session renegotiate at the new size.
                info!(from = ?(l.width, l.height), to = ?size, "shared output changed size");
                return Ok(MediaEnd::OutputResized {
                    width: size.0,
                    height: size.1,
                    first_frame_mismatch: false,
                });
            }
            if rx.last_received.is_none()
                && last_forced_idr.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                enc.request_keyframe(None);
                last_forced_idr = Some(Instant::now());
            }
            if let Err(e) = enc.submit(&frame) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                return Err(e);
            }
            last_submit = Some(Instant::now());
            stats
                .submit_ms
                .push(frame.ready_at.elapsed().as_secs_f64() * 1e3);
            stats.frames += 1;
            last = Some(frame);
        }
        if let Some(e) = send_stats.lock().unwrap().failed.take() {
            anyhow::bail!("encode failed: {e}");
        }

        drain_rtcp(tx_mux, mux_rx, rx, enc, rc, start, &mut stats, sent);
        pacing_bps.store(rc.target_bps(), Ordering::Relaxed);
        bwe_bps.store(
            stats.feedback.map_or(0, |f| f.bwe_bps),
            Ordering::Relaxed,
        );
        rx.check_timeout(start, Instant::now())?;

        if last_log.elapsed() >= Duration::from_secs(5) {
            let secs = last_log.elapsed().as_secs_f64();
            let mut st = std::mem::take(&mut *send_stats.lock().unwrap());
            info!(
                fps = format_args!("{:.1}", st.frames_window as f64 / secs),
                mbps = format_args!("{:.1}", st.bytes_window as f64 * 8.0 / secs / 1e6),
                frames = stats.frames,
                rtcp = rx.valid,
                udp_received = rx.received,
                non_rtcp = rx.non_rtcp,
                srtcp_unprotect_failed = rx.unprotect_failed,
                rtcp_malformed = rx.malformed,
                recv_errors = rx.recv_errors,
                last_recv_error = ?rx.last_recv_error,
                don_acks = stats.acks,
                ack_samples = stats.ack_ms.len(),
                ack_unmatched = stats.unmatched,
                rr_samples = stats.report_rtt_ms.len(),
                rr_rtt_p50_ms = ?pct(&mut stats.report_rtt_ms, 0.5),
                rr_rtt_p95_ms = ?pct(&mut stats.report_rtt_ms, 0.95),
                ack_bursts = stats.ack_bursts,
                ack_burst_gap_p50_ms = ?pct(&mut stats.burst_gaps_ms, 0.5),
                send_to_ack_p50_ms = ?pct(&mut stats.ack_ms, 0.5),
                send_to_ack_p95_ms = ?pct(&mut stats.ack_ms, 0.95),
                firs = stats.firs,
                sli = stats.sli,
                target_mbps = format_args!("{:.1}", rc.target_bps() as f64 / 1e6),
                bwe_mbps = ?stats.feedback.as_ref().map(|f| f.bwe_bps as f64 / 1e6),
                owrd_ms = ?stats.feedback.as_ref().map(|f| (f.owrd * 1000.0).round()),
                other_rtcp = stats.other_rtcp,
                nack_requests = stats.nack_requests,
                retransmitted = stats.retransmitted,
                nack_to_resend_p95_ms = ?pct(&mut stats.repair_ms, 0.95),
                send_errors = st.send_errors,
                present_to_first_p50_ms = ?pct(&mut st.present_to_first_ms, 0.5),
                present_to_first_p95_ms = ?pct(&mut st.present_to_first_ms, 0.95),
                present_to_sent_p50_ms = ?pct(&mut st.present_to_sent_ms, 0.5),
                present_to_sent_p95_ms = ?pct(&mut st.present_to_sent_ms, 0.95),
                ready_to_submitted_p50_ms = ?pct(&mut stats.submit_ms, 0.5),
                ready_to_submitted_p95_ms = ?pct(&mut stats.submit_ms, 0.95),
                present_to_ready_p50_ms = ?pct(&mut stats.present_to_ready_ms, 0.5),
                present_to_ready_p95_ms = ?pct(&mut stats.present_to_ready_ms, 0.95),
                dropped = stats.dropped,
                diff_p50_ms = ?pct(&mut st.diff_ms, 0.5),
                convert_p50_ms = ?pct(&mut st.convert_ms, 0.5),
                encode_p50_ms = ?pct(&mut st.encode_ms, 0.5),
                encode_p95_ms = ?pct(&mut st.encode_ms, 0.95),
                send_p50_ms = ?pct(&mut st.send_ms, 0.5),
                "HP stats"
            );
            stats.repair_ms.clear();
            stats.ack_ms.clear();
            stats.unmatched = 0;
            stats.report_rtt_ms.clear();
            stats.ack_bursts = 0;
            stats.burst_gaps_ms.clear();
            stats.submit_ms.clear();
            stats.present_to_ready_ms.clear();
            last_log = Instant::now();
        }

        // Poll quickly while a frame waits on encoder/send backlog, or sleep until the next
        // throttled frame slot when holding an early capture under low-bitrate FPS scaling.
        let repairing = stats
            .last_nack
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1));
        let encoder_blocked = !can_submit && (held.is_some() || urgent || repeat_due);
        let waiting_for_slot = held.is_some() && can_submit && !cadence_due;
        let wait = next_capture_wait(
            encoder_blocked || repairing,
            waiting_for_slot,
            recent_input,
            last_submit,
            frame_interval,
            Instant::now(),
        );
        if let Some(f) = cap.next_frame(wait)? {
            if let Some(p) = f.presented {
                let ready = monotonic_now().saturating_sub(f.ready_at.elapsed());
                stats
                    .present_to_ready_ms
                    .push(ready.saturating_sub(p).as_secs_f64() * 1e3);
            }
            if replace_held_frame(&mut held, f) && !can_submit {
                stats.dropped += 1;
            }
        }
    }
    info!(frames = stats.frames, "HP media stopping");
    Ok(MediaEnd::Stopped)
}

fn repeat_frame<B: FrameBuffer>(
    f: &crate::capture::Frame<B>,
    full_damage: bool,
) -> crate::capture::Frame<B> {
    let now = Instant::now();
    let damage = if full_damage {
        let (width, height) = f.buffer.size();
        vec![crate::encode::Rect {
            x: 0,
            y: 0,
            width,
            height,
        }]
    } else {
        Vec::new()
    };
    crate::capture::Frame {
        seq: f.seq,
        buffer: f.buffer.clone(),
        damage,
        presented: None,
        requested_at: now,
        ready_at: now,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MediaAction {
    SetBitrate(u64),
    RequestKeyframe,
    RequestRefresh,
    ConfirmLtr(u8),
    SendRetransmit(Vec<u8>),
}

#[allow(clippy::too_many_arguments)]
fn handle_rtcp_event(
    ev: RtcpEvent,
    arrival: Option<SystemTime>,
    now: Instant,
    start: Instant,
    tile_count: usize,
    rc: &mut RateController,
    stats: &mut Stats,
    sent: &mut SentTiles,
    actions: &mut Vec<MediaAction>,
) {
    if let RtcpEvent::ReceiverReport { blocks, .. } | RtcpEvent::SenderReport { blocks, .. } = &ev
        && let Some(at) = arrival
    {
        for block in blocks {
            if let Some(ms) =
                sent.report_rtt(block.ssrc, block.last_sr, block.delay_since_last_sr, at)
            {
                stats.report_rtt_ms.push(ms);
                stats.on_rtt(ms);
                rc.on_rtt(ms);
            }
        }
    }
    if let Some(bps) = rc.on_event(&ev, now.saturating_duration_since(start)) {
        debug!(bps, "rate control: new target");
        actions.push(MediaAction::SetBitrate(bps as u64));
    }
    match ev {
        RtcpEvent::GenericNack {
            media_ssrc,
            sequences,
        } => {
            stats.last_nack = Some(now);
            stats.nack_requests += sequences.len() as u64;
            for sequence in sequences {
                if let Some(packet) = sent.retry_rtp(media_ssrc, sequence, now) {
                    actions.push(MediaAction::SendRetransmit(packet));
                }
            }
        }
        RtcpEvent::KeyframeRequest { .. } => {
            stats.firs += 1;
            if stats.allow_refresh(now) {
                info!("viewer requested a keyframe");
                actions.push(MediaAction::RequestKeyframe);
            }
        }
        RtcpEvent::SliceLoss { .. } => {
            stats.sli += 1;
            if stats.allow_refresh(now) {
                info!("viewer requested a refresh (SLI)");
                actions.push(MediaAction::RequestRefresh);
            }
        }
        RtcpEvent::ApplicationFeedback { .. } => {}
        RtcpEvent::DonAck { don, .. } => {
            stats.acks += 1;
            let key = if tile_count == 1 {
                don
            } else {
                u32::from(don as u16)
            };
            if let Some((ms, ltr_slot, refreshed)) =
                arrival.and_then(|t| sent.ack_with_meta(key, t))
            {
                if refreshed {
                    stats.unacked_refreshes = 0;
                }
                if let Some(slot) = ltr_slot {
                    actions.push(MediaAction::ConfirmLtr(slot));
                }
                stats.ack_ms.push(ms);
                if let Some(bps) = rc.on_ack_delay(ms, now.saturating_duration_since(start)) {
                    debug!(bps, delay_ms = ms, "rate control: ack delay");
                    actions.push(MediaAction::SetBitrate(bps as u64));
                }
                if let Some(at) = arrival {
                    let gap = stats
                        .last_ack_arrival
                        .and_then(|prev| at.duration_since(prev).ok());
                    // A burst starts after at least 5 ms without a matched ACK.
                    if gap.is_none_or(|d| d >= Duration::from_millis(5)) {
                        stats.ack_bursts += 1;
                        if let Some(d) = gap {
                            stats.burst_gaps_ms.push(d.as_secs_f64() * 1000.0);
                        }
                    }
                    stats.last_ack_arrival = Some(at);
                }
            } else {
                stats.unmatched += 1;
            }
        }
        RtcpEvent::RateControl { ref data, .. } => {
            if let Some(fb) = RateFeedback::parse(data) {
                stats.feedback = Some(fb);
            }
        }
        RtcpEvent::ReceiverReport { .. } | RtcpEvent::SenderReport { .. } => {}
        RtcpEvent::Sdes => {}
        other => {
            stats.other_rtcp += 1;
            if stats.other_rtcp <= 20 {
                info!(?other, "unhandled RTCP");
            }
        }
    }
}

fn apply_rtcp_events<B: FrameBuffer>(
    events: impl IntoIterator<Item = (RtcpEvent, Option<SystemTime>)>,
    tx_mux: &MuxTx,
    enc: &mut Encoder<B>,
    rc: &mut RateController,
    start: Instant,
    stats: &mut Stats,
    sent: &Mutex<SentTiles>,
) {
    let mut actions = Vec::new();
    let tile_count = enc.layout().tile_count;
    for (ev, arrival) in events {
        let now = Instant::now();
        actions.clear();
        {
            let mut ledger = sent.lock().unwrap();
            handle_rtcp_event(
                ev,
                arrival,
                now,
                start,
                tile_count,
                rc,
                stats,
                &mut ledger,
                &mut actions,
            );
        }
        for action in actions.drain(..) {
            match action {
                MediaAction::SetBitrate(bps) => enc.set_bitrate(bps),
                MediaAction::RequestKeyframe => enc.request_keyframe(None),
                MediaAction::RequestRefresh => enc.request_refresh(),
                MediaAction::ConfirmLtr(slot) => enc.confirm_ltr(slot),
                MediaAction::SendRetransmit(packet) => {
                    if tx_mux.send_or_fallback(&packet).is_ok() {
                        stats.retransmitted += 1;
                        if let Some(delay) = arrival.and_then(|at| at.elapsed().ok()) {
                            stats.repair_ms.push(delay.as_secs_f64() * 1000.0);
                        }
                    }
                }
            }
        }
    }
}

fn drain_rtcp<B: FrameBuffer>(
    tx_mux: &MuxTx,
    mux_rx: &MuxRx,
    rx: &mut RtcpFeedback,
    enc: &mut Encoder<B>,
    rc: &mut RateController,
    start: Instant,
    stats: &mut Stats,
    sent: &Mutex<SentTiles>,
) {
    let events = rx.drain_mux(mux_rx);
    apply_rtcp_events(events, tx_mux, enc, rc, start, stats, sent);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuous_token_bucket_pacer_and_effective_rate() {
        assert_eq!(effective_pace_bps(20_000_000, 0), 25_000_000);
        assert_eq!(effective_pace_bps(6_000_000, 9_872_000), 9_378_400);
        assert_eq!(effective_pace_bps(6_000_000, 20_000_000), 12_000_000);
        assert_eq!(effective_pace_bps(1_000_000, 160_000), 1_100_000);
        assert_eq!(effective_pace_bps(0, 0), 1);

        assert_eq!(max_frame_pace_duration(60), Duration::from_millis(25));
        assert_eq!(max_frame_pace_duration(240), Duration::from_millis(10));
        assert_eq!(max_frame_pace_duration(24), Duration::from_millis(35));

        let max_pace = max_frame_pace_duration(60);
        let base_no_bwe = effective_pace_bps(6_000_000, 0);
        // Normal P-frames fit under PACER_BURST_BYTES or base rate and stay unaccelerated.
        assert_eq!(
            frame_drain_pace_bps(
                6_000_000,
                base_no_bwe,
                0,
                false,
                3_600,
                Duration::ZERO,
                max_pace,
                1,
            ),
            base_no_bwe
        );
        assert_eq!(
            frame_drain_pace_bps(
                6_000_000,
                base_no_bwe,
                0,
                false,
                5_000,
                Duration::ZERO,
                max_pace,
                1,
            ),
            base_no_bwe
        );
        // Without BWE, an oversized inter strip is capped at 1.6x target_bps, whereas a 4-tile
        // IDR refresh divides MAX_REFRESH_PACE (60 ms) evenly across remaining tiles within
        // [8 Mbps, 16 Mbps] so keyframes assemble smoothly on 5G without 30+ Mbps microbursts.
        let inter_no_bwe = frame_drain_pace_bps(
            6_000_000,
            base_no_bwe,
            0,
            false,
            150_000,
            Duration::ZERO,
            max_pace,
            1,
        );
        assert_eq!(inter_no_bwe, 9_600_000);
        let idr_low_target_no_bwe = frame_drain_pace_bps(
            1_000_000,
            effective_pace_bps(1_000_000, 0),
            0,
            true,
            20_000,
            Duration::ZERO,
            MAX_REFRESH_PACE,
            4,
        );
        assert_eq!(idr_low_target_no_bwe, 8_000_000);
        // Tile 3 (last of 4, 45 ms elapsed -> 15 ms remaining) paces a 12.5 KB strip at ~7.2 Mbps.
        let idr_tile3_smooth = frame_drain_pace_bps(
            2_000_000,
            effective_pace_bps(2_000_000, 0),
            0,
            true,
            12_500,
            Duration::from_millis(45),
            MAX_REFRESH_PACE,
            1,
        );
        assert_eq!(idr_tile3_smooth, 7_200_000);
        let late_strip_no_bwe = frame_drain_pace_bps(
            1_000_000,
            effective_pace_bps(1_000_000, 0),
            0,
            false,
            40_000,
            Duration::from_millis(24),
            max_pace,
            1,
        );
        assert_eq!(late_strip_no_bwe, 1_600_000);
        // When RCTL reports high BWE, keyframes accelerate up to min(0.95 * bwe, 4.0 * target).
        let base_high_bwe = effective_pace_bps(6_000_000, 25_000_000);
        let idr_high_bwe = frame_drain_pace_bps(
            6_000_000,
            base_high_bwe,
            25_000_000,
            true,
            150_000,
            Duration::ZERO,
            max_pace,
            1,
        );
        assert_eq!(idr_high_bwe, 23_750_000);
        // When BWE matches a tight bottleneck, keyframes never burst above base_pace_bps.
        let base_tight_bwe = effective_pace_bps(3_000_000, 3_200_000);
        assert_eq!(
            frame_drain_pace_bps(
                3_000_000,
                base_tight_bwe,
                3_200_000,
                true,
                150_000,
                Duration::from_millis(24),
                max_pace,
                1,
            ),
            base_tight_bwe
        );

        let mut p = Pacer::new();
        let t0 = Instant::now();
        // Initial burst allowance (3600 B) drains with zero wait across strips/frames.
        assert_eq!(p.wait_for(1200, 8_000_000, 60, t0), Duration::ZERO);
        assert_eq!(p.wait_for(1200, 8_000_000, 60, t0), Duration::ZERO);
        assert_eq!(p.wait_for(1200, 8_000_000, 60, t0), Duration::ZERO);

        // Next 1200 B packet at 8 Mbps (1 MB/s) paces cleanly across subsequent call.
        let w1 = p.wait_for(1200, 8_000_000, 60, t0);
        assert!((w1.as_secs_f64() - 0.0012).abs() < 1e-6);

        // After advancing by w1, no deficit remains; next packet owes only its own byte time.
        let t1 = t0 + w1;
        let w2 = p.wait_for(1200, 8_000_000, 60, t1);
        assert!((w2.as_secs_f64() - 0.0012).abs() < 1e-6);

        // Idle gap refills tokens capped at PACER_BURST_BYTES (3600 B).
        let t_idle = t1 + Duration::from_secs(1);
        assert_eq!(p.wait_for(3600, 8_000_000, 60, t_idle), Duration::ZERO);
        assert!(p.wait_for(1200, 8_000_000, 60, t_idle) > Duration::ZERO);

        // High-refresh (240 Hz) at 1 Mbps still paces a 1350 B packet accurately (10.8 ms > 10 ms).
        let mut p_240 = Pacer::new();
        let t240 = Instant::now();
        let _ = p_240.wait_for(3600, 1_000_000, 240, t240);
        let w_240 = p_240.wait_for(1350, 1_000_000, 240, t240);
        assert!((w_240.as_secs_f64() - 0.0108).abs() < 1e-6);

        // Sudden bandwidth drop clamps queued backlog to 1.5 frame intervals (25 ms @ 60 fps).
        let mut p_drop = Pacer::new();
        let td = Instant::now();
        let _ = p_drop.wait_for(3600, 1_000_000, 60, td);
        let clamped = p_drop.wait_for(10_000, 1_000_000, 60, td);
        assert!((clamped.as_secs_f64() - 0.025).abs() < 1e-6);
    }

    #[test]
    fn post_input_wait_tracks_active_frame_interval() {
        let now = Instant::now();
        assert_eq!(
            next_capture_wait(true, false, true, Some(now), Duration::from_millis(8), now),
            Duration::from_millis(2)
        );
        assert_eq!(
            next_capture_wait(false, false, false, Some(now), Duration::from_millis(8), now),
            Duration::from_millis(20)
        );
        assert_eq!(
            next_capture_wait(
                false,
                false,
                true,
                Some(now - Duration::from_millis(3)),
                Duration::from_millis(8),
                now,
            ),
            Duration::from_millis(5)
        );
        // Throttled FPS slot pacing wakes at remaining frame_interval even without recent input.
        assert_eq!(
            next_capture_wait(
                false,
                true,
                false,
                Some(now - Duration::from_millis(21)),
                Duration::from_millis(33),
                now,
            ),
            Duration::from_millis(12)
        );
        assert_eq!(
            next_capture_wait(false, false, true, Some(now), Duration::from_millis(33), now),
            Duration::from_millis(20)
        );
        assert_eq!(
            next_capture_wait(
                false,
                false,
                true,
                Some(now - Duration::from_millis(10)),
                Duration::from_millis(8),
                now,
            ),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn adaptive_fps_scales_with_bpp_and_preserves_hysteresis_and_held_damage() {
        let retina_px = 1600_u64 * 3474; // 5.56 MP
        // Normal 2.5-8 Mbps on Retina keeps full 60 fps for responsive touch/pointer tracking.
        assert_eq!(adaptive_fps(60, 60, retina_px, 8_000_000), 60);
        assert_eq!(adaptive_fps(60, 60, retina_px, 2_500_000), 60);
        // Severe starvation at 1.2 Mbps (< 0.0045 bpp @ 60 Hz = 1.50 Mbps) steps down to 30 fps
        // and never drops below the 30 fps interactive floor.
        assert_eq!(adaptive_fps(60, 60, retina_px, 1_200_000), 30);
        assert_eq!(adaptive_fps(60, 30, retina_px, 1_000_000), 30);
        // Hysteresis holds 30 fps at 1.9 Mbps (< 0.0065 bpp @ 60 Hz = 2.17 Mbps) and restores 60 fps at 2.3 Mbps.
        assert_eq!(adaptive_fps(60, 30, retina_px, 1_900_000), 30);
        assert_eq!(adaptive_fps(60, 30, retina_px, 2_300_000), 60);

        // 4K @ 120 Hz steps 120 -> 60 -> 30 cleanly under tight bitrates.
        let uhd_px = 3840_u64 * 2160;
        assert_eq!(adaptive_fps(120, 120, uhd_px, 8_000_000), 120);
        assert_eq!(adaptive_fps(120, 120, uhd_px, 3_000_000), 60);
        assert_eq!(adaptive_fps(120, 60, uhd_px, 1_500_000), 30);

        // Replacing a held frame merges incremental damage rects across coalesced captures.
        let now = Instant::now();
        let r1 = crate::encode::Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let r2 = crate::encode::Rect {
            x: 200,
            y: 300,
            width: 50,
            height: 50,
        };
        let mut held = None;
        assert!(!replace_held_frame(
            &mut held,
            crate::capture::Frame {
                seq: 1,
                buffer: Arc::new(DummyBuffer(1600, 3474)),
                damage: vec![r1],
                presented: None,
                requested_at: now,
                ready_at: now,
            },
        ));
        assert!(replace_held_frame(
            &mut held,
            crate::capture::Frame {
                seq: 2,
                buffer: Arc::new(DummyBuffer(1600, 3474)),
                damage: vec![r2],
                presented: None,
                requested_at: now,
                ready_at: now,
            },
        ));
        let merged = held.unwrap();
        assert_eq!(merged.seq, 2);
        assert_eq!(merged.damage, vec![r2, r1]);
    }

    fn protected_report(tx: &mut SrtpContext, malformed: bool) -> Vec<u8> {
        let mut pkt = vec![0x80, rtcp::PT_RR, 0, 1, 0, 0, 0, 7];
        if malformed {
            pkt[3] = 10;
        }
        tx.protect_rtcp(&mut pkt).unwrap();
        pkt
    }

    #[test]
    fn rtcp_feedback_deadlines_and_recovery() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = RtcpFeedback::new(&key);
        let start = Instant::now();
        let tick = Duration::from_millis(1);
        assert!(rx.check_timeout(start, start + FIRST_RTCP_TIMEOUT).is_ok());
        assert!(
            rx.check_timeout(start, start + FIRST_RTCP_TIMEOUT + tick)
                .is_err()
        );

        let first = start + Duration::from_secs(2);
        assert_eq!(
            rx.accept(protected_report(&mut tx, false), first),
            [RtcpEvent::ReceiverReport {
                ssrc: 7,
                blocks: Vec::new()
            }]
        );
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT)
                .is_ok()
        );
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT + tick)
                .is_err()
        );

        let resumed = first + RTCP_SILENCE_TIMEOUT - tick;
        rx.accept(protected_report(&mut tx, false), resumed);
        assert!(
            rx.check_timeout(start, first + RTCP_SILENCE_TIMEOUT + tick)
                .is_ok()
        );
        assert_eq!(rx.valid, 2);
    }

    #[test]
    fn rtcp_feedback_rejected_packets_do_not_postpone_fallback() {
        let key = [7; KEY_LEN];
        let start = Instant::now();
        for established in [false, true] {
            let mut tx = SrtpContext::new(&key);
            let mut rx = RtcpFeedback::new(&key);
            let first = start + Duration::from_secs(1);
            if established {
                rx.accept(protected_report(&mut tx, false), first);
            }
            let late = start + FIRST_RTCP_TIMEOUT + Duration::from_secs(1);
            assert!(rx.accept(vec![0; 24], late).is_empty());
            let mut corrupt = protected_report(&mut tx, false);
            *corrupt.last_mut().unwrap() ^= 1;
            assert!(rx.accept(corrupt, late).is_empty());
            assert!(rx.accept(protected_report(&mut tx, true), late).is_empty());
            assert_eq!(rx.last_received, established.then_some(first));
            assert_eq!((rx.non_rtcp, rx.unprotect_failed, rx.malformed), (1, 1, 1));
            assert_eq!(rx.valid, u64::from(established));
            assert_eq!(rx.received, 3 + u64::from(established));
            assert!(rx.check_timeout(start, late).is_err());
        }
    }

    #[test]
    fn rtcp_feedback_unknown_packet_type_still_counts_as_liveness() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = RtcpFeedback::new(&key);
        let start = Instant::now();
        let now = start + FIRST_RTCP_TIMEOUT;
        let mut pkt = vec![0x80, 210, 0, 1, 0, 0, 0, 7];
        tx.protect_rtcp(&mut pkt).unwrap();
        assert!(matches!(
            rx.accept(pkt, now).as_slice(),
            [RtcpEvent::Other { pt: 210, .. }]
        ));
        assert_eq!(rx.last_received, Some(now));
        assert!(rx.check_timeout(start, now + RTCP_SILENCE_TIMEOUT).is_ok());
    }

    #[test]
    fn rtcp_feedback_compound_packet_must_parse_in_full() {
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = RtcpFeedback::new(&key);
        let start = Instant::now();
        let mut compound = vec![0x80, rtcp::PT_RR, 0, 1, 0, 0, 0, 7];
        compound.extend_from_slice(&[0x81, rtcp::PT_SDES, 0, 2, 0, 0, 0, 7, 1, 1, b'x', 0]);
        let mut valid = compound.clone();
        tx.protect_rtcp(&mut valid).unwrap();
        assert_eq!(
            rx.accept(valid, start),
            [
                RtcpEvent::ReceiverReport {
                    ssrc: 7,
                    blocks: Vec::new()
                },
                RtcpEvent::Sdes
            ]
        );

        compound[11] = 10;
        tx.protect_rtcp(&mut compound).unwrap();
        let late = start + RTCP_SILENCE_TIMEOUT + Duration::from_millis(1);
        assert!(rx.accept(compound, late).is_empty());
        assert_eq!(rx.last_received, Some(start));
        assert_eq!((rx.received, rx.valid, rx.malformed), (2, 1, 1));
        assert!(rx.check_timeout(start, late).is_err());
    }

    #[test]
    fn rtcp_feedback_drains_only_one_batch() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(viewer.local_addr().unwrap()).unwrap();
        viewer.connect(sock.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();
        let key = [7; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = RtcpFeedback::new(&key);
        for _ in 0..=MAX_RTCP_BATCH {
            viewer.send(&protected_report(&mut tx, false)).unwrap();
        }
        assert_eq!(rx.drain(&sock).len(), MAX_RTCP_BATCH);
        assert_eq!(rx.received, MAX_RTCP_BATCH as u64);
        assert_eq!(rx.drain(&sock).len(), 1);
        assert!(rx.drain(&sock).is_empty());
        assert_eq!(rx.valid, (MAX_RTCP_BATCH + 1) as u64);
        assert_eq!(rx.recv_errors, 0);
    }

    #[derive(Clone)]
    struct DummyBuffer(u32, u32);

    impl FrameBuffer for DummyBuffer {
        fn size(&self) -> (u32, u32) {
            (self.0, self.1)
        }
    }

    #[test]
    fn repeat_frame_damage_matches_post_input_flag() {
        let now = Instant::now();
        let frame = crate::capture::Frame {
            seq: 7,
            buffer: Arc::new(DummyBuffer(1920, 1080)),
            damage: Vec::new(),
            presented: Some(Duration::from_millis(42)),
            requested_at: now,
            ready_at: now,
        };
        let keepalive = repeat_frame(&frame, false);
        assert!(keepalive.damage.is_empty());
        assert_eq!(keepalive.presented, None);
        assert_eq!(keepalive.seq, 7);

        let post_input = repeat_frame(&frame, true);
        assert_eq!(
            post_input.damage,
            vec![crate::encode::Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }]
        );
        assert_eq!(post_input.presented, None);
        assert_eq!(post_input.seq, 7);
    }

    #[test]
    fn sans_io_nack_emits_retransmit_and_respects_cooldown() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig::default());
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut pkt = vec![0x80, 100, 0, 15, 0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3];
        pkt[2..4].copy_from_slice(&15u16.to_be_bytes());
        sent.remember_rtp(pkt.clone());

        let mut actions = Vec::new();
        let ev = RtcpEvent::GenericNack {
            media_ssrc: 0xaabb_ccdd,
            sequences: vec![15, 16],
        };
        handle_rtcp_event(
            ev.clone(),
            None,
            start,
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(actions, [MediaAction::SendRetransmit(pkt.clone())]);
        assert_eq!(stats.nack_requests, 2);
        assert_eq!(stats.last_nack, Some(start));

        // Duplicate NACK at +10 ms is cooled down; at +20 ms retries cleanly.
        actions.clear();
        handle_rtcp_event(
            ev.clone(),
            None,
            start + Duration::from_millis(10),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.is_empty());

        handle_rtcp_event(
            ev,
            None,
            start + Duration::from_millis(20),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(actions, [MediaAction::SendRetransmit(pkt)]);
    }

    #[test]
    fn sans_io_fir_dedupes_within_window_and_burst_triggers_rate_backoff() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig {
            min_bps: 1_000_000,
            start_bps: 10_000_000,
            max_bps: 20_000_000,
        });
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut actions = Vec::new();
        let fir = RtcpEvent::KeyframeRequest { ssrc: 7 };

        // First FIR requests a keyframe; second at +200 ms is deduped.
        handle_rtcp_event(
            fir.clone(),
            None,
            start,
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(actions, [MediaAction::RequestKeyframe]);

        actions.clear();
        handle_rtcp_event(
            fir.clone(),
            None,
            start + Duration::from_millis(200),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.is_empty());

        // Third FIR at +500 ms re-arms keyframe AND completes 3-FIR burst -> bitrate backoff.
        handle_rtcp_event(
            fir,
            None,
            start + Duration::from_millis(500),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(stats.firs, 3);
        assert_eq!(
            actions,
            [
                MediaAction::SetBitrate(7_000_000),
                MediaAction::RequestKeyframe,
            ]
        );

        // Consecutive unacked refreshes back off (next window = 540 ms, so +900 ms is suppressed,
        // +1050 ms fires), then reset immediately once a refresh DonAck arrives.
        actions.clear();
        handle_rtcp_event(
            RtcpEvent::KeyframeRequest { ssrc: 7 },
            None,
            start + Duration::from_millis(900),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.is_empty());

        handle_rtcp_event(
            RtcpEvent::KeyframeRequest { ssrc: 7 },
            None,
            start + Duration::from_millis(1050),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(actions, [MediaAction::RequestKeyframe]);

        let t_sent = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        sent.sent_with_meta(0x5555, t_sent, None, true);
        actions.clear();
        handle_rtcp_event(
            RtcpEvent::DonAck {
                ssrc: 7,
                don: 0x5555,
            },
            Some(t_sent + Duration::from_millis(20)),
            start + Duration::from_millis(1100),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(stats.unacked_refreshes, 0);

        // With high RTT (360 ms -> 1.75x = 630 ms base), refresh dedupes at +500 ms and fires at +650 ms.
        stats.on_rtt(360.0);
        stats.rtt_ewma_ms = Some(360.0);
        actions.clear();
        handle_rtcp_event(
            RtcpEvent::SliceLoss {
                ssrc: 7,
                media_ssrc: 2,
            },
            None,
            start + Duration::from_millis(1550),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(
            !actions.contains(&MediaAction::RequestRefresh),
            "suppressed within 1.75 * RTT (630 ms): {actions:?}"
        );
        actions.clear();
        handle_rtcp_event(
            RtcpEvent::SliceLoss {
                ssrc: 7,
                media_ssrc: 2,
            },
            None,
            start + Duration::from_millis(1700),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.contains(&MediaAction::RequestRefresh));
    }

    #[test]
    fn sans_io_don_ack_matching_and_burst_gaps() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig::default());
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut actions = Vec::new();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(100);

        sent.sent(0x1234_5678, base);
        sent.sent(0x0000_0009, base + Duration::from_millis(2));
        sent.sent(0x0000_000a, base + Duration::from_millis(10));

        // Single-tile matches full 32-bit key.
        handle_rtcp_event(
            RtcpEvent::DonAck {
                ssrc: 1,
                don: 0x1234_5678,
            },
            Some(base + Duration::from_millis(4)),
            start,
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        // Multi-tile matches low 16-bit key even when upper bits are set.
        handle_rtcp_event(
            RtcpEvent::DonAck {
                ssrc: 1,
                don: 0x00ff_0009,
            },
            Some(base + Duration::from_millis(6)),
            start,
            start,
            4,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        // Another ACK >= 5 ms later starts a second burst.
        handle_rtcp_event(
            RtcpEvent::DonAck {
                ssrc: 1,
                don: 0x0000_000a,
            },
            Some(base + Duration::from_millis(12)),
            start,
            start,
            4,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        // Unknown DON increments unmatched.
        handle_rtcp_event(
            RtcpEvent::DonAck {
                ssrc: 1,
                don: 0x9999,
            },
            Some(base + Duration::from_millis(15)),
            start,
            start,
            4,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );

        assert_eq!(stats.acks, 4);
        assert_eq!(stats.unmatched, 1);
        assert_eq!(stats.ack_ms, [4.0, 4.0, 2.0]);
        assert_eq!(stats.ack_bursts, 2);
        assert_eq!(stats.burst_gaps_ms, [6.0]);
    }

    #[test]
    fn sans_io_receiver_report_computes_rtt_from_remembered_sr() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig::default());
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut actions = Vec::new();
        let sent_at = SystemTime::UNIX_EPOCH + Duration::from_secs(50);

        sent.remember_report(42, 0xabcd_0001, sent_at);
        let ev = RtcpEvent::ReceiverReport {
            ssrc: 7,
            blocks: vec![rtcp::ReportBlock {
                ssrc: 42,
                last_sr: 0xabcd_0001,
                delay_since_last_sr: 32_768, // 0.5 s
                ..Default::default()
            }],
        };
        handle_rtcp_event(
            ev,
            Some(sent_at + Duration::from_millis(512)),
            start,
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(stats.report_rtt_ms, [12.0]);
    }

    #[test]
    fn sans_io_srtcp_rctl_roundtrip_emits_bitrate_action() {
        let key = [0x33; KEY_LEN];
        let mut tx = SrtpContext::new(&key);
        let mut rx = RtcpFeedback::new(&key);
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig {
            min_bps: 1_000_000,
            start_bps: 20_000_000,
            max_bps: 60_000_000,
        });
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();

        // Build RCTL APP packet reporting BWE = 10 Mbps.
        let mut rctl = [0u8; 20];
        rctl[0] = 0x80;
        rctl[2..4].copy_from_slice(&4u16.to_be_bytes());
        rctl[18..20].copy_from_slice(&10_000u16.to_be_bytes());
        let mut pkt = vec![0x81, rtcp::PT_APP, 0, 7];
        pkt.extend_from_slice(&7u32.to_be_bytes());
        pkt.extend_from_slice(&rtcp::APP_RATE_CONTROL);
        pkt.extend_from_slice(&rctl);
        tx.protect_rtcp(&mut pkt).unwrap();

        let now = start + Duration::from_secs(1);
        let events = rx.accept(pkt, now);
        let mut actions = Vec::new();
        for ev in events {
            handle_rtcp_event(
                ev,
                None,
                now,
                start,
                1,
                &mut rc,
                &mut stats,
                &mut sent,
                &mut actions,
            );
        }
        assert_eq!(actions, [MediaAction::SetBitrate(9_000_000)]);
        assert_eq!(stats.feedback.unwrap().bwe_bps, 10_000_000);
    }

    #[test]
    fn sans_io_sli_and_afb_update_stats_without_other_rtcp_noise() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig::default());
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut actions = Vec::new();

        handle_rtcp_event(
            RtcpEvent::ApplicationFeedback {
                ssrc: 1,
                media_ssrc: 2,
                data: vec![0, 0, 0, 6],
            },
            None,
            start + Duration::from_millis(100),
            start,
            4,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.is_empty());
        assert_eq!(stats.other_rtcp, 0);

        handle_rtcp_event(
            RtcpEvent::SliceLoss {
                ssrc: 1,
                media_ssrc: 2,
            },
            None,
            start + Duration::from_millis(200),
            start,
            4,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert_eq!(stats.sli, 1);
        assert_eq!(stats.other_rtcp, 0);
        assert_eq!(
            actions,
            [
                MediaAction::SetBitrate(17_000_000),
                MediaAction::RequestRefresh
            ]
        );
    }

    #[test]
    fn sender_aborts_immediately_on_stop_and_tracks_sent_frames() {
        use crate::encode::{EncodeTimings, EncodedFrame, EncodedTile, StripPart};

        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(peer.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let sent_frames = Arc::new(AtomicU64::new(0));
        let pacing_bps = Arc::new(AtomicU32::new(20_000_000));
        let bwe_bps = Arc::new(AtomicU32::new(0));
        let pacing_fps = Arc::new(AtomicU32::new(60));
        let send_stats = Arc::new(Mutex::new(SendStats::default()));
        let sent = Arc::new(Mutex::new(SentTiles::new()));
        let key = [0x11; KEY_LEN];

        let mut sender = Sender {
            stop: stop.clone(),
            sent_frames: sent_frames.clone(),
            tx_mux: MuxTx::for_test(sock, peer.local_addr().unwrap()),
            pacing_bps: pacing_bps.clone(),
            bwe_bps,
            pacing_fps: pacing_fps.clone(),
            ip_udp_overhead: 28,
            pacer: Pacer::new(),
            pk: Packetizer::new(PacketizerConfig::new(0x1234, 100, 2, (1280, 720))),
            tx: SrtpContext::new(&key),
            ssrc: 0x1234,
            remote_ssrc: 0x5678,
            tiles: 2,
            start: Instant::now(),
            ts_offset: 0,
            frame_ts: 0,
            frame_send_time: Duration::ZERO,
            packets: 0,
            octets: 0,
            last_sr: Instant::now(),
            stats: send_stats,
            send_errors_logged: 0,
            sent,
        };

        let mut nal = vec![0, 0, 1, 0x02, 0x01];
        nal.resize(5000, 0xAB);

        let make_strip = |seq, tile, first, last| EncodedFrame {
            strip: Some(StripPart {
                first,
                last,
                refresh: false,
            }),
            seq,
            changed_tiles: [true, true, false, false],
            tiles: vec![EncodedTile {
                index: tile,
                keyframe: false,
                ltr_refresh: false,
                ltr_mark_slot: None,
                data: nal.clone(),
            }],
            timings: EncodeTimings::default(),
            presented: None,
            frame_size: (1280, 720),
        };

        // First strip does not advance sent_frames; final strip advances it once.
        sender.send_frame(make_strip(0, 0, true, false));
        assert_eq!(sent_frames.load(Ordering::Acquire), 0);
        sender.send_frame(make_strip(0, 1, false, true));
        assert_eq!(sent_frames.load(Ordering::Acquire), 1);

        // Queue 30 slow frames behind a 100 kbps ceiling and verify stop aborts without draining.
        pacing_bps.store(100_000, Ordering::Relaxed);
        pacing_fps.store(30, Ordering::Relaxed);
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        for seq in 1..=30 {
            frame_tx.send(Ok(make_strip(seq, 0, true, true))).unwrap();
        }
        let handle = std::thread::spawn(move || sender.run(frame_rx));
        std::thread::sleep(Duration::from_millis(20));

        let t_stop = Instant::now();
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert!(t_stop.elapsed() < Duration::from_millis(200));
        assert!(sent_frames.load(Ordering::Acquire) < 31);
        drop(frame_tx);
    }
}
