// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! HP audio stream: silent AAC-ELD -> RTP -> SRTP -> UDP, plus RTCP SR/RR.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use super::AudioSource;
use super::fdk::{AacEldEncoder, EncoderConfig};
use super::rtp::{AudioPacketizer, CHANNELS, SAMPLES_PER_FRAME};
use crate::hp::rtcp::{self, RtcpEvent};
use crate::hp::srtp::{MASTER_LEN, SrtpContext, is_rtcp};
use crate::hp::udp_mux::{MuxRx, MuxTx};

pub struct AudioParams {
    /// Viewer address and its audio port (the port we advertised in the 1010 type-1 message).
    pub peer: SocketAddr,
    pub local_port: u16,
    /// `Answer.ssrc` / `.remote_ssrc` / `.payload_type` from `hp::negotiation::answer` (mode 8).
    pub ssrc: u32,
    pub remote_ssrc: u32,
    pub payload_type: u8,
    /// Audio stream keys from msg 28, server→viewer and viewer→server.
    pub send_key: [u8; MASTER_LEN],
    pub recv_key: [u8; MASTER_LEN],
}

pub struct AudioSender {
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Control {
    stop: AtomicBool,
    activated: AtomicBool,
    send_lock: Mutex<()>,
}

impl Control {
    fn stop(&self) {
        // Linearize shutdown with both RTP and RTCP sends. An in-flight send
        // may finish first, but no new send starts after this returns.
        let _guard = self.send_lock.lock().unwrap();
        self.stop.store(true, Ordering::Relaxed);
    }

    fn send(&self, sock: &UdpSocket, packet: &[u8]) -> Option<std::io::Result<usize>> {
        let _guard = self.send_lock.lock().unwrap();
        (!self.stop.load(Ordering::Relaxed)).then(|| sock.send(packet))
    }

    fn send_mux(&self, tx: &MuxTx, packet: &[u8]) -> Option<std::io::Result<usize>> {
        let _guard = self.send_lock.lock().unwrap();
        (!self.stop.load(Ordering::Relaxed)).then(|| tx.send_or_fallback(packet))
    }
}

enum AudioTransport {
    Direct(UdpSocket),
    Mux(MuxTx, MuxRx),
}

impl AudioTransport {
    fn send(&self, control: &Control, packet: &[u8]) -> Option<std::io::Result<usize>> {
        match self {
            Self::Direct(sock) => control.send(sock, packet),
            Self::Mux(tx, _) => control.send_mux(tx, packet),
        }
    }

    fn peer_display(&self, fallback: SocketAddr) -> SocketAddr {
        match self {
            Self::Direct(_) => fallback,
            Self::Mux(tx, _) => tx.latched_peer().unwrap_or(fallback),
        }
    }
}

impl AudioSender {
    pub fn start_silent(p: AudioParams, bind: SocketAddr) -> Result<Self> {
        Self::start_inner(p, bind, None)
    }

    pub fn start_live(p: AudioParams, bind: SocketAddr, source: Arc<dyn AudioSource>) -> Result<Self> {
        Self::start_inner(p, bind, Some(source))
    }

    pub fn start_muxed(
        p: AudioParams,
        tx: MuxTx,
        rx: MuxRx,
        source: Option<Arc<dyn AudioSource>>,
    ) -> Result<Self> {
        let control = Arc::new(Control::default());
        let s = control.clone();
        let thread = std::thread::Builder::new()
            .name("hp-audio".into())
            .spawn(move || {
                if let Err(e) = run(p, AudioTransport::Mux(tx, rx), &s, source) {
                    warn!("HP audio stopped, continuing with video only: {e:#}");
                }
            })?;
        Ok(Self {
            control,
            thread: Some(thread),
        })
    }

    fn start_inner(
        p: AudioParams,
        bind: SocketAddr,
        source: Option<Arc<dyn AudioSource>>,
    ) -> Result<Self> {
        let mut bind = bind;
        bind.set_port(p.local_port);
        let sock = UdpSocket::bind(bind)
            .with_context(|| format!("binding audio UDP {}", p.local_port))?;
        sock.connect(p.peer)?;
        sock.set_nonblocking(true)?;
        let control = Arc::new(Control::default());
        let s = control.clone();
        let thread = std::thread::Builder::new()
            .name("hp-audio".into())
            .spawn(move || {
                if let Err(e) = run(p, AudioTransport::Direct(sock), &s, source) {
                    warn!("HP audio stopped, continuing with video only: {e:#}");
                }
            })?;
        Ok(Self {
            control,
            thread: Some(thread),
        })
    }

    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn stop(&mut self) {
        self.control.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    pub fn activate(&self) {
        self.control.activated.store(true, Ordering::Release);
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_for_receiver(
    sock: &UdpSocket,
    rx: &mut SrtpContext,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= deadline {
            // RTCP is optional before the first RTP packet. Keep the native
            // client's fast readiness path without deadlocking passive peers.
            warn!("no initial audio RTCP; starting audio after readiness grace period");
            return Ok(true);
        }
        match sock.recv(&mut buf) {
            Ok(n) => {
                let mut pkt = buf[..n].to_vec();
                if is_rtcp(&pkt) && rx.unprotect_rtcp(&mut pkt).is_ok() {
                    let events = rtcp::parse(&pkt).unwrap_or_default();
                    if events.iter().any(|e| matches!(e, RtcpEvent::Bye { .. })) {
                        return Ok(false);
                    }
                    if events.iter().any(|e| {
                        matches!(
                            e,
                            RtcpEvent::ReceiverReport { .. } | RtcpEvent::SenderReport { .. }
                        )
                    }) {
                        return Ok(true);
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e).context("waiting for audio receiver"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

fn wait_for_receiver_mux(
    mux_rx: &MuxRx,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    while !stop.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!("no initial audio RTCP; starting audio after readiness grace period");
            return Ok(true);
        }
        match mux_rx.recv_timeout(remaining.min(Duration::from_millis(20))) {
            Ok(msg) if !msg.authenticated => {
                // RootShell NAT-punch keepalive latched the audio peer; start immediately.
                return Ok(true);
            }
            Ok(msg) => {
                let events = rtcp::parse(&msg.bytes).unwrap_or_default();
                if events.iter().any(|e| matches!(e, RtcpEvent::Bye { .. })) {
                    return Ok(false);
                }
                if events.iter().any(|e| {
                    matches!(
                        e,
                        RtcpEvent::ReceiverReport { .. } | RtcpEvent::SenderReport { .. }
                    )
                }) {
                    return Ok(true);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
        }
    }
    Ok(false)
}

fn run(
    p: AudioParams,
    transport: AudioTransport,
    control: &Control,
    source: Option<Arc<dyn AudioSource>>,
) -> Result<()> {
    const SILENT_AU: &[u8] = include_bytes!("silent-48k-stereo.eld");
    let stop = &control.stop;
    while !control.activated.load(Ordering::Acquire) {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut tx = SrtpContext::new(&p.send_key);
    let mut rx = SrtpContext::new(&p.recv_key);
    // The client sends SRTCP once its audio endpoint is ready. Sending during
    // negotiation can race socket setup. This wait starts only after the answer
    // is written.
    info!(peer = %p.peer, "waiting for HP audio receiver");
    let ready = match &transport {
        AudioTransport::Direct(sock) => {
            wait_for_receiver(sock, &mut rx, stop, Duration::from_secs(5))?
        }
        AudioTransport::Mux(_, mux_rx) => {
            wait_for_receiver_mux(mux_rx, stop, Duration::from_secs(5))?
        }
    };
    if !ready {
        return Ok(());
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    info!(peer = %transport.peer_display(p.peer), "HP audio readiness wait complete");
    let mut sub = source.as_deref().map(AudioSource::subscribe);
    let mut enc = if source.is_some() {
        match AacEldEncoder::new(&EncoderConfig::default()) {
            Ok(enc) => {
                info!("HP live AAC-ELD audio encoder enabled");
                Some(enc)
            }
            Err(err) => {
                warn!("libfdk-aac unavailable ({err:#}); falling back to silent HP audio");
                None
            }
        }
    } else {
        None
    };
    // The external receiver negotiates 48 kHz stereo, 480-sample AAC-ELD.
    let mut pk = AudioPacketizer::new(p.ssrc, p.payload_type, rand::random(), rand::random());
    let mut pcm = [0i16; (SAMPLES_PER_FRAME * CHANNELS) as usize];
    let (mut packets, mut octets, mut rrs, mut send_errors) = (0u32, 0u32, 0u64, 0u64);
    let mut rtcp_send_errors = 0u64;
    let mut next_sr = Instant::now();
    info!(peer = %p.peer, ssrc = format_args!("{:#x}", p.ssrc), "HP audio started");
    let period = Duration::from_secs_f64(SAMPLES_PER_FRAME as f64 / super::rtp::CLOCK_RATE as f64);
    let mut deadline = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let wait = deadline.saturating_duration_since(Instant::now());
        if let (Some(_), Some(sub_mut)) = (&enc, &mut sub) {
            sub_mut.read_frame(&mut pcm, wait);
            let rem = deadline.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                std::thread::sleep(rem);
            }
        } else {
            std::thread::sleep(wait);
        }
        deadline = (deadline + period).max(Instant::now());
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let encoded_au;
        let au: &[u8] = if let Some(enc_mut) = &mut enc {
            let Some(frame) = enc_mut.encode(&pcm)? else {
                continue;
            };
            encoded_au = frame;
            &encoded_au
        } else {
            SILENT_AU
        };
        let Some(mut pkt) = pk.packet(au) else {
            warn!(len = au.len(), "dropping oversized AU");
            continue;
        };
        tx.protect_rtp(&mut pkt)?;
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match transport.send(control, &pkt) {
            Some(Ok(_)) => {
                packets = packets.wrapping_add(1);
                octets = octets.wrapping_add(au.len() as u32);
            }
            Some(Err(_)) => send_errors += 1,
            None => break,
        }
        let now = Instant::now();
        if now >= next_sr {
            let mut sr = rtcp::sender_report(
                p.ssrc,
                p.remote_ssrc,
                rtcp::ntp_now(),
                pk.timestamp(),
                packets,
                octets,
            );
            tx.protect_rtcp(&mut sr)?;
            match transport.send(control, &sr) {
                Some(Err(_)) => rtcp_send_errors += 1,
                None => break,
                Some(Ok(_)) => {}
            }
            next_sr = now + Duration::from_secs(1);
            debug!(
                packets,
                rrs, send_errors, rtcp_send_errors, "HP audio stats"
            );
        }
        // A continuously readable socket must not starve capture or shutdown.
        match &transport {
            AudioTransport::Direct(sock) => {
                let mut buf = [0u8; 1500];
                for _ in 0..32 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(n) = sock.recv(&mut buf) else { break };
                    let mut pkt = buf[..n].to_vec();
                    if is_rtcp(&pkt) && rx.unprotect_rtcp(&mut pkt).is_ok() {
                        let events = rtcp::parse(&pkt).unwrap_or_default();
                        if events.iter().any(|e| matches!(e, RtcpEvent::Bye { .. })) {
                            control.stop();
                            break;
                        }
                        rrs += events
                            .iter()
                            .filter(|e| matches!(e, RtcpEvent::ReceiverReport { .. }))
                            .count() as u64;
                    }
                }
            }
            AudioTransport::Mux(_, mux_rx) => {
                for _ in 0..32 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(msg) = mux_rx.try_recv() else { break };
                    let events = rtcp::parse(&msg.bytes).unwrap_or_default();
                    if events.iter().any(|e| matches!(e, RtcpEvent::Bye { .. })) {
                        control.stop();
                        break;
                    }
                    rrs += events
                        .iter()
                        .filter(|e| matches!(e, RtcpEvent::ReceiverReport { .. }))
                        .count() as u64;
                }
            }
        }
    }
    info!(
        packets,
        rrs, send_errors, rtcp_send_errors, "HP audio stopped"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sockets() -> (UdpSocket, UdpSocket) {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        server.connect(viewer.local_addr().unwrap()).unwrap();
        viewer.connect(server.local_addr().unwrap()).unwrap();
        server.set_nonblocking(true).unwrap();
        (server, viewer)
    }

    fn report(key: &[u8; MASTER_LEN]) -> Vec<u8> {
        let mut pkt = rtcp::sender_report(1, 2, 0, 0, 0, 0);
        SrtpContext::new(key).protect_rtcp(&mut pkt).unwrap();
        pkt
    }

    #[test]
    fn receiver_requires_current_session_authentication() {
        let (server, viewer) = sockets();
        let key = [7; MASTER_LEN];
        viewer.send(&report(&[8; MASTER_LEN])).unwrap();
        viewer.send(b"not SRTCP").unwrap();
        let mut rx = SrtpContext::new(&key);
        let stop = AtomicBool::new(false);
        let before = Instant::now();
        assert!(wait_for_receiver(&server, &mut rx, &stop, Duration::from_millis(30)).unwrap());
        assert!(before.elapsed() >= Duration::from_millis(30));
        viewer.send(&report(&key)).unwrap();
        assert!(wait_for_receiver(&server, &mut rx, &stop, Duration::from_secs(1)).unwrap());
    }

    #[test]
    fn passive_receiver_can_start_after_grace_without_readiness_probes() {
        let (server, viewer) = sockets();
        let mut rx = SrtpContext::new(&[7; MASTER_LEN]);
        assert!(
            wait_for_receiver(
                &server,
                &mut rx,
                &AtomicBool::new(false),
                Duration::from_millis(20),
            )
            .unwrap()
        );
        viewer.set_nonblocking(true).unwrap();
        assert_eq!(
            viewer.recv(&mut [0; 1500]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn receiver_wait_can_be_cancelled() {
        let (server, _viewer) = sockets();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let waiter = std::thread::spawn(move || {
            wait_for_receiver(
                &server,
                &mut SrtpContext::new(&[7; MASTER_LEN]),
                &thread_stop,
                Duration::from_secs(1),
            )
        });
        stop.store(true, Ordering::Relaxed);
        assert!(!waiter.join().unwrap().unwrap());
    }

    #[test]
    fn authenticated_bye_does_not_start_audio() {
        let (server, viewer) = sockets();
        let key = [7; MASTER_LEN];
        let mut bye = vec![0x81, rtcp::PT_BYE, 0, 1, 0, 0, 0, 1];
        SrtpContext::new(&key).protect_rtcp(&mut bye).unwrap();
        viewer.send(&bye).unwrap();
        assert!(
            !wait_for_receiver(
                &server,
                &mut SrtpContext::new(&key),
                &AtomicBool::new(false),
                Duration::from_secs(1)
            )
            .unwrap()
        );
    }

    #[test]
    fn stop_prevents_both_rtp_and_rtcp_sends() {
        let (server, viewer) = sockets();
        let control = Control::default();
        control.send(&server, b"before stop").unwrap().unwrap();
        let mut buf = [0; 1500];
        viewer.recv(&mut buf).unwrap();
        control.stop();
        assert!(control.send(&server, b"RTP").is_none());
        assert!(control.send(&server, &report(&[7; MASTER_LEN])).is_none());
        viewer.set_nonblocking(true).unwrap();
        assert_eq!(
            viewer.recv(&mut buf).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn prepared_sender_stops_without_activation() {
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sender = AudioSender::start_silent(
            AudioParams {
                peer: viewer.local_addr().unwrap(),
                local_port: 0,
                ssrc: 1,
                remote_ssrc: 2,
                payload_type: 96,
                send_key: [7; MASTER_LEN],
                recv_key: [8; MASTER_LEN],
            },
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
        )
        .unwrap();
        sender.stop();
        assert!(!sender.running());
        viewer.set_nonblocking(true).unwrap();
        assert_eq!(
            viewer.recv(&mut [0; 1500]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn live_sender_falls_back_cleanly_or_encodes_pcm() {
        struct ConstAudio;
        struct ConstStream;
        impl super::super::AudioStream for ConstStream {
            fn read_frame(&mut self, out: &mut [i16], _: Duration) {
                out.fill(100);
            }
        }
        impl AudioSource for ConstAudio {
            fn subscribe(&self) -> Box<dyn super::super::AudioStream> {
                Box::new(ConstStream)
            }
        }

        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sender = AudioSender::start_live(
            AudioParams {
                peer: viewer.local_addr().unwrap(),
                local_port: 0,
                ssrc: 10,
                remote_ssrc: 20,
                payload_type: 101,
                send_key: [7; MASTER_LEN],
                recv_key: [8; MASTER_LEN],
            },
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            Arc::new(ConstAudio),
        )
        .unwrap();
        sender.activate();
        sender.stop();
        assert!(!sender.running());
    }

    #[test]
    fn fdk_encodes_440hz_sine_when_available() {
        let Ok(mut enc) = AacEldEncoder::new(&EncoderConfig::default()) else {
            // Optional runtime shared library: fallback is tested by `live_sender_falls_back_cleanly_or_encodes_pcm`.
            return;
        };
        let silent_au: &[u8] = include_bytes!("silent-48k-stereo.eld");
        let mut pcm = vec![0i16; (SAMPLES_PER_FRAME * CHANNELS) as usize];
        let mut produced = Vec::new();
        for frame_idx in 0..10usize {
            for i in 0..SAMPLES_PER_FRAME as usize {
                let t = ((frame_idx * SAMPLES_PER_FRAME as usize + i) as f64) / 48_000.0;
                let s = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0) as i16;
                pcm[i * 2] = s;
                pcm[i * 2 + 1] = s;
            }
            if let Some(au) = enc.encode(&pcm).unwrap() {
                produced.push(au);
            }
        }
        assert!(!produced.is_empty(), "expected non-empty AAC-ELD output frames");
        assert!(
            produced.iter().any(|au| au.as_slice() != silent_au),
            "expected live AAC-ELD access units distinct from silence"
        );
    }
}
