// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Linux glue between the rfb server and the capture, encode and hp modules.

mod media;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::capture::FrameBuffer;
use crate::encode::EncoderFactory;
use crate::hp::negotiation::{self, AnswerParams, Offer};
use crate::hp::udp_mux::UdpMux;
use crate::rfb::SessionId;
use crate::rfb::media::{HpBackend, MediaAnswer, MediaPorts, MediaStreamConfig, OutputResize};
use crate::rfb::session::canonical_ip;
pub const DEFAULT_REFRESH_HZ: u32 = 60;
pub const MIN_REFRESH_HZ: u32 = 24;
pub const MAX_REFRESH_HZ: u32 = 120;

pub fn clamp_refresh_hz(hz: f64, max_hz: u32) -> u32 {
    let cap = max_hz.clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
    if !hz.is_finite() || hz <= 0.0 {
        DEFAULT_REFRESH_HZ.min(cap)
    } else {
        (hz.round() as u32).clamp(MIN_REFRESH_HZ, cap)
    }
}

/// Guest display and frame source supplied by the host application.
pub trait ExternalScreen<B: FrameBuffer>: Send + Sync {
    fn size(&self) -> (u16, u16);
    /// Override the shared audio source when each connection views a different desktop.
    fn audio_source(&self) -> Option<Arc<dyn crate::audio::AudioSource>> {
        None
    }
    fn display(&self) -> crate::rfb::AppliedDisplay {
        let pixels = self.size();
        crate::rfb::AppliedDisplay {
            pixels,
            points: pixels,
            scale: 1.0,
        }
    }
    fn refresh_hz(&self) -> u32 {
        DEFAULT_REFRESH_HZ
    }
    fn frame_updates(&self) -> Option<crate::source::FrameUpdates> {
        None
    }
    fn next_frame(
        &self,
        after: u64,
        timeout: std::time::Duration,
    ) -> Option<crate::capture::Frame<B>>;
}

pub type ExternalScreenFactory<B> =
    Arc<dyn Fn(SessionId) -> Arc<dyn ExternalScreen<B>> + Send + Sync>;

pub struct HpServer<B: FrameBuffer> {
    media_bind: SocketAddr,
    screens: ExternalScreenFactory<B>,
    port: u16,
    encoder: Arc<dyn EncoderFactory<B>>,
    hdr_encoder: Option<Arc<dyn EncoderFactory<B>>>,
    bitrate_cap: Option<u64>,
    audio: bool,
    audio_source: Option<Arc<dyn crate::audio::AudioSource>>,
    media: Mutex<HashMap<SessionId, Media>>,
    video_muxes: Mutex<HashMap<SocketAddr, Arc<UdpMux>>>,
    audio_muxes: Mutex<HashMap<SocketAddr, Arc<UdpMux>>>,
    /// Remembered NAT-latched peer addresses and converged bitrates per session across
    /// display-change and `MediaStreamConfiguration` renegotiations.
    known_video_peer: Mutex<HashMap<SessionId, SocketAddr>>,
    known_audio_peer: Mutex<HashMap<SessionId, SocketAddr>>,
    known_target_bps: Mutex<HashMap<SessionId, u32>>,
}

struct Media {
    video_tx: crate::hp::udp_mux::MuxTx,
    audio_tx: Option<crate::hp::udp_mux::MuxTx>,
    target_bps: Arc<AtomicU32>,
    activated: Arc<AtomicBool>,
    audio: Option<crate::audio::sender::AudioSender>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    resized_to: Arc<Mutex<Option<OutputResize>>>,
}

impl Media {
    fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Stop audio before waiting for video teardown: the viewer may have
        // already closed its audio socket.
        if let Some(audio) = self.audio.as_mut() {
            audio.stop();
        }
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

impl<B: FrameBuffer> HpServer<B> {
    pub fn with_hdr_encoder(mut self, encoder: Arc<dyn EncoderFactory<B>>) -> Self {
        self.hdr_encoder = Some(encoder);
        self
    }

    pub fn with_audio_source(mut self, source: Arc<dyn crate::audio::AudioSource>) -> Self {
        self.audio_source = Some(source);
        self
    }

    /// Start HP media on the supplied display. Enabling audio sends live AAC-ELD when an
    /// `AudioHub` and `libfdk-aac` are present, or falls back to the silent AAC-ELD track.
    pub fn new(
        external: Arc<dyn ExternalScreen<B>>,
        media_bind: SocketAddr,
        port: u16,
        encoder: Arc<dyn EncoderFactory<B>>,
        bitrate_cap: Option<u64>,
        audio: bool,
    ) -> Self {
        Self::new_per_session(
            Arc::new(move |_| external.clone()),
            media_bind,
            port,
            encoder,
            bitrate_cap,
            audio,
        )
    }

    /// Start HP media with a per-session [`ExternalScreen`] factory so primary and observer
    /// viewers each stream their own view over shared UDP ports.
    pub fn new_per_session(
        screens: ExternalScreenFactory<B>,
        media_bind: SocketAddr,
        port: u16,
        encoder: Arc<dyn EncoderFactory<B>>,
        bitrate_cap: Option<u64>,
        audio: bool,
    ) -> Self {
        Self {
            screens,
            media_bind,
            port,
            encoder,
            hdr_encoder: None,
            bitrate_cap,
            audio,
            audio_source: None,
            media: Mutex::new(HashMap::new()),
            video_muxes: Mutex::new(HashMap::new()),
            audio_muxes: Mutex::new(HashMap::new()),
            known_video_peer: Mutex::new(HashMap::new()),
            known_audio_peer: Mutex::new(HashMap::new()),
            known_target_bps: Mutex::new(HashMap::new()),
        }
    }

    fn remember_peers(&self, session: SessionId, media: &Media) {
        if let Some(addr) = media.video_tx.latched_peer() {
            let mut map = self.known_video_peer.lock().unwrap();
            if map.len() > 64 {
                map.clear();
            }
            map.insert(session, addr);
        }
        if let Some(addr) = media.audio_tx.as_ref().and_then(|tx| tx.latched_peer()) {
            let mut map = self.known_audio_peer.lock().unwrap();
            if map.len() > 64 {
                map.clear();
            }
            map.insert(session, addr);
        }
        let bps = media.target_bps.load(Ordering::Relaxed);
        if bps > 0 {
            let mut map = self.known_target_bps.lock().unwrap();
            if map.len() > 64 {
                map.clear();
            }
            map.insert(session, bps);
        }
    }

    fn video_mux(&self, bind: SocketAddr) -> Result<Arc<UdpMux>> {
        let mut muxes = self.video_muxes.lock().unwrap();
        if let Some(mux) = muxes.get(&bind) {
            return Ok(mux.clone());
        }
        let mux = UdpMux::bind(bind, Some(media::SEND_BUFFER), true, "hp-video-mux")?;
        muxes.insert(bind, mux.clone());
        Ok(mux)
    }

    fn audio_mux(&self, bind: SocketAddr) -> Result<Arc<UdpMux>> {
        let mut muxes = self.audio_muxes.lock().unwrap();
        if let Some(mux) = muxes.get(&bind) {
            return Ok(mux.clone());
        }
        let mux = UdpMux::bind(bind, None, false, "hp-audio-mux")?;
        muxes.insert(bind, mux.clone());
        Ok(mux)
    }
}

impl<B: FrameBuffer> HpBackend for HpServer<B> {
    fn answer_sent(&self, session: SessionId) {
        let sessions = self.media.lock().unwrap();
        if let Some(m) = sessions.get(&session) {
            m.activated.store(true, Ordering::Release);
            if let Some(t) = m.thread.as_ref() {
                t.thread().unpark();
            }
            if let Some(audio) = m.audio.as_ref() {
                audio.activate();
            }
        }
    }

    fn available(&self, _peer: IpAddr) -> bool {
        true
    }

    fn active(&self, session: SessionId) -> bool {
        self.media
            .lock()
            .unwrap()
            .get(&session)
            .is_some_and(Media::running)
    }

    fn take_output_resize(&self, session: SessionId) -> Option<OutputResize> {
        let sessions = self.media.lock().unwrap();
        let m = sessions.get(&session).filter(|m| !m.running())?;
        m.resized_to.lock().unwrap().take()
    }

    fn stop(&self, session: SessionId) {
        let old = self.media.lock().unwrap().remove(&session);
        if let Some(media) = old {
            self.remember_peers(session, &media);
            drop(media);
            info!(session, "HP media stopped for session end");
        }
    }

    fn ports(&self) -> MediaPorts {
        MediaPorts {
            flags: 0,
            audio_port: self.port + 2,
            audio_flags: 1,
            video1_port: self.port,
            video1_flags: 1,
            video2_port: 0,
            video2_flags: 0,
        }
    }

    fn configure(
        &self,
        session: SessionId,
        local: SocketAddr,
        peer: SocketAddr,
        config: MediaStreamConfig,
        hdr_requested: bool,
    ) -> Result<Option<MediaAnswer>> {
        let external = (self.screens)(session);
        let audio_source = external
            .audio_source()
            .or_else(|| self.audio_source.clone());
        let display = external.display();
        let stream_size = (u32::from(display.pixels.0), u32::from(display.pixels.1));
        let video = Offer::parse(&config.video1.offer).context("parsing video offer")?;
        let audio = Offer::parse(&config.audio.offer).context("parsing audio offer")?;
        let hdr = self.hdr_encoder.as_ref().filter(|_| {
            hdr_requested
                && video
                    .blob
                    .screen
                    .as_ref()
                    .and_then(|s| s.hdr_modes_supported)
                    .unwrap_or(0)
                    & 1
                    != 0
        });
        let v = negotiation::answer_with_hdr(
            &video,
            &AnswerParams {
                ssrc: rand::random::<u32>() & !0xf,
                local: None,
                stream_size,
            },
            self.hdr_encoder.is_some(),
        )?;
        let a = negotiation::answer(
            &audio,
            &AnswerParams {
                ssrc: rand::random(),
                local: None,
                stream_size,
            },
        )?;
        let fps = external.refresh_hz().clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
        info!(
            session,
            video_mode = video.mode,
            audio_mode = audio.mode,
            ssrc = format_args!("{:#x}", v.ssrc),
            remote_ssrc = format_args!("{:#x}", v.remote_ssrc),
            pt = v.payload_type,
            tiles = v.tiles,
            ?stream_size,
            fps,
            hdr = hdr.is_some(),
            "HP answers built"
        );
        let (send_key, recv_key) = (
            config.video1.key_server_to_viewer,
            config.video1.key_viewer_to_server,
        );
        let peer_ip = canonical_ip(peer.ip());
        let mut video_peer = peer;
        video_peer.set_port(self.port);
        // A connected viewer UDP socket expects the same server IP it dialed over TCP.
        let mut bind = if self.media_bind.ip().is_unspecified() {
            local
        } else {
            self.media_bind
        };
        if bind.ip().is_unspecified() && bind.is_ipv4() != video_peer.is_ipv4() {
            bind = if video_peer.is_ipv4() {
                (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
            } else {
                (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
            };
        }
        bind.set_port(self.port);

        // Stop any previous media for this same session (e.g. display resize renegotiation)
        // before registering the new session keys on the shared UDP muxes.
        let prev = self.media.lock().unwrap().remove(&session);
        if let Some(media) = prev {
            self.remember_peers(session, &media);
            drop(media);
        }

        let known_video = self.known_video_peer.lock().unwrap().get(&session).copied();
        let remembered_target_bps = self
            .known_target_bps
            .lock()
            .unwrap()
            .get(&session)
            .copied();
        let live_target_bps = Arc::new(AtomicU32::new(0));
        let activated = Arc::new(AtomicBool::new(false));
        let video_mux = self.video_mux(bind)?;
        let (v_tx, v_rx) = video_mux.register_with_hint(
            session,
            peer_ip,
            video_peer,
            known_video,
            v.remote_ssrc,
            &recv_key,
        );
        let media_video_tx = v_tx.clone();

        let params = media::MediaParams {
            tx: v_tx,
            rx: v_rx,
            external,
            peer: known_video.unwrap_or(video_peer),
            port: self.port,
            encoder: hdr.unwrap_or(&self.encoder).clone(),
            bitrate_cap: self.bitrate_cap,
            remembered_target_bps,
            live_target_bps: live_target_bps.clone(),
            activated: activated.clone(),
            low_bandwidth: video.mode == negotiation::MODE_LOW_BANDWIDTH_VIDEO,
            ssrc: v.ssrc,
            remote_ssrc: v.remote_ssrc,
            payload_type: v.payload_type,
            stream_size,
            fps,
            tiles: v.tiles as u8,
            send_key,
            recv_key,
        };

        let mut media_audio_tx = None;
        let audio = if self.audio {
            let (a_send, a_recv) = (
                config.audio.key_server_to_viewer,
                config.audio.key_viewer_to_server,
            );
            let mut audio_bind = bind;
            audio_bind.set_port(self.ports().audio_port);
            let mut audio_peer = peer;
            audio_peer.set_port(self.ports().audio_port);
            let known_audio = self.known_audio_peer.lock().unwrap().get(&session).copied();
            let params = crate::audio::sender::AudioParams {
                peer: known_audio.unwrap_or(audio_peer),
                local_port: self.ports().audio_port,
                ssrc: a.ssrc,
                remote_ssrc: a.remote_ssrc,
                payload_type: a.payload_type,
                send_key: a_send,
                recv_key: a_recv,
            };
            let sender = self.audio_mux(audio_bind).and_then(|audio_mux| {
                let (a_tx, a_rx) = audio_mux.register_with_hint(
                    session,
                    peer_ip,
                    audio_peer,
                    known_audio,
                    a.remote_ssrc,
                    &a_recv,
                );
                media_audio_tx = Some(a_tx.clone());
                crate::audio::sender::AudioSender::start_muxed(
                    params,
                    a_tx,
                    a_rx,
                    audio_source,
                )
            });
            match sender {
                Ok(sender) => {
                    info!(
                        session,
                        ssrc = format_args!("{:#x}", a.ssrc),
                        "HP audio prepared"
                    );
                    Some(sender)
                }
                Err(e) => {
                    warn!("HP audio unavailable, continuing with video only: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let stop = Arc::new(AtomicBool::new(false));
        let resized_to = Arc::new(Mutex::new(None));
        let thread_stop = stop.clone();
        let thread_resized_to = resized_to.clone();
        let thread = std::thread::Builder::new()
            .name(format!("hp-media-{session}"))
            .spawn(move || match media::run_media(params, thread_stop) {
                Ok(media::MediaEnd::Stopped) => {}
                Ok(media::MediaEnd::OutputResized {
                    width,
                    height,
                    first_frame_mismatch,
                }) => {
                    let px = |v: u32| v.min(u16::MAX as u32) as u16;
                    *thread_resized_to.lock().unwrap() = Some(OutputResize {
                        pixels: (px(width), px(height)),
                        first_frame_mismatch,
                    });
                }
                Err(e) => warn!(session, "HP media stopped: {e:#}"),
            })?;
        self.media.lock().unwrap().insert(
            session,
            Media {
                video_tx: media_video_tx,
                audio_tx: media_audio_tx,
                target_bps: live_target_bps,
                activated,
                audio,
                stop,
                thread: Some(thread),
                resized_to,
            },
        );

        Ok(Some(MediaAnswer {
            hdr: hdr.is_some(),
            display: Some(display),
            flags: 1,
            audio: a.bytes,
            video1: v.bytes,
            video2: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Frame, monotonic_now};
    use crate::encode::{
        EncodeTimings, EncodedFrame, EncodedTile, Encoder, TileLayout, VideoEncoder,
    };
    use crate::hp::rtcp;
    use crate::hp::srtp::{MASTER_LEN, SrtpContext};
    use crate::rfb::media::{KEY_LEN, StreamOffer};
    use std::net::UdpSocket;
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    struct DummyBuf((u32, u32));
    impl FrameBuffer for DummyBuf {
        fn size(&self) -> (u32, u32) {
            self.0
        }
    }

    #[derive(Default)]
    struct DummyScreen {
        sampled: AtomicBool,
    }
    impl ExternalScreen<DummyBuf> for DummyScreen {
        fn size(&self) -> (u16, u16) {
            (640, 480)
        }
        fn next_frame(&self, after: u64, _timeout: Duration) -> Option<Frame<DummyBuf>> {
            self.sampled.store(true, Ordering::Release);
            if after > 0 {
                std::thread::sleep(Duration::from_millis(20));
                return None;
            }
            let now = monotonic_now();
            let (w, h) = self.size();
            Some(Frame {
                seq: 1,
                buffer: Arc::new(DummyBuf((w.into(), h.into()))),
                damage: vec![],
                presented: Some(now),
                requested_at: std::time::Instant::now(),
                ready_at: std::time::Instant::now(),
            })
        }
    }

    struct DummyEncoder {
        layout: TileLayout,
        tx: Option<Sender<Result<EncodedFrame>>>,
        coded: u64,
    }
    impl VideoEncoder for DummyEncoder {
        type Frame = Frame<DummyBuf>;
        fn layout(&self) -> TileLayout {
            self.layout
        }
        fn request_keyframe(&mut self, _tile: Option<usize>) {}
        fn set_bitrate(&mut self, _bps: u64) {}
        fn submit(&mut self, frame: &Self::Frame) -> Result<()> {
            self.coded += 1;
            let nal = vec![0, 0, 1, 0x26, 0x01, 0xaa, 0xbb, 0xcc];
            let tiles = (0..self.layout.tile_count)
                .map(|i| EncodedTile {
                    index: i as u8,
                    keyframe: true,
                    ltr_refresh: false,
                    ltr_mark_slot: None,
                    data: nal.clone(),
                })
                .collect();
            if let Some(tx) = &self.tx {
                let _ = tx.send(Ok(EncodedFrame {
                    seq: frame.seq,
                    changed_tiles: [true; crate::encode::TILE_COUNT],
                    tiles,
                    timings: EncodeTimings::default(),
                    presented: frame.presented,
                    frame_size: (self.layout.width as u16, self.layout.height as u16),
                }));
            }
            Ok(())
        }
        fn coded_frames(&self) -> u64 {
            self.coded
        }
        fn wants_frame(&self) -> bool {
            false
        }
        fn set_stream_output(&mut self, tx: Sender<Result<EncodedFrame>>) {
            self.tx = Some(tx);
        }
    }

    struct DummyEncoderFactory;
    impl EncoderFactory<DummyBuf> for DummyEncoderFactory {
        fn open_with_config(
            &self,
            layout: TileLayout,
            _fps: u32,
            _bitrate_bps: Option<u64>,
        ) -> Result<Encoder<DummyBuf>> {
            Ok(Box::new(DummyEncoder {
                layout,
                tx: None,
                coded: 0,
            }))
        }
    }

    fn make_offer_config(v_send: u8, v_recv: u8) -> MediaStreamConfig {
        let video_offer = include_bytes!("../tests/fixtures/offer7.bin").to_vec();
        // Build a valid audio offer plist (mode 8) by cloning offer7's envelope with audioSettings.
        let audio_offer = {
            let mut blob = negotiation::Offer::parse(&video_offer).unwrap().blob;
            blob.audio = Some(negotiation::AudioSettings {
                rtp_ssrc: 0x3344_5566,
                ..Default::default()
            });
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            use std::io::Write;
            enc.write_all(&blob.encode()).unwrap();
            let compressed = enc.finish().unwrap();
            let mut val: plist::Value = plist::from_bytes(&video_offer).unwrap();
            let dict = val.as_dictionary_mut().unwrap();
            dict.insert(
                "avcMediaStreamNegotiatorMode".into(),
                plist::Value::Integer(8.into()),
            );
            dict.insert(
                "avcMediaStreamNegotiatorMediaBlob".into(),
                plist::Value::Data(compressed),
            );
            let mut out = Vec::new();
            val.to_writer_binary(&mut out).unwrap();
            out
        };
        MediaStreamConfig {
            version: 3,
            flags: 0,
            v3: 0,
            v4: 0,
            session_id: [0; 16],
            audio: StreamOffer {
                key_viewer_to_server: [v_recv.wrapping_add(1); KEY_LEN],
                key_server_to_viewer: [v_send.wrapping_add(1); KEY_LEN],
                offer: audio_offer,
            },
            video1: StreamOffer {
                key_viewer_to_server: [v_recv; KEY_LEN],
                key_server_to_viewer: [v_send; KEY_LEN],
                offer: video_offer,
            },
            video2: None,
        }
    }

    fn srtcp_rr(key: &[u8; MASTER_LEN], ssrc: u32) -> Vec<u8> {
        let mut pkt = vec![0x80, rtcp::PT_RR, 0, 1];
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        SrtpContext::new(key).protect_rtcp(&mut pkt).unwrap();
        pkt
    }

    #[test]
    fn multiple_hp_clients_share_one_udp_port_with_nat_latching() {
        // Reserve a free UDP port pair by probing an ephemeral port.
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let screen = Arc::new(DummyScreen::default());
        let source = screen.clone();
        let hp = HpServer::new_per_session(
            Arc::new(move |_| source.clone()),
            SocketAddr::from(([127, 0, 0, 1], port)),
            port,
            Arc::new(DummyEncoderFactory),
            None,
            false,
        );

        let local: SocketAddr = format!("127.0.0.1:5990").parse().unwrap();
        let peer1: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let peer2: SocketAddr = "127.0.0.1:50002".parse().unwrap();

        assert!(hp.available(peer1.ip()));
        let cfg1 = make_offer_config(0x10, 0x20);
        let ans1 = hp.configure(1, local, peer1, cfg1, false).unwrap().unwrap();
        assert!(!ans1.video1.is_empty());

        // Second client from the SAME IP is also accepted concurrently!
        assert!(hp.available(peer2.ip()));
        let cfg2 = make_offer_config(0x30, 0x40);
        let ans2 = hp.configure(2, local, peer2, cfg2, false).unwrap().unwrap();
        assert!(!ans2.video1.is_empty());

        // Both clients send SRTCP from distinct ephemeral ports (simulating NAT port rewriting).
        let server_udp = SocketAddr::from(([127, 0, 0, 1], port));
        let offer_ssrc = negotiation::Offer::parse(include_bytes!("../tests/fixtures/offer7.bin"))
            .unwrap()
            .blob
            .screen
            .unwrap()
            .rtp_ssrc;

        let c1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let c2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        c1.set_read_timeout(Some(Duration::from_millis(60))).unwrap();
        c2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

        c1.send_to(&srtcp_rr(&[0x20; KEY_LEN], offer_ssrc), server_udp)
            .unwrap();
        c2.send_to(&srtcp_rr(&[0x40; KEY_LEN], offer_ssrc), server_udp)
            .unwrap();

        let mut buf = [0u8; 2048];
        // No SRTP video is emitted before the 1010 type-2 TCP answer has flushed.
        assert!(c1.recv(&mut buf).is_err());
        // The display can still be repainting the picker for HDR.
        assert!(!screen.sampled.load(Ordering::Acquire));

        c1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        hp.answer_sent(1);
        hp.answer_sent(2);

        // Both clients receive SRTP video packets encrypted with their own server->viewer key!
        let mut dec1 = SrtpContext::new(&[0x10; KEY_LEN]);
        let mut dec2 = SrtpContext::new(&[0x30; KEY_LEN]);

        let n1 = c1.recv(&mut buf).unwrap();
        assert!(screen.sampled.load(Ordering::Acquire));
        let mut p1 = buf[..n1].to_vec();
        assert!(dec1.unprotect_rtp(&mut p1).is_ok());

        let n2 = c2.recv(&mut buf).unwrap();
        let mut p2 = buf[..n2].to_vec();
        assert!(dec2.unprotect_rtp(&mut p2).is_ok());

        assert!(hp.active(1));
        assert!(hp.active(2));
        hp.stop(1);
        assert!(!hp.active(1));
        assert!(hp.active(2));
        hp.stop(2);
        assert!(!hp.active(2));
    }

    #[test]
    fn renegotiation_preserves_session_target_bitrate_with_cold_slow_start() {
        use crate::hp::ratecontrol::{COLD_START_BPS, RESUME_FLOOR_BPS};

        struct RecordingFactory(Arc<Mutex<Vec<Option<u64>>>>);
        impl EncoderFactory<DummyBuf> for RecordingFactory {
            fn open_with_config(
                &self,
                layout: TileLayout,
                _fps: u32,
                bitrate_bps: Option<u64>,
            ) -> Result<Encoder<DummyBuf>> {
                self.0.lock().unwrap().push(bitrate_bps);
                Ok(Box::new(DummyEncoder {
                    layout,
                    tx: None,
                    coded: 0,
                }))
            }
        }

        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let opened = Arc::new(Mutex::new(Vec::new()));
        let hp = HpServer::new_per_session(
            Arc::new(|_| Arc::new(DummyScreen::default())),
            SocketAddr::from(([127, 0, 0, 1], port)),
            port,
            Arc::new(RecordingFactory(opened.clone())),
            None,
            false,
        );

        let local: SocketAddr = "127.0.0.1:5990".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:50010".parse().unwrap();

        let wait_opened = |n: usize| {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while opened.lock().unwrap().len() < n {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        hp.configure(7, local, peer, make_offer_config(0x11, 0x22), false)
            .unwrap();
        wait_opened(1);
        assert_eq!(
            opened.lock().unwrap()[0],
            Some(u64::from(COLD_START_BPS)),
            "cold MODE_VIDEO session slow-starts at 8 Mbps instead of 20 Mbps"
        );

        // Simulate rate controller converging down to 4.2 Mbps before client renegotiates.
        hp.media
            .lock()
            .unwrap()
            .get(&7)
            .unwrap()
            .target_bps
            .store(4_200_000, Ordering::Relaxed);
        hp.configure(7, local, peer, make_offer_config(0x33, 0x44), false)
            .unwrap();
        wait_opened(2);
        assert_eq!(opened.lock().unwrap()[1], Some(4_200_000));

        // Simulate crash to 1.0 Mbps floor followed by display-change stop + configure.
        hp.media
            .lock()
            .unwrap()
            .get(&7)
            .unwrap()
            .target_bps
            .store(1_000_000, Ordering::Relaxed);
        hp.stop(7);
        hp.configure(7, local, peer, make_offer_config(0x55, 0x66), false)
            .unwrap();
        wait_opened(3);
        assert_eq!(
            opened.lock().unwrap()[2],
            Some(u64::from(RESUME_FLOOR_BPS)),
            "resumed bitrate floors at 2.5 Mbps instead of pinning at 1 Mbps or resetting to 20 Mbps"
        );
        hp.stop(7);
    }
}
