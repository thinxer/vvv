// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! The High Performance media pipeline: capture, encode, packetize, SRTP, and RTCP handling.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use tracing::{debug, info, warn};

use crate::capture::FrameBuffer;

use crate::capture::monotonic_now;
use crate::encode::{Encoder, EncoderFactory, TileLayout};
use crate::hp::packetizer::{Packetizer, PacketizerConfig, rtp_timestamp};
use crate::hp::ratecontrol::{PACER_SHARE, RateConfig, RateController, RateDecision, RateFeedback};
use crate::hp::rtcp::{self, RtcpEvent};
use crate::hp::srtp::{self, SrtpContext};
use crate::hp::stream::{LONG_FRAME, adaptive_fps};
use crate::hp::udp_mux::{InboundRtcp, MuxRx, MuxTx};
use crate::rfb::media::KEY_LEN;

mod ack_timing;
use ack_timing::SentTiles;
mod traffic;
use std::time::SystemTime;
use traffic::{Counts, PACER_BURST_BYTES, Pacer, Traffic, bps};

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
/// Single-tile LTR streams (e.g. Marionette) recover via a compact P-frame rather than a 4-tile
/// IDR, so allow fast RTT-paced SLI retries (~120 ms on low-RTT links) to avoid 0.5-1.1s freezes.
const SLI_SINGLE_TILE_DEDUPE: Duration = Duration::from_millis(120);
const SLI_SINGLE_TILE_DEDUPE_MAX: Duration = Duration::from_millis(450);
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
    rr_highest_seq: Option<u32>,
    rr_max_fraction_lost: Option<u8>,
    stale_feedback: u64,
    last_ack_arrival: Option<SystemTime>,
    ack_bursts: usize,
    burst_gaps_ms: Vec<f64>,
    unmatched: u64,
    other_rtcp: u64,
    nack_requests: u64,
    confirmed_tiles: u64,
    ack_associated_wire_bytes: u64,
    last_nack: Option<Instant>,
    /// Latest receiver feedback (RCTL): bandwidth estimate and one-way relative delay.
    feedback: Option<RateFeedback>,
    last_refresh: Option<Instant>,
    rtt_ewma_ms: Option<f64>,
    unacked_refreshes: u32,
    retried_refresh: bool,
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

    fn refresh_dedupe_window(&self, single_tile_sli: bool) -> Duration {
        let (floor, ceiling) = if single_tile_sli {
            (SLI_SINGLE_TILE_DEDUPE, SLI_SINGLE_TILE_DEDUPE_MAX)
        } else {
            (FIR_DEDUPE, FIR_DEDUPE_MAX)
        };
        let base_ms =
            (floor.as_secs_f64() * 1000.0).max(self.rtt_ewma_ms.map_or(0.0, |rtt| rtt * 1.75));
        let scale = match self.unacked_refreshes {
            0 | 1 => 1.0,
            2 => 1.35,
            _ => 1.75,
        };
        let cap_ms = (ceiling.as_secs_f64() * 1000.0).max(base_ms);
        Duration::from_secs_f64((base_ms * scale).min(cap_ms) / 1000.0)
    }

    // Retry an unanswered viewer request once when packet delivery recovers.
    // A full IDR can occupy a slow link for seconds, so never loop on silence.
    fn retry_refresh(&mut self, now: Instant) -> bool {
        if self.retried_refresh
            || self.unacked_refreshes == 0
            || self
                .last_refresh
                .is_none_or(|t| now.duration_since(t) < FIR_BACKOFF_RESET)
            || !self.allow_refresh(now, true)
        {
            return false;
        }
        self.retried_refresh = true;
        true
    }

    fn allow_refresh(&mut self, now: Instant, single_tile_sli: bool) -> bool {
        if let Some(last) = self.last_refresh {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < self.refresh_dedupe_window(single_tile_sli) {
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
    repair_ms: Vec<f64>,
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

const TX_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const FPS_UPGRADE_HOLD: Duration = Duration::from_secs(1);
/// Drain pace bounds and assembly window for multi-tile IDR refreshes when receiver BWE is absent
/// (`bwe_bps == 0`), pacing all 4 tiles evenly across `MAX_REFRESH_PACE` (~60 ms) so 4-tile
/// viewers (e.g. Ferry) assemble keyframes reliably without microbursting cellular queues.
const MAX_REFRESH_PACE: Duration = Duration::from_millis(60);
const NON_RCTL_MIN_REFRESH_DRAIN_BPS: f64 = 8_000_000.0;
const NON_RCTL_MAX_REFRESH_DRAIN_BPS: f64 = 16_000_000.0;

fn max_frame_pace_duration(fps: u32) -> Duration {
    Duration::from_secs_f64((1.5 / f64::from(fps.max(1))).clamp(0.010, 0.035))
}

/// Computes the single token-bucket wire pacing rate (bps) for one whole encoded frame:
/// - Single-tile streams (`tiles == 1`) have no multi-SSRC assembly timeout, so keep pacing
///   headroom tight (`[1.10x, 1.35x] target_bps` base, `<= 1.75x` on refreshes) to prevent
///   optimistic `RCTL` BWE reports from microbursting policed relays or wireless links.
/// - Multi-tile streams (`tiles > 1`) allow `[1.10x, 2.00x]` base and up to `4.0x` under high
///   `RCTL` BWE (or `[8 Mbps, 16 Mbps]` across `MAX_REFRESH_PACE` without `RCTL`).
fn frame_pace_bps(
    target_bps: u32,
    bwe_bps: u32,
    fps: u32,
    tiles: usize,
    is_refresh: bool,
    coded_bytes: usize,
) -> u32 {
    let t = f64::from(target_bps);
    let single = tiles <= 1;
    let bwe_headroom = f64::from(bwe_bps) * PACER_SHARE;
    let (default_mult, bwe_cap_mult) = if single { (1.20, 1.35) } else { (1.25, 2.00) };
    let base = if bwe_bps > 0 {
        bwe_headroom.clamp(t * 1.10, t * bwe_cap_mult)
    } else {
        t * default_mult
    };
    if coded_bytes <= PACER_BURST_BYTES as usize {
        return base.round().clamp(1.0, f64::from(u32::MAX)) as u32;
    }
    let multi_no_bwe_refresh = !single && is_refresh && bwe_bps == 0;
    let ceiling = if bwe_bps > 0 {
        let burst = match (single, is_refresh) {
            (true, true) => 1.75,
            (true, false) => 1.50,
            (false, true) => 4.00,
            (false, false) => 2.00,
        };
        bwe_headroom.clamp(base, (t * burst).max(base))
    } else if multi_no_bwe_refresh {
        (t * 2.5)
            .clamp(
                NON_RCTL_MIN_REFRESH_DRAIN_BPS,
                NON_RCTL_MAX_REFRESH_DRAIN_BPS,
            )
            .max(base)
    } else {
        let burst = if is_refresh { 1.75 } else { 1.60 };
        (t * burst).max(base)
    };
    let window = if multi_no_bwe_refresh {
        MAX_REFRESH_PACE.max(max_frame_pace_duration(fps))
    } else {
        max_frame_pace_duration(fps)
    };
    let drain = (coded_bytes as f64 * 1.08 * 8.0) / window.as_secs_f64();
    drain
        .clamp(base, ceiling)
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32
}

fn ip_udp_overhead(peer: SocketAddr) -> usize {
    if peer.ip().to_canonical().is_ipv4() {
        28
    } else {
        48
    }
}

/// Computes the live wire pacing rate from the latest rate-control limits:
/// - When bursts are suppressed (recent loss or stale RCTL), disables optimistic refresh/BWE burst
///   acceleration while retaining base wire-overhead headroom (`1.20x` single-tile / `1.25x`
///   multi-tile) so the pacer does not permanently starve behind the encoder.
/// - The controller supplies a pacing ceiling that accounts for the receiver estimate,
///   probes and backoff. Reserve 5% headroom even when backoff takes it below the
///   encoder's quality floor or the receiver estimate expires.
fn live_frame_pace(
    decision: RateDecision,
    fps: u32,
    tiles: usize,
    refresh: bool,
    coded_bytes: usize,
) -> u32 {
    let target = decision.pacing_base_bps;
    let bwe = decision.bandwidth_bps.unwrap_or_default();
    let nominal = if !decision.allow_burst {
        frame_pace_bps(target, 0, fps, tiles, false, 0)
    } else {
        frame_pace_bps(target, bwe, fps, tiles, refresh, coded_bytes)
    };
    if bwe == 0 {
        nominal
    } else {
        nominal.min(((f64::from(bwe) * PACER_SHARE) as u32).max(1))
    }
}

/// The sender alone owns the pacer. Both original and cached encrypted packets pass through it.
fn send_one_repair(
    traffic: &Traffic,
    pacer: &mut Pacer,
    rate: impl Fn() -> u32,
    stop: &AtomicBool,
    tx_mux: &MuxTx,
    overhead: usize,
    stats: &Mutex<SendStats>,
) -> bool {
    let Some(repair) = traffic.pop(Instant::now()) else {
        return false;
    };
    let len = repair.packet.len();
    if !pacer.acquire(len + overhead, rate, stop, Some(repair.deadline)) {
        traffic.drop_repair();
        return true;
    }
    match traffic.submit(len, overhead, true, || {
        tx_mux.send_or_fallback(&repair.packet)
    }) {
        Ok(_) => {
            if let Some(delay) = repair.arrival.and_then(|at| at.elapsed().ok()) {
                stats
                    .lock()
                    .unwrap()
                    .repair_ms
                    .push(delay.as_secs_f64() * 1000.0);
            }
        }
        Err(_) => {
            stats.lock().unwrap().send_errors += 1;
        }
    }
    true
}

trait Wake: Send + Sync {
    fn wake(&self);
}

struct Sender {
    stop: Arc<AtomicBool>,
    sent_frames: Arc<AtomicU64>,
    encode_wake: Option<Arc<dyn Wake>>,
    tx_mux: MuxTx,
    pacing_fps: Arc<AtomicU32>,
    traffic: Arc<Traffic>,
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
    has_sent_frame: bool,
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
            // Idle repair traffic uses the same pacer bucket. Poll for a new frame after
            // each repair rather than draining an entire repair burst ahead of new video.
            let rate = || {
                live_frame_pace(
                    self.traffic.decision(),
                    self.pacing_fps.load(Ordering::Relaxed),
                    self.tiles,
                    false,
                    0,
                )
            };
            let repaired = send_one_repair(
                &self.traffic,
                &mut self.pacer,
                rate,
                &self.stop,
                &self.tx_mux,
                self.ip_udp_overhead,
                &self.stats,
            );
            let timeout = if repaired {
                Duration::ZERO
            } else {
                Duration::from_millis(15)
            };
            match frames.recv_timeout(timeout) {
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

    fn next_frame_ts(&mut self, presented: Option<Duration>) -> u32 {
        let elapsed = self.start.elapsed();
        let age = presented.map_or(Duration::ZERO, |capture| {
            monotonic_now().saturating_sub(capture)
        });
        let raw = rtp_timestamp(elapsed.saturating_sub(age), self.ts_offset);
        let ts = if self.has_sent_frame && (raw.wrapping_sub(self.frame_ts) as i32) <= 0 {
            self.frame_ts.wrapping_add(1)
        } else {
            raw
        };
        self.has_sent_frame = true;
        self.frame_ts = ts;
        ts
    }

    fn send_frame(&mut self, out: crate::encode::EncodedFrame) {
        let t0 = Instant::now();
        let mut don = self.pk.next_don();
        let frame_ts = self.next_frame_ts(out.presented);
        let mut first_sent = None;
        let mut errors = 0u64;
        let mut tile_submitted = 0u64;
        let ltr_mark_slot = (self.tiles == 1)
            .then(|| out.tiles.first().and_then(|t| t.ltr_mark_slot))
            .flatten();
        let is_refresh = out.tiles.iter().any(|t| t.keyframe || t.ltr_refresh);
        let coded_bytes: usize = out.tiles.iter().map(|t| t.data.len()).sum();
        self.traffic.offer_coded(coded_bytes);
        let rate = || {
            live_frame_pace(
                self.traffic.decision(),
                self.pacing_fps.load(Ordering::Relaxed),
                self.tiles,
                is_refresh,
                coded_bytes,
            )
        };
        let initial_pace = rate();
        self.traffic.frames.lock().unwrap().begin(
            self.start.elapsed(),
            coded_bytes,
            initial_pace,
            self.pacing_fps.load(Ordering::Relaxed),
            is_refresh,
        );
        let emit = |mut pkt: Vec<u8>| {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            // Service at most one repair before each primary packet; never block the RTCP thread.
            send_one_repair(
                &self.traffic,
                &mut self.pacer,
                rate,
                &self.stop,
                &self.tx_mux,
                self.ip_udp_overhead,
                &self.stats,
            );
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            // The marker is the last packet of this tile. Record only successful sends.
            let marker = pkt[1] & 0x80 != 0;
            if self.tx.protect_rtp(&mut pkt).is_err() {
                errors += 1;
                if marker {
                    don = don.wrapping_add(1);
                    tile_submitted = 0;
                }
                return;
            }
            let len = pkt.len();
            let wire_len = len + self.ip_udp_overhead;
            self.traffic.offer_primary(wire_len);
            if !self.pacer.acquire(wire_len, rate, &self.stop, None) {
                return;
            }
            let sent_at = marker.then(SystemTime::now);
            let result = self.traffic.submit(len, self.ip_udp_overhead, false, || {
                self.tx_mux.send_or_fallback(&pkt)
            });
            let sent_ok = result.is_ok();
            if sent_ok {
                self.traffic
                    .frames
                    .lock()
                    .unwrap()
                    .sent(wire_len, self.pacer.last_bps());
                self.packets = self.packets.wrapping_add(1);
                self.octets = self.octets.wrapping_add(len as u32);
                tile_submitted += wire_len as u64;
                first_sent.get_or_insert_with(monotonic_now);
                let mut tracker = self.sent.lock().unwrap();
                if let Some(at) = sent_at {
                    // RootShell echoes the full RTP timestamp for a single-picture stream.
                    let key = if self.tiles == 1 {
                        frame_ts
                    } else {
                        u32::from(don)
                    };
                    tracker.sent_with_meta_bytes(
                        key,
                        at,
                        ltr_mark_slot,
                        is_refresh,
                        tile_submitted,
                    );
                }
                tracker.remember_rtp(pkt);
            }
            if marker {
                don = don.wrapping_add(1);
                tile_submitted = 0;
            }
            if let Err(e) = result {
                errors += 1;
                if errors == 1 && self.send_errors_logged < 10 {
                    self.send_errors_logged += 1;
                    warn!(len, frame_bytes = coded_bytes, "HP video send failed: {e}");
                }
            }
        };
        self.pk.packetize_tiles(&out.tiles, frame_ts, emit);
        let send_elapsed = t0.elapsed();
        self.traffic.frames.lock().unwrap().finish();
        self.sent_frames.fetch_add(1, Ordering::Release);
        if let Some(wake) = &self.encode_wake {
            wake.wake();
        }
        let now = monotonic_now();
        if send_elapsed >= LONG_FRAME {
            debug!(
                target: "hp_video", ssrc = self.ssrc, seq = out.seq, is_refresh,
                coded_bytes, send_ms = send_elapsed.as_millis() as u64,
                initial_pace, end_pace = self.pacer.last_bps(), "slow frame send"
            );
        }
        let mut st = self.stats.lock().unwrap();
        st.send_errors += errors;
        if let (Some(capture), Some(sent)) = (out.presented, first_sent) {
            st.present_to_first_ms
                .push(sent.saturating_sub(capture).as_secs_f64() * 1e3);
        }
        st.frames_window += 1;
        if let Some(p) = out.presented.filter(|&p| now > p) {
            st.present_to_sent_ms.push((now - p).as_secs_f64() * 1e3);
        }
        st.diff_ms.push(out.timings.diff.as_secs_f64() * 1e3);
        st.convert_ms.push(out.timings.convert.as_secs_f64() * 1e3);
        st.encode_ms.push(out.timings.encode.as_secs_f64() * 1e3);
        st.send_ms.push(send_elapsed.as_secs_f64() * 1e3);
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

pub(super) fn run_media<B: FrameBuffer>(
    p: MediaParams<B>,
    stop: Arc<AtomicBool>,
) -> Result<MediaEnd> {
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
    let (w, h) = p.stream_size;
    let layout = if p.tiles == 1 {
        TileLayout::single(w, h)
    } else {
        TileLayout::new(w, h)
    };
    let initial_fps = p.fps.clamp(1, 240);
    let pixels = u64::from(w) * u64::from(h);
    let base = if p.low_bandwidth {
        RateConfig::low_bandwidth()
    } else {
        RateConfig::default().with_pixels(pixels)
    };
    let rate_cfg = base.with_cap(p.bitrate_cap);
    let mut rc =
        RateController::new_session_for_mode(rate_cfg, p.remembered_target_bps, p.low_bandwidth);
    p.live_target_bps.store(rc.target_bps(), Ordering::Relaxed);
    let mut enc =
        p.encoder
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
        min_bps = rate_cfg.min_bps,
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

    // Negotiation may repaint an idle source in a different dynamic range.
    // Sample the first frame only after the new media mode has taken effect.
    let Some(first) = first_frame(&mut cap, &stop)? else {
        return Ok(MediaEnd::Stopped);
    };
    let (width, height) = first.buffer.size();
    if (width, height) != p.stream_size {
        return Ok(MediaEnd::OutputResized {
            width,
            height,
            first_frame_mismatch: true,
        });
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
    enc.set_stream_output(frame_tx);
    let sent = Arc::new(Mutex::new(SentTiles::new()));
    let mut packet_config =
        PacketizerConfig::new(p.ssrc, p.payload_type, p.tiles, (w as u16, h as u16));
    packet_config.mtu_payload = video_payload_limit_for_peer(peer);
    info!(
        latched_peer = %peer,
        payload_limit = packet_config.mtu_payload,
        "HP video packet sizing"
    );
    let initial = rc.decision(Duration::ZERO);
    let pacing_fps = Arc::new(AtomicU32::new(initial_fps));
    let traffic = Arc::new(Traffic::new(initial));
    let sent_frames = Arc::new(AtomicU64::new(0));
    let mailbox = Arc::new(EncodeMailbox::new(first));
    let sender = Sender {
        stop: stop.clone(),
        sent_frames: sent_frames.clone(),
        encode_wake: Some(mailbox.clone()),
        pacing_fps: pacing_fps.clone(),
        traffic: traffic.clone(),
        ip_udp_overhead: ip_udp_overhead(peer),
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
        has_sent_frame: false,
        packets: 0,
        octets: 0,
        last_sr: Instant::now(),
        stats: send_stats.clone(),
        send_errors_logged: 0,
    };
    let send_thread = std::thread::Builder::new()
        .name("hp-send".into())
        .spawn(move || sender.run(frame_rx))?;

    let enc_stop = stop.clone();
    let enc_screen = p.external.clone();
    let enc_mailbox = mailbox.clone();
    let enc_pacing_fps = pacing_fps.clone();
    let enc_sent_frames = sent_frames.clone();
    let enc_traffic = traffic.clone();
    let encode_thread = std::thread::Builder::new()
        .name("hp-encode".into())
        .spawn(move || {
            encode_loop(
                &enc_stop,
                enc_screen.as_ref(),
                enc,
                &enc_mailbox,
                initial.encoder_bps,
                &enc_pacing_fps,
                &enc_sent_frames,
                &enc_traffic,
                start,
                initial_fps,
            )
        })?;

    let r = media_loop(
        p.ssrc,
        &stop,
        &p.tx,
        &p.rx,
        &mut cap,
        layout,
        &mailbox,
        &mut rc,
        &p.live_target_bps,
        &traffic,
        &mut rx,
        first_events,
        first_arrival,
        start,
        &send_stats,
        &sent,
    );
    stop.store(true, Ordering::Relaxed);
    mailbox.wake();
    // Joining the encode thread drops the encoder and its stream sender, closing the send thread.
    let _ = encode_thread.join();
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

struct MailboxState<B: FrameBuffer> {
    latest: Option<crate::capture::Frame<B>>,
    busy: bool,
    keyframe: bool,
    refresh: bool,
    confirmed_ltr_mask: u8,
    rtcp_seen: bool,
    dropped: u64,
    submitted: u64,
    submit_ms: Vec<f64>,
    resized: Option<(u32, u32)>,
    failed: Option<String>,
}

/// Capacity-1 latest-frame slot and control channel from capture/RTCP to `hp-encode`.
struct EncodeMailbox<B: FrameBuffer> {
    state: Mutex<MailboxState<B>>,
    cv: Condvar,
}

impl<B: FrameBuffer> EncodeMailbox<B> {
    fn new(first: crate::capture::Frame<B>) -> Self {
        Self {
            state: Mutex::new(MailboxState {
                latest: Some(first),
                busy: false,
                keyframe: false,
                refresh: false,
                confirmed_ltr_mask: 0,
                rtcp_seen: false,
                dropped: 0,
                submitted: 0,
                submit_ms: Vec::new(),
                resized: None,
                failed: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn put_frame(&self, frame: crate::capture::Frame<B>) {
        let mut s = self.state.lock().unwrap();
        if replace_held_frame(&mut s.latest, frame) && s.busy {
            s.dropped += 1;
        }
        self.cv.notify_one();
    }
}

impl<B: FrameBuffer> Wake for EncodeMailbox<B> {
    fn wake(&self) {
        let _guard = self.state.lock().unwrap();
        self.cv.notify_all();
    }
}

#[derive(Clone, Copy)]
struct SubmitTiming {
    started: Instant,
    finished: Instant,
}

impl SubmitTiming {
    fn cadence_wait(self, now: Instant, interval: Duration) -> Duration {
        // A blocking encode consumes part of the frame interval. Only the
        // idle cleanup timer starts when submission finishes.
        interval.saturating_sub(now.duration_since(self.started))
    }
}

/// Always allow one cleanup after a capture. A heavily quantized picture
/// can take several more P pictures to converge. Bound the burst even if
/// the encoder never reaches its quality target.
#[derive(Default)]
struct IdleCleanup {
    remaining: u8,
}

impl IdleCleanup {
    const LIMIT: u8 = 24;

    fn new_capture(&mut self) {
        self.remaining = Self::LIMIT;
    }

    fn pending(&mut self, refine: bool) -> bool {
        if self.remaining < Self::LIMIT && !refine {
            self.remaining = 0;
        }
        self.remaining > 0
    }

    // The first cleanup uses the normal budget. Subsequent pictures can
    // spend the bits available over the longer interval between repeats.
    fn fps(&self, interactive: u32) -> u32 {
        if self.remaining == Self::LIMIT || self.remaining == 0 {
            interactive
        } else {
            interactive.div_ceil(2).min(20)
        }
    }

    fn sent(&mut self) {
        self.remaining -= 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_loop<B: FrameBuffer>(
    stop: &AtomicBool,
    screen: &dyn super::ExternalScreen<B>,
    mut enc: Encoder<B>,
    mailbox: &EncodeMailbox<B>,
    mut applied_bps: u32,
    pacing_fps: &AtomicU32,
    sent_frames: &AtomicU64,
    traffic: &Traffic,
    start: Instant,
    initial_fps: u32,
) {
    let layout = enc.layout();
    let layout_pixels = u64::from(layout.width) * u64::from(layout.height);
    let mut current_fps = adaptive_fps(
        initial_fps.max(1),
        initial_fps.max(1),
        layout_pixels,
        applied_bps,
    );
    if current_fps != initial_fps.max(1) {
        pacing_fps.store(current_fps, Ordering::Relaxed);
        enc.set_fps(current_fps);
    }
    let mut last_fps_change: Option<Instant> = None;
    let mut last_forced_idr: Option<Instant> = None;
    let mut last_submit: Option<SubmitTiming> = None;
    let mut last: Option<crate::capture::Frame<B>> = None;
    let mut settle = IdleCleanup::default();
    let mut encoder_fps = current_fps;

    while !stop.load(Ordering::Relaxed) {
        let display_fps = screen.refresh_hz().clamp(1, 240);
        let target_bps = traffic.decision().encoder_bps;
        let fps_cap = traffic
            .frames
            .lock()
            .unwrap()
            .fps_cap(display_fps, start.elapsed());
        let desired_fps = adaptive_fps(fps_cap, current_fps, layout_pixels, target_bps);
        if desired_fps != current_fps
            && (desired_fps < current_fps
                || last_fps_change.is_none_or(|t| t.elapsed() >= FPS_UPGRADE_HOLD))
        {
            debug!(
                from_fps = current_fps,
                to_fps = desired_fps,
                display_fps,
                fps_cap,
                target_bps,
                "adaptive FPS adjusted"
            );
            current_fps = desired_fps;
            last_fps_change = Some(Instant::now());
            pacing_fps.store(current_fps, Ordering::Relaxed);
        }

        let frame_interval = Duration::from_secs_f64(1.0 / f64::from(current_fps));
        let needs_settle = settle.pending(enc.wants_refinement());
        let settle_fps = settle.fps(current_fps);
        let settle_delay = (frame_interval * 2)
            .max(Duration::from_millis(30))
            .max(Duration::from_secs_f64(1.0 / f64::from(settle_fps)));

        let mut submit_fps = current_fps;
        let frame = {
            let mut s = mailbox.state.lock().unwrap();
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if target_bps != applied_bps {
                enc.set_bitrate(u64::from(target_bps));
                applied_bps = target_bps;
            }
            if s.confirmed_ltr_mask != 0 {
                let mask = std::mem::take(&mut s.confirmed_ltr_mask);
                for slot in 0..8 {
                    if mask & (1 << slot) != 0 {
                        enc.confirm_ltr(slot);
                    }
                }
            }
            if std::mem::take(&mut s.keyframe) {
                enc.request_keyframe(None);
            }
            if std::mem::take(&mut s.refresh) {
                enc.request_refresh();
            }

            let in_flight = enc
                .coded_frames()
                .saturating_sub(sent_frames.load(Ordering::Acquire));
            let can_submit = traffic.frames.lock().unwrap().can_submit(in_flight);
            let urgent = enc.wants_frame();
            let cadence_wait = if current_fps < display_fps && !urgent {
                last_submit.map_or(Duration::ZERO, |t| {
                    t.cadence_wait(Instant::now(), frame_interval)
                })
            } else {
                Duration::ZERO
            };

            let picked = if !can_submit {
                None
            } else if s.latest.is_some() && cadence_wait.is_zero() {
                settle.new_capture();
                s.latest.take()
            } else if s.latest.is_none() && urgent {
                last.as_ref().map(|f| repeat_frame(f, false))
            } else if s.latest.is_none()
                && needs_settle
                && last_submit.is_some_and(|t| t.finished.elapsed() >= settle_delay)
            {
                submit_fps = settle_fps;
                settle.sent();
                last.as_ref().map(|f| repeat_frame(f, true))
            } else {
                None
            };

            let Some(frame) = picked else {
                let wait = if !can_submit {
                    Duration::from_millis(10)
                } else if s.latest.is_some() {
                    cadence_wait
                } else if needs_settle {
                    last_submit
                        .map_or(settle_delay, |t| {
                            settle_delay.saturating_sub(t.finished.elapsed())
                        })
                        .max(Duration::from_millis(1))
                } else {
                    Duration::from_millis(50)
                };
                let _ = mailbox.cv.wait_timeout(s, wait).unwrap();
                continue;
            };

            let size = frame.buffer.size();
            if size != (layout.width, layout.height) {
                s.resized = Some(size);
                return;
            }
            if !s.rtcp_seen && last_forced_idr.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                enc.request_keyframe(None);
                last_forced_idr = Some(Instant::now());
            }
            s.busy = true;
            frame
        };

        let started = Instant::now();
        if submit_fps != encoder_fps {
            enc.set_fps(submit_fps);
            encoder_fps = submit_fps;
        }
        let res = enc.submit(&frame);
        let mut s = mailbox.state.lock().unwrap();
        s.busy = false;
        if let Err(e) = res {
            if !stop.load(Ordering::Relaxed) {
                s.failed = Some(format!("{e:#}"));
            }
            return;
        }
        last_submit = Some(SubmitTiming {
            started,
            finished: Instant::now(),
        });
        s.submit_ms
            .push(frame.ready_at.elapsed().as_secs_f64() * 1e3);
        s.submitted += 1;
        last = Some(frame);
    }
}

#[allow(clippy::too_many_arguments)]
fn media_loop<B: FrameBuffer>(
    ssrc: u32,
    stop: &AtomicBool,
    tx_mux: &MuxTx,
    mux_rx: &MuxRx,
    cap: &mut Source<B>,
    layout: TileLayout,
    mailbox: &EncodeMailbox<B>,
    rc: &mut RateController,
    live_target_bps: &AtomicU32,
    traffic: &Traffic,
    rx: &mut RtcpFeedback,
    first_events: Vec<RtcpEvent>,
    first_arrival: Option<SystemTime>,
    start: Instant,
    send_stats: &Mutex<SendStats>,
    sent: &Mutex<SentTiles>,
) -> Result<MediaEnd> {
    let mut stats = Stats::default();
    let mut last_log = Instant::now();
    let mut last_tx_sample = traffic.started;
    let mut last_snapshot = Counts::default();
    let mut log_snapshot = Counts::default();
    apply_rtcp_events(
        first_events.into_iter().map(|ev| (ev, first_arrival)),
        tx_mux,
        layout.tile_count,
        mailbox,
        rc,
        start,
        &mut stats,
        sent,
        traffic,
    );

    while !stop.load(Ordering::Relaxed) {
        if last_tx_sample.elapsed() >= TX_SAMPLE_INTERVAL {
            let now = Instant::now();
            let dt = now.saturating_duration_since(last_tx_sample);
            last_tx_sample = now;
            let current = traffic.snapshot();
            let delta = current.delta(last_snapshot);
            last_snapshot = current;
            // Repairs consume capacity, but must not create evidence of useful new load.
            rc.on_socket_sample(
                bps(delta.submitted_primary, dt),
                delta.failed_primary + delta.failed_repair > 0,
                dt,
            );
        }
        drain_rtcp(
            tx_mux,
            mux_rx,
            rx,
            layout.tile_count,
            mailbox,
            rc,
            start,
            &mut stats,
            sent,
            traffic,
        );
        // Session handoff only. Live encoder and pacer read Traffic together.
        live_target_bps.store(rc.target_bps(), Ordering::Relaxed);
        let now = Instant::now();
        rx.check_timeout(start, now)?;

        {
            let mut s = mailbox.state.lock().unwrap();
            if rx.last_received.is_some() {
                s.rtcp_seen = true;
            }
            if let Some(size) = s.resized.take() {
                info!(
                    from = ?(layout.width, layout.height),
                    to = ?size,
                    "shared output changed size"
                );
                return Ok(MediaEnd::OutputResized {
                    width: size.0,
                    height: size.1,
                    first_frame_mismatch: false,
                });
            }
            if let Some(e) = s.failed.take() {
                anyhow::bail!("encode failed: {e}");
            }
        }
        if let Some(e) = send_stats.lock().unwrap().failed.take() {
            anyhow::bail!("encode failed: {e}");
        }

        if last_log.elapsed() >= Duration::from_secs(5) {
            let log_now = Instant::now();
            let log_dt = log_now.saturating_duration_since(last_log);
            let secs = log_dt.as_secs_f64();
            let total = traffic.snapshot();
            let delta = total.delta(log_snapshot);
            log_snapshot = total;
            let mut st = std::mem::take(&mut *send_stats.lock().unwrap());
            let (frames, dropped, mut submit_ms) = {
                let mut s = mailbox.state.lock().unwrap();
                (s.submitted, s.dropped, std::mem::take(&mut s.submit_ms))
            };
            stats.frames = frames;
            stats.dropped = dropped;
            let primary_mbps = bps(delta.submitted_primary, log_dt) as f64 / 1e6;
            info!(
                ssrc,
                fps = format_args!("{:.1}", st.frames_window as f64 / secs),
                mbps = format_args!("{primary_mbps:.1}"),
                offered_coded_mbps = format_args!("{:.1}", bps(delta.offered_coded, log_dt) as f64 / 1e6),
                offered_primary_wire_mbps = format_args!("{:.1}", bps(delta.offered_primary, log_dt) as f64 / 1e6),
                offered_repair_wire_mbps = format_args!("{:.1}", bps(delta.offered_repair, log_dt) as f64 / 1e6),
                submitted_primary_wire_mbps = format_args!("{primary_mbps:.1}"),
                submitted_repair_wire_mbps = format_args!("{:.1}", bps(delta.submitted_repair, log_dt) as f64 / 1e6),
                submitted_wire_mbps = format_args!(
                    "{:.1}",
                    bps(delta.submitted_primary + delta.submitted_repair, log_dt) as f64 / 1e6
                ),
                failed_primary_sends = delta.failed_primary,
                failed_repair_sends = delta.failed_repair,
                dropped_repairs = delta.repairs_dropped,
                confirmed_tiles = stats.confirmed_tiles,
                ack_associated_wire_bytes = stats.ack_associated_wire_bytes,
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
                matched_acks_per_sec = format_args!("{:.1}", stats.ack_ms.len() as f64 / secs),
                ack_unmatched = stats.unmatched,
                rr_samples = stats.report_rtt_ms.len(),
                rr_highest_seq = ?stats.rr_highest_seq,
                rr_max_fraction_lost = ?stats.rr_max_fraction_lost,
                rr_recoveries = rc.rr_recoveries(),
                stale_feedback = stats.stale_feedback,
                rr_rtt_p50_ms = ?pct(&mut stats.report_rtt_ms, 0.5),
                rr_rtt_p95_ms = ?pct(&mut stats.report_rtt_ms, 0.95),
                ack_bursts = stats.ack_bursts,
                ack_burst_gap_p50_ms = ?pct(&mut stats.burst_gaps_ms, 0.5),
                send_to_ack_p50_ms = ?pct(&mut stats.ack_ms, 0.5),
                send_to_ack_p95_ms = ?pct(&mut stats.ack_ms, 0.95),
                firs = stats.firs,
                sli = stats.sli,
                target_mbps = format_args!("{:.1}", rc.target_bps() as f64 / 1e6),
                light_probe_eligible = rc.can_probe_light_traffic(log_now.saturating_duration_since(start)),
                bwe_mbps = ?stats.feedback.as_ref().map(|f| f.bwe_bps as f64 / 1e6),
                owrd_ms = ?stats.feedback.as_ref().map(|f| (f.owrd * 1000.0).round()),
                rx_packets = ?stats.feedback.as_ref().map(|f| f.rx_packets),
                ms_since_last_rx = ?stats.feedback.as_ref().map(|f| f.ms_since_last_rx),
                other_rtcp = stats.other_rtcp,
                nack_requests = stats.nack_requests,
                retransmitted = total.repairs_sent,
                nack_to_resend_p95_ms = ?pct(&mut st.repair_ms, 0.95),
                send_errors = st.send_errors,
                present_to_first_p50_ms = ?pct(&mut st.present_to_first_ms, 0.5),
                present_to_first_p95_ms = ?pct(&mut st.present_to_first_ms, 0.95),
                present_to_sent_p50_ms = ?pct(&mut st.present_to_sent_ms, 0.5),
                present_to_sent_p95_ms = ?pct(&mut st.present_to_sent_ms, 0.95),
                ready_to_submitted_p50_ms = ?pct(&mut submit_ms, 0.5),
                ready_to_submitted_p95_ms = ?pct(&mut submit_ms, 0.95),
                present_to_ready_p50_ms = ?pct(&mut stats.present_to_ready_ms, 0.5),
                present_to_ready_p95_ms = ?pct(&mut stats.present_to_ready_ms, 0.95),
                dropped = stats.dropped,
                diff_p50_ms = ?pct(&mut st.diff_ms, 0.5),
                convert_p50_ms = ?pct(&mut st.convert_ms, 0.5),
                convert_p95_ms = ?pct(&mut st.convert_ms, 0.95),
                encode_p50_ms = ?pct(&mut st.encode_ms, 0.5),
                encode_p95_ms = ?pct(&mut st.encode_ms, 0.95),
                send_p50_ms = ?pct(&mut st.send_ms, 0.5),
                send_p95_ms = ?pct(&mut st.send_ms, 0.95),
                "HP stats"
            );
            stats.ack_ms.clear();
            stats.unmatched = 0;
            stats.report_rtt_ms.clear();
            stats.rr_highest_seq = None;
            stats.rr_max_fraction_lost = None;
            stats.ack_bursts = 0;
            stats.burst_gaps_ms.clear();
            stats.present_to_ready_ms.clear();
            last_log = log_now;
        }

        if let Some(f) = cap.next_frame(Duration::from_millis(5))? {
            let size = f.buffer.size();
            if size != (layout.width, layout.height) {
                info!(
                    from = ?(layout.width, layout.height),
                    to = ?size,
                    "shared output changed size"
                );
                return Ok(MediaEnd::OutputResized {
                    width: size.0,
                    height: size.1,
                    first_frame_mismatch: false,
                });
            }
            if let Some(p) = f.presented {
                let ready = monotonic_now().saturating_sub(f.ready_at.elapsed());
                stats
                    .present_to_ready_ms
                    .push(ready.saturating_sub(p).as_secs_f64() * 1e3);
            }
            mailbox.put_frame(f);
        }
    }
    stats.frames = mailbox.state.lock().unwrap().submitted;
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
        presented: Some(monotonic_now()),
        requested_at: now,
        ready_at: now,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MediaAction {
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
    let first_sample = stats.report_rtt_ms.len();
    if let RtcpEvent::ReceiverReport { blocks, .. } | RtcpEvent::SenderReport { blocks, .. } = &ev
        && let Some(at) = arrival
    {
        for block in blocks {
            if let Some(ms) =
                sent.report_rtt(block.ssrc, block.last_sr, block.delay_since_last_sr, at)
            {
                stats.report_rtt_ms.push(ms);
                rc.on_rtt(ms);
            }
        }
    }
    let recoveries = rc.rr_recoveries();
    // Preserve raw RTT samples for diagnostics. Stale reports must not
    // affect refresh timing or replace the current bandwidth estimate.
    let Ok(sample) = rc.on_event_checked(
        &ev,
        now.saturating_duration_since(start),
        sent.latest_packet_acked(),
    ) else {
        stats.stale_feedback += 1;
        let kind = if matches!(ev, RtcpEvent::RateControl { .. }) {
            "rctl"
        } else {
            "report"
        };
        debug!(target: "hp_video", kind, "ignored stale receiver feedback");
        return;
    };
    if let Some(ms) = stats.report_rtt_ms[first_sample..]
        .iter()
        .copied()
        .min_by(f64::total_cmp)
    {
        stats.on_rtt(ms);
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
            if stats.allow_refresh(now, false) {
                info!("viewer requested a keyframe");
                actions.push(MediaAction::RequestKeyframe);
            }
        }
        RtcpEvent::SliceLoss { .. } => {
            stats.sli += 1;
            if stats.allow_refresh(now, tile_count == 1) {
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
            if let Some((ms, ltr_slot, refreshed, wire_bytes)) =
                arrival.and_then(|t| sent.ack_with_meta_bytes(key, t))
            {
                stats.confirmed_tiles += 1;
                stats.ack_associated_wire_bytes += wire_bytes;
                if refreshed {
                    stats.retried_refresh = false;
                    stats.unacked_refreshes = 0;
                }
                if let Some(slot) = ltr_slot {
                    actions.push(MediaAction::ConfirmLtr(slot));
                }
                stats.ack_ms.push(ms);
                rc.on_ack_delay(ms, now.saturating_duration_since(start));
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
        RtcpEvent::RateControl { .. } => stats.feedback = sample.or(stats.feedback),
        RtcpEvent::ReceiverReport { blocks, .. } | RtcpEvent::SenderReport { blocks, .. } => {
            if tile_count == 1 && rc.rr_recoveries() != recoveries && stats.retry_refresh(now) {
                info!("retrying unacknowledged refresh after packet delivery recovered");
                actions.push(MediaAction::RequestRefresh);
            }
            stats.rr_highest_seq = blocks.first().map(|b| b.highest_seq);
            stats.rr_max_fraction_lost = stats
                .rr_max_fraction_lost
                .max(blocks.iter().map(|b| b.fraction_lost).max());
        }
        RtcpEvent::Sdes => {}
        other => {
            stats.other_rtcp += 1;
            if stats.other_rtcp <= 20 {
                info!(?other, "unhandled RTCP");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_rtcp_events<B: FrameBuffer>(
    events: impl IntoIterator<Item = (RtcpEvent, Option<SystemTime>)>,
    tx_mux: &MuxTx,
    tile_count: usize,
    mailbox: &EncodeMailbox<B>,
    rc: &mut RateController,
    start: Instant,
    stats: &mut Stats,
    sent: &Mutex<SentTiles>,
    traffic: &Traffic,
) {
    let mut actions = Vec::new();
    let mut wake_encoder = false;
    for (ev, arrival) in events {
        let now = Instant::now();
        actions.clear();
        if matches!(ev, RtcpEvent::RateControl { .. }) {
            rc.expect_frame_until(traffic.frames.lock().unwrap().expected_finish);
        }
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
                MediaAction::RequestKeyframe => {
                    mailbox.state.lock().unwrap().keyframe = true;
                    wake_encoder = true;
                }
                MediaAction::RequestRefresh => {
                    mailbox.state.lock().unwrap().refresh = true;
                    wake_encoder = true;
                }
                MediaAction::ConfirmLtr(slot) => {
                    if slot < 8 {
                        mailbox.state.lock().unwrap().confirmed_ltr_mask |= 1 << slot;
                        wake_encoder = true;
                    }
                }
                MediaAction::SendRetransmit(packet) => {
                    let peer = tx_mux.latched_peer().unwrap_or(tx_mux.fallback_peer());
                    traffic.enqueue(packet, ip_udp_overhead(peer), now, arrival);
                }
            }
        }
    }
    // Update expiring limits even when this batch contained no feedback.
    let rate_changed = traffic.publish(rc.decision(start.elapsed()));
    if rate_changed || wake_encoder {
        mailbox.wake();
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_rtcp<B: FrameBuffer>(
    tx_mux: &MuxTx,
    mux_rx: &MuxRx,
    rx: &mut RtcpFeedback,
    tile_count: usize,
    mailbox: &EncodeMailbox<B>,
    rc: &mut RateController,
    start: Instant,
    stats: &mut Stats,
    sent: &Mutex<SentTiles>,
    traffic: &Traffic,
) {
    let events = rx.drain_mux(mux_rx);
    apply_rtcp_events(
        events, tx_mux, tile_count, mailbox, rc, start, stats, sent, traffic,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_stall_limits_outstanding_video_and_recovers_on_the_next_report() {
        // Offer 2 Mbps at 130 ms RTT. The receiver keeps reporting every
        // 50 ms, but no new packets arrive for 600 ms. Compare the same
        // sender with a steadily advancing packet counter.
        let run = |outage: bool| {
            let mut rc = RateController::new_session(RateConfig::default(), None);
            let mut pacer = Pacer::new();
            let start = Instant::now();
            rc.on_rtt(130.0);
            rc.on_socket_sample(2_000_000, false, Duration::from_millis(250));
            let mut sent = [0, 0];
            let mut next_packet = 0;
            for t in 0u16..750 {
                let now = Duration::from_millis(u64::from(t));
                if t % 50 == 0 {
                    let idle = if outage && t < 650 {
                        t.saturating_sub(50)
                    } else {
                        0
                    };
                    let mut data = vec![0u8; 20];
                    data[0] = 0x85;
                    data[3] = 4;
                    data[10..12].copy_from_slice(&idle.to_be_bytes());
                    data[12..14].copy_from_slice(&(t + 1000).to_be_bytes());
                    data[16..18].copy_from_slice(&((t - idle) / 5).to_be_bytes());
                    data[18..20].copy_from_slice(&6000u16.to_be_bytes());
                    rc.on_event(
                        &RtcpEvent::RateControl {
                            ssrc: 1,
                            subtype: 0,
                            data,
                        },
                        now,
                    );
                }
                let rate = live_frame_pace(rc.decision(now), 60, 1, false, 4000);
                // Retry the pending packet until it earns credit. The
                // source offers another 1250 bytes 5 ms after submission.
                if t >= next_packet && pacer.poll(1250, rate, start + now).is_zero() {
                    next_packet = t + 5;
                    if t >= 50 {
                        sent[usize::from(t >= 650)] += 1;
                    }
                }
                if t == 654 {
                    assert_eq!(sent[1], 1, "first packet should resume within 5 ms");
                }
            }
            sent
        };
        let healthy = run(false);
        let stalled = run(true);
        assert_eq!(healthy, [120, 20]);
        assert!((30..=50).contains(&stalled[0]), "{stalled:?}");
        assert_eq!(stalled[1], healthy[1]);
    }

    #[test]
    fn continuous_token_bucket_pacer_and_whole_frame_rate() {
        let limits = |base, bwe, allow_burst| RateDecision {
            bandwidth_bps: Some(bwe),
            allow_burst,
            ..RateDecision::initial(base)
        };
        assert_eq!(frame_pace_bps(20_000_000, 0, 60, 4, false, 0), 25_000_000);
        assert_eq!(
            frame_pace_bps(6_000_000, 9_872_000, 60, 4, false, 0),
            9_378_400
        );
        assert_eq!(
            frame_pace_bps(6_000_000, 20_000_000, 60, 4, false, 0),
            12_000_000
        );
        assert_eq!(
            frame_pace_bps(1_000_000, 160_000, 60, 4, false, 0),
            1_100_000
        );
        assert_eq!(frame_pace_bps(0, 0, 60, 4, false, 0), 1);

        assert_eq!(max_frame_pace_duration(60), Duration::from_millis(25));
        assert_eq!(max_frame_pace_duration(240), Duration::from_millis(10));
        assert_eq!(max_frame_pace_duration(24), Duration::from_millis(35));

        let base_no_bwe = frame_pace_bps(6_000_000, 0, 60, 4, false, 0);
        // Normal P-frames fit under PACER_BURST_BYTES or base rate and stay unaccelerated.
        assert_eq!(
            frame_pace_bps(6_000_000, 0, 60, 4, false, 3_600),
            base_no_bwe
        );
        assert_eq!(
            frame_pace_bps(6_000_000, 0, 60, 4, false, 5_000),
            base_no_bwe
        );
        // Without BWE, an oversized inter frame is capped at 1.6x target_bps, whereas a 4-tile
        // IDR refresh drains evenly across MAX_REFRESH_PACE (60 ms) within [8 Mbps, 16 Mbps].
        assert_eq!(
            frame_pace_bps(6_000_000, 0, 60, 4, false, 150_000),
            9_600_000
        );
        assert_eq!(frame_pace_bps(1_000_000, 0, 60, 4, true, 80_000), 8_000_000);
        assert_eq!(frame_pace_bps(2_000_000, 0, 60, 4, true, 50_000), 7_200_000);
        assert_eq!(
            frame_pace_bps(1_000_000, 0, 60, 4, false, 40_000),
            1_600_000
        );
        // When RCTL reports high BWE, keyframes accelerate up to min(0.95 * bwe, 4.0 * target).
        assert_eq!(
            frame_pace_bps(6_000_000, 25_000_000, 60, 4, true, 150_000),
            23_750_000
        );
        // When BWE matches a tight bottleneck, keyframes never burst above base pace.
        let base_tight_bwe = frame_pace_bps(3_000_000, 3_200_000, 60, 4, false, 0);
        assert_eq!(
            frame_pace_bps(3_000_000, 3_200_000, 60, 4, true, 150_000),
            base_tight_bwe
        );

        // Single-tile streams (e.g. Marionette) clamp optimistic BWE pacing tightly to
        // [1.10x, 1.35x] base and <= 1.75x refresh so policed relays are not microbursted.
        assert_eq!(
            frame_pace_bps(10_000_000, 60_000_000, 60, 1, false, 0),
            13_500_000
        );
        assert_eq!(
            frame_pace_bps(10_000_000, 60_000_000, 60, 1, true, 120_000),
            17_500_000
        );

        // Runtime wrapper enforces a fresh BWE ceiling even below the encoder quality floor,
        // and disables refresh burst acceleration under loss while keeping base wire headroom.
        assert_eq!(
            live_frame_pace(limits(1_000_000, 160_000, true), 60, 4, true, 150_000),
            152_000
        );
        assert_eq!(
            live_frame_pace(limits(2_000_000, 20_000_000, false), 60, 4, true, 150_000),
            2_500_000
        );
        assert_eq!(
            live_frame_pace(limits(2_000_000, 20_000_000, false), 60, 1, true, 150_000),
            2_400_000
        );
        assert_eq!(
            live_frame_pace(limits(2_000_000, 1_500_000, false), 60, 4, true, 150_000),
            1_425_000
        );
        // Deterministic token-bucket regression tests live in media/traffic.rs.
    }

    #[test]
    fn sender_monotonic_rtp_timestamps_and_mailbox_coalescing() {
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(peer.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();

        let mut sender = Sender {
            stop: Arc::new(AtomicBool::new(false)),
            sent_frames: Arc::new(AtomicU64::new(0)),
            encode_wake: None,
            tx_mux: MuxTx::for_test(sock, peer.local_addr().unwrap()),
            pacing_fps: Arc::new(AtomicU32::new(60)),
            traffic: Arc::new(Traffic::new(RateDecision::initial(20_000_000))),
            ip_udp_overhead: 28,
            pacer: Pacer::new(),
            pk: Packetizer::new(PacketizerConfig::new(0x1234, 100, 1, (1280, 720))),
            tx: SrtpContext::new(&[0x22; KEY_LEN]),
            ssrc: 0x1234,
            remote_ssrc: 0x5678,
            tiles: 1,
            start: Instant::now() - Duration::from_millis(50),
            ts_offset: 1000,
            frame_ts: 0,
            has_sent_frame: false,
            packets: 0,
            octets: 0,
            last_sr: Instant::now(),
            stats: Arc::new(Mutex::new(SendStats::default())),
            send_errors_logged: 0,
            sent: Arc::new(Mutex::new(SentTiles::new())),
        };

        let ts_repeat = sender.next_frame_ts(Some(monotonic_now()));
        // A real scanout captured 10 ms before the repeat finished encoding must still advance RTP_TS.
        let older_capture = monotonic_now().saturating_sub(Duration::from_millis(10));
        let ts_older_capture = sender.next_frame_ts(Some(older_capture));
        assert_eq!(ts_older_capture, ts_repeat.wrapping_add(1));

        let now = Instant::now();
        let make_frame = |seq, x| crate::capture::Frame {
            seq,
            buffer: Arc::new(DummyBuffer(1280, 720)),
            damage: vec![crate::encode::Rect {
                x,
                y: 0,
                width: 10,
                height: 10,
            }],
            presented: Some(monotonic_now()),
            requested_at: now,
            ready_at: now,
        };
        let mailbox = EncodeMailbox::new(make_frame(1, 0));
        mailbox.put_frame(make_frame(2, 20));
        assert_eq!(mailbox.state.lock().unwrap().dropped, 0);
        mailbox.state.lock().unwrap().busy = true;
        mailbox.put_frame(make_frame(3, 40));
        let s = mailbox.state.lock().unwrap();
        assert_eq!(s.dropped, 1);
        assert_eq!(s.latest.as_ref().unwrap().seq, 3);
        assert_eq!(s.latest.as_ref().unwrap().damage.len(), 3);
    }

    #[test]
    fn throttled_cadence_includes_blocking_encode_time() {
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let started = Instant::now();
        let encode = Duration::from_micros(7_500);
        let timing = SubmitTiming {
            started,
            finished: started + encode,
        };
        let wait = timing.cadence_wait(timing.finished, interval);
        assert_eq!(timing.finished + wait, timing.started + interval);
        // An overrun must leave the next available frame immediately eligible.
        let late = started + Duration::from_millis(45);
        let slow = SubmitTiming {
            started,
            finished: late,
        };
        assert!(slow.cadence_wait(late, interval).is_zero());
    }

    #[test]
    fn adaptive_fps_scales_with_bpp_and_preserves_hysteresis_and_held_damage() {
        let retina_px = 1600_u64 * 3474; // 5.56 MP
        // Normal 2.5-8 Mbps on Retina keeps full 60 fps for responsive touch/pointer tracking.
        assert_eq!(adaptive_fps(60, 60, retina_px, 8_000_000), 60);
        assert_eq!(adaptive_fps(60, 60, retina_px, 2_500_000), 60);
        // Severe starvation at 1.2 Mbps (< 0.0045 bpp @ 60 Hz = 1.50 Mbps) steps down to 30 fps
        // and retains 30 fps at 1 Mbps.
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
    fn idle_cleanup_stops_at_quality_target_or_budget_and_restarts_on_capture() {
        let mut cleanup = IdleCleanup::default();
        assert!(!cleanup.pending(true));
        cleanup.new_capture();
        assert!(cleanup.pending(false));
        cleanup.sent();
        assert!(!cleanup.pending(false));
        assert!(!cleanup.pending(true));
        cleanup.new_capture();
        assert_eq!(cleanup.fps(60), 60);
        cleanup.sent();
        assert!(cleanup.pending(true));
        assert_eq!(cleanup.fps(60), 20);
        assert_eq!(cleanup.fps(30), 15);
        cleanup.new_capture();
        assert_eq!(cleanup.fps(60), 60);
        cleanup.sent();
        // Backpressure can delay the next submit without consuming its budget.
        assert!(cleanup.pending(true));
        cleanup.sent();
        assert!(!cleanup.pending(false));
        cleanup.new_capture();
        for _ in 0..IdleCleanup::LIMIT {
            assert!(cleanup.pending(true));
            cleanup.sent();
        }
        assert!(!cleanup.pending(true));
    }

    #[test]
    fn repeat_frame_stamps_monotonic_presentation_and_damage() {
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
        assert!(keepalive.presented.is_some());
        assert_eq!(keepalive.seq, 7);

        let settle = repeat_frame(&frame, true);
        assert_eq!(
            settle.damage,
            vec![crate::encode::Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }]
        );
        assert!(settle.presented.is_some());
        assert_eq!(settle.seq, 7);
    }

    #[test]
    fn sans_io_nack_emits_retransmit_and_respects_cooldown() {
        let start = Instant::now();
        let mut rc = RateController::new(RateConfig::default());
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut pkt = vec![
            0x80, 100, 0, 15, 0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3,
        ];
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
    fn unanswered_refresh_gets_only_one_retry_after_delivery_recovers() {
        let start = Instant::now();
        let mut stats = Stats::default();
        assert!(!stats.retry_refresh(start));
        assert!(stats.allow_refresh(start, false));
        assert!(!stats.retry_refresh(start + Duration::from_secs(1)));
        assert!(stats.retry_refresh(start + FIR_BACKOFF_RESET));
        assert!(!stats.retry_refresh(start + FIR_BACKOFF_RESET * 3));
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
        assert_eq!(rc.target_bps(), 7_000_000);
        assert_eq!(actions, [MediaAction::RequestKeyframe]);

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
    fn acknowledged_video_can_go_idle_but_new_packets_can_stall() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut rc = RateController::new_session(RateConfig::default(), None);
        let mut stats = Stats::default();
        let mut sent = SentTiles::new();
        let mut actions = Vec::new();
        let feedback = |packets: u16, idle: u16| {
            let mut data = vec![0; 20];
            data[0] = 0x85;
            data[3] = 4;
            data[10..12].copy_from_slice(&idle.to_be_bytes());
            data[16..18].copy_from_slice(&packets.to_be_bytes());
            data[18..20].copy_from_slice(&25_321u16.to_be_bytes());
            RtcpEvent::RateControl {
                ssrc: 1,
                subtype: 0,
                data,
            }
        };
        let mut receive = |t, ev, sent: &mut SentTiles, rc: &mut RateController| {
            handle_rtcp_event(
                ev,
                Some(SystemTime::UNIX_EPOCH + ms(t)),
                start + ms(t),
                start,
                1,
                rc,
                &mut stats,
                sent,
                &mut actions,
            );
        };
        // The previous socket sample still contains a small desktop update.
        rc.on_socket_sample(12_000, false, ms(250));
        receive(0, feedback(40, 0), &mut sent, &mut rc);
        sent.sent(7, SystemTime::UNIX_EPOCH + ms(40));
        receive(
            48,
            RtcpEvent::DonAck { ssrc: 1, don: 7 },
            &mut sent,
            &mut rc,
        );
        receive(50, feedback(41, 0), &mut sent, &mut rc);
        receive(220, feedback(41, 170), &mut sent, &mut rc);
        assert!(rc.decision(ms(220)).allow_burst);

        // Even a partial new picture needs a functioning stall detector.
        sent.remember_rtp(vec![0x80, 100, 0, 42, 0, 0, 0, 0, 0, 0, 0, 2]);
        rc.on_socket_sample(2_000_000, false, ms(250));
        receive(250, feedback(41, 200), &mut sent, &mut rc);
        assert!(rc.decision(ms(250)).allow_burst);
        receive(450, feedback(41, 400), &mut sent, &mut rc);
        assert!(!rc.decision(ms(450)).allow_burst);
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
                highest_seq: 28090,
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

        // An old report can arrive seconds later on the previous route.
        handle_rtcp_event(
            RtcpEvent::ReceiverReport {
                ssrc: 7,
                blocks: vec![rtcp::ReportBlock {
                    ssrc: 42,
                    highest_seq: 25652,
                    last_sr: 0xabcd_0001,
                    fraction_lost: 245,
                    ..Default::default()
                }],
            },
            Some(sent_at + Duration::from_secs(11)),
            start + Duration::from_secs(11),
            start,
            1,
            &mut rc,
            &mut stats,
            &mut sent,
            &mut actions,
        );
        assert!(actions.is_empty());
        assert_eq!(stats.stale_feedback, 1);
        assert_eq!(stats.rr_highest_seq, Some(28090));
        assert_eq!(stats.rtt_ewma_ms, Some(12.0));
        assert_eq!(stats.report_rtt_ms, [12.0, 11000.0]);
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
        assert!(actions.is_empty());
        assert_eq!(rc.target_bps(), 9_000_000);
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
        assert_eq!(actions, [MediaAction::RequestRefresh]);
        assert_eq!(rc.target_bps(), 20_000_000);
    }

    #[test]
    fn sender_aborts_immediately_on_stop_and_tracks_sent_frames() {
        use crate::encode::{EncodeTimings, EncodedFrame, EncodedTile};

        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(peer.local_addr().unwrap()).unwrap();
        sock.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let sent_frames = Arc::new(AtomicU64::new(0));
        let pacing_fps = Arc::new(AtomicU32::new(60));
        let traffic = Arc::new(Traffic::new(RateDecision::initial(20_000_000)));
        let send_stats = Arc::new(Mutex::new(SendStats::default()));
        let sent = Arc::new(Mutex::new(SentTiles::new()));
        let key = [0x11; KEY_LEN];

        let mut sender = Sender {
            stop: stop.clone(),
            sent_frames: sent_frames.clone(),
            encode_wake: None,
            tx_mux: MuxTx::for_test(sock, peer.local_addr().unwrap()),
            pacing_fps: pacing_fps.clone(),
            traffic: traffic.clone(),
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
            has_sent_frame: false,
            packets: 0,
            octets: 0,
            last_sr: Instant::now(),
            stats: send_stats,
            send_errors_logged: 0,
            sent,
        };

        let mut nal = vec![0, 0, 1, 0x02, 0x01];
        nal.resize(5000, 0xAB);

        let make_frame = |seq| EncodedFrame {
            seq,
            changed_tiles: [true, true, false, false],
            tiles: vec![
                EncodedTile {
                    index: 0,
                    keyframe: false,
                    ltr_refresh: false,
                    ltr_mark_slot: None,
                    data: nal.clone(),
                },
                EncodedTile {
                    index: 1,
                    keyframe: false,
                    ltr_refresh: false,
                    ltr_mark_slot: None,
                    data: nal.clone(),
                },
            ],
            timings: EncodeTimings::default(),
            presented: Some(monotonic_now()),
            frame_size: (1280, 720),
        };

        sender.send_frame(make_frame(0));
        assert_eq!(sent_frames.load(Ordering::Acquire), 1);
        assert!(traffic.snapshot().submitted_primary > 10_000);

        // Queue 30 slow frames behind a 100 kbps ceiling and verify stop aborts without draining.
        assert!(traffic.publish(RateDecision::initial(100_000)));
        pacing_fps.store(30, Ordering::Relaxed);
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        for seq in 1..=30 {
            frame_tx.send(Ok(make_frame(seq))).unwrap();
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
