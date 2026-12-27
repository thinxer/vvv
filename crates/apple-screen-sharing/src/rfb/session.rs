// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use super::Config;
use super::crypt::{self, RecordWriter};
use super::dh::ecb_decrypt;
use super::encode::{ENC_MVS, ENC_ZLIB, Encoder};
use super::handshake;
use super::media::{self, ENC_MEDIA_STREAM, MediaStreamConfig};
use super::messages::{ClientMessage, EventBlock, InboundFramer};
use super::pixel::PixelFormat;
use super::pseudo::{self, ENC_CURSOR_ALPHA, ENC_CURSOR_POSITION, ENC_DESKTOP_SIZE};
use super::{AppliedDisplay, SessionId};
use crate::clipboard::{
    self, ClipContent, ClipboardSession, ServerClipboardEvent, mime as clip_mime,
    proto as clip_proto,
};
use crate::display::apple::{
    self, DISPLAY_INFO2_ON_CONSOLE, DISPLAY_INFO2_VIRTUAL, DisplayInfo2Entry,
    SCREEN_FLAG_DYNAMIC_RESOLUTION, SCREEN_FLAG_MAIN,
};
use crate::input::{self, Event2, InputSink, LoggingSink, TouchReport};
use crate::source::{CursorSource, FrameSource};

const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(33);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(33);
const MAX_AUTO_INTERVAL: Duration = Duration::from_secs(10);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const ENCRYPTION_METHOD: u32 = 1;
const MAX_RECTS: usize = 64;
const HP_OFFER_GRACE: Duration = Duration::from_secs(2);
/// Window after offering HP ports during which RFB MVS frames use compact coarse encoding so
/// high-resolution desktops do not clog slow cellular TCP sockets ahead of HP negotiation.
const HP_BOOTSTRAP_COARSE_WINDOW: Duration = Duration::from_secs(10);
const HP_BOOTSTRAP_DEDUP_WINDOW: Duration = Duration::from_secs(3);
/// Spacing and cap for tiny 8x8 AutoFramebufferUpdate nudges to `app_id = 0` viewers (Ferry)
/// so they upgrade from Standard RFB to HP UDP promptly even on an idle desktop.
const HP_BOOTSTRAP_NUDGE_INTERVAL: Duration = Duration::from_millis(180);
const HP_BOOTSTRAP_MAX_NUDGES: u8 = 6;
const ENCRYPTION_OFFER_GRACE: Duration = Duration::from_millis(500);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Apple MiscStatus (msg 20) heartbeat (version 1, status 4), sent during TCP silence.
const STATUS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const MSG_MISC_STATUS: u8 = 20;
const STATUS_SESSION_ENDED_BY_USER: u16 = 1;
const STATUS_HEARTBEAT: [u8; 8] = [MSG_MISC_STATUS, 0, 0, 4, 0, 1, 0, 4];

type Rect = (u16, u16, u16, u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutoUpdate {
    rect: Rect,
    interval: Duration,
}

fn random_encryption_keys() -> ([u8; 16], [u8; 16]) {
    let (mut key, mut iv) = ([0u8; 16], [0u8; 16]);
    rand::fill(&mut key[..]);
    rand::fill(&mut iv[..]);
    (key, iv)
}

#[derive(Debug, PartialEq, Eq)]
enum OutboundAction {
    Send {
        bytes: Vec<u8>,
        mvs_budget: Option<Duration>,
    },
    HpAnswerSent,
}

#[derive(Default)]
struct OutboundFramer {
    enc: Option<RecordWriter>,
    actions: VecDeque<OutboundAction>,
    sent_count: u64,
}

impl OutboundFramer {
    fn send(&mut self, msg: &[u8]) {
        self.send_frame(msg, None);
    }

    fn send_frame(&mut self, msg: &[u8], mvs_budget: Option<Duration>) {
        let bytes = match &mut self.enc {
            Some(enc) => {
                let mut sealed = Vec::with_capacity(msg.len() + msg.len() / 512 + 64);
                enc.seal(msg, &mut sealed);
                sealed
            }
            None => msg.to_vec(),
        };
        self.sent_count += 1;
        self.actions
            .push_back(OutboundAction::Send { bytes, mvs_budget });
    }

    fn enable_encryption(&mut self, key: [u8; 16], iv: [u8; 16]) {
        self.enc = Some(RecordWriter::new(&key, &iv));
    }

    fn push_hp_answer_sent(&mut self) {
        self.actions.push_back(OutboundAction::HpAnswerSent);
    }

    fn pop_front(&mut self) -> Option<OutboundAction> {
        self.actions.pop_front()
    }

    fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

pub async fn run(stream: TcpStream, cfg: Arc<Config>, id: SessionId) -> Result<()> {
    run_until(stream, cfg, id, std::future::pending::<()>()).await
}

pub(super) async fn run_until(
    stream: TcpStream,
    cfg: Arc<Config>,
    id: SessionId,
    shutdown: impl std::future::Future,
) -> Result<()> {
    stream.set_nodelay(true)?;
    set_keepalive(&stream);
    set_notsent_lowat(&stream);
    let local = stream.local_addr()?;
    let peer = stream.peer_addr()?;
    run_stream(stream, local, peer, cfg, id, shutdown).await
}

pub(crate) async fn run_stream<S>(
    mut stream: S,
    local: SocketAddr,
    peer: SocketAddr,
    cfg: Arc<Config>,
    id: SessionId,
    shutdown: impl std::future::Future,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let source = blocking(|| match &cfg.session_frame_source {
        Some(make) => make(id),
        None => (cfg.frame_source)(),
    })
    .context("creating frame source")?;
    let (w, h) = source.size();
    let cmds = cfg.server_cmds(canonical_ip(peer.ip()));

    // The HP backend has one pair of media ports. Hold this permit until teardown.
    let mut permit = None;
    let admission = async {
        if let Some(slot) = &cfg.viewer_slot {
            permit = Some(
                slot.clone()
                    .try_lock_owned()
                    .map_err(|_| anyhow!("An Apple Screen Sharing viewer is already connected"))?,
            );
        }
        Ok(())
    };
    let handshake = handshake::run_with_admission(
        &mut stream,
        &cfg.auth,
        w,
        h,
        &PixelFormat::NATIVE,
        &cfg.name,
        &cmds,
        admission,
    );
    tokio::pin!(shutdown);
    let hs = tokio::select! {
        _ = &mut shutdown => return Ok(()),
        hs = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake) =>
            hs.map_err(|_| anyhow!("handshake timed out after {HANDSHAKE_TIMEOUT:?}"))??,
    };
    let Some(hs) = hs else {
        return Ok(());
    };
    info!(%local, user = %hs.username, flags = format_args!("{:#04x}", hs.client_flags), ?cmds, "session started");

    let mut cursor: Box<dyn CursorSource> = blocking(|| match &cfg.session_cursor_source {
        Some(make) => make(id),
        None => (cfg.cursor_source)(),
    });
    let input: Box<dyn InputSink> = match (&cfg.session_input, &cfg.input) {
        (Some(make), _) => blocking(|| make(id, &hs.username, w as u32, h as u32))
            .context("creating input sink")?,
        (None, Some(make)) => blocking(|| make(w as u32, h as u32)).context("creating input sink")?,
        (None, None) => Box::new(LoggingSink),
    };
    let clipboard = cfg
        .session_clipboard
        .as_ref()
        .map(|make| blocking(|| make(id)));
    let now = Instant::now();
    let mut s = Session::new(
        id,
        cfg,
        peer,
        local,
        hs.session_key,
        source,
        input,
        (w, h),
        now,
    );
    s.clipboard = clipboard;
    s.drain_clipboard_events();

    if let Some(display) = &s.cfg.display {
        blocking(|| display.session_started(id)).context("preparing session displays")?;
    }

    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut read_buf = vec![0u8; 64 * 1024];
    let mut frame_rx = s.source.frame_updates();
    let has_notify = frame_rx.is_some();
    let mut fallback_poll_at = now + FALLBACK_POLL_INTERVAL;
    let mut housekeeping = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result = async {
        loop {
            flush_outbound(&mut wr, &mut s).await?;
            let frame_deadline =
                s.next_frame_deadline(has_notify, fallback_poll_at, Instant::now());
            tokio::select! {
                _ = &mut shutdown => break,
                res = rd.read(&mut read_buf) => match res {
                    Ok(0) => {
                        info!("client disconnected");
                        return Ok(());
                    }
                    Ok(n) => {
                        s.handle_bytes(&read_buf[..n], has_notify, Instant::now())?;
                        if s.input.disconnect_requested() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        info!("client disconnected");
                        return Ok(());
                    }
                    Err(e) => return Err(anyhow::Error::from(e).context("reading client message")),
                },
                ready = wait_frame(&mut frame_rx), if !s.media_active && frame_rx.is_some() => {
                    if ready {
                        s.poll_and_maybe_send(Instant::now())?;
                    } else {
                        frame_rx = None;
                    }
                }
                ready = wait_clipboard(&mut s.clipboard), if s.clipboard.is_some() => {
                    if ready {
                        s.drain_clipboard_events();
                    } else {
                        s.clipboard = None;
                    }
                }
                _ = sleep_until_opt(frame_deadline) => {
                    s.on_frame_timer(has_notify, &mut fallback_poll_at, Instant::now())?;
                }
                _ = housekeeping.tick() => {
                    cursor.refresh();
                    s.housekeeping(cursor.as_ref(), Instant::now())?;
                }
            }
        }
        s.end_session();
        flush_outbound(&mut wr, &mut s).await?;
        wr.shutdown().await?;
        // Let the peer see the final record and FIN even with input in flight.
        // Dropping a TCP socket with unread bytes would send a reset.
        let _ = tokio::time::timeout(Duration::from_millis(250), async {
            while let Ok(1..) = rd.read(&mut read_buf).await {}
        })
        .await;
        Ok(())
    }
    .await;
    drop(s);
    result
}

async fn flush_outbound<W: AsyncWrite + Unpin>(wr: &mut W, s: &mut Session) -> Result<()> {
    while let Some(action) = s.outbound.pop_front() {
        match action {
            OutboundAction::Send { bytes, mvs_budget } => {
                let send_start = Instant::now();
                tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(&bytes))
                    .await
                    .map_err(|_| anyhow!("client stopped reading for {WRITE_TIMEOUT:?}"))?
                    .context("writing to client")?;
                if let Some(budget) = mvs_budget {
                    s.observe_mvs_write(bytes.len(), send_start.elapsed(), budget);
                }
            }
            OutboundAction::HpAnswerSent => {
                if let Some(hp) = &s.cfg.hp {
                    blocking(|| hp.answer_sent(s.id));
                }
            }
        }
    }
    Ok(())
}

async fn wait_frame(rx: &mut Option<crate::source::FrameUpdates>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn wait_clipboard(clip: &mut Option<Box<dyn ClipboardSession>>) -> bool {
    match clip.as_deref_mut() {
        Some(c) => c.wait_ready().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(tokio::time::Instant::from_std(t)).await,
        None => std::future::pending().await,
    }
}

struct RfbStats {
    since: Instant,
    updates: u64,
    bytes: u64,
    rects: u64,
    encode: Duration,
}

impl RfbStats {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            updates: 0,
            bytes: 0,
            rects: 0,
            encode: Duration::ZERO,
        }
    }
}

/// Aggregates input counts and decoded mouse data; key contents remain trace-only.
#[derive(Default)]
struct InputStats {
    keys: u64,
    pointer: u64,
    scroll: u64,
    touch: u64,
    gesture: u64,
    encrypted: u64,
    enc_keys: u64,
    msg16_mouse: u64,
    msg23_mouse: u64,
    mouse_button_masks: [u64; 8],
    mouse_raw: Option<(u8, i16, i16)>,
    since: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CaptureSizeMismatch {
    negotiated: (u16, u16),
    captured: (u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventBlockMode {
    AuthKey,
    StreamKey,
    Plaintext,
}

#[derive(Clone, Copy)]
struct Event2Meta {
    hdr_flags: u8,
    prefix: [u8; 6],
    body_len: usize,
}

impl std::fmt::Debug for Event2Meta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hdr_flags={:#04x} body_len={} prefix={:02x?}",
            self.hdr_flags, self.body_len, self.prefix
        )
    }
}

struct Session {
    input_stats: InputStats,
    id: SessionId,
    input: Box<dyn InputSink>,
    clipboard: Option<Box<dyn ClipboardSession>>,
    clipboard_ready: bool,
    shared_clipboard: bool,
    server_clipboard_mimes: Vec<&'static str>,
    /// The display scale reported by the viewer; mouse events already use framebuffer coordinates.
    display_scale: f64,
    /// Viewer version > 10: the mac keycode in event blocks also needs flags bit 1.
    keycode_needs_bit1: bool,
    /// Set after a msg 29 resize; sent as DisplayInfo2/DisplayInfo once the new size is live.
    display_applied: Option<AppliedDisplay>,
    pending_display_info: Option<AppliedDisplay>,
    /// The viewer's last msg 29 asked for dynamic resolution.
    dynamic_resolution: bool,
    hdr_requested: bool,
    stats: RfbStats,
    source: Box<dyn FrameSource>,
    /// HP media is streaming, so RFB framebuffer updates are paused.
    media_active: bool,
    range_negotiated: bool,
    cfg: Arc<Config>,
    peer: SocketAddr,
    local: SocketAddr,
    auth_key: [u8; 16],
    stream_key: Option<[u8; 16]>,
    event_block_mode: Option<EventBlockMode>,
    inbound: InboundFramer,
    outbound: OutboundFramer,
    next_encryption_keys: fn() -> ([u8; 16], [u8; 16]),
    pf: PixelFormat,
    encodings: Vec<i32>,
    encoding: Option<i32>,
    encoder: Encoder,
    supports_status: bool,
    last_outbound_count: u64,
    last_outbound_at: Instant,
    skipped_standard_frame: bool,
    pending: Option<Rect>,
    auto: Option<AutoUpdate>,
    auto_uses_flags: bool,
    last_frame_sent: Option<Instant>,
    target_fps: u32,
    fb_size: (u16, u16),
    next_cursor_id: u32,
    cursor_serial: Option<u64>,
    cursor_pos: Option<(u16, u16)>,
    viewer_app_id: Option<u32>,
    hp_offered: bool,
    hp_offered_at: Option<Instant>,
    hp_offer_deadline: Option<Instant>,
    hp_offer_wait_encryption_until: Option<Instant>,
    hp_bootstrap_full_sent: bool,
    hp_bootstrap_nudges: u8,
    coarse_baseline: bool,
    deferred_frame: bool,
    /// HP media was stopped on purpose for a display change; a new msg 28 is expected.
    hp_restarting: bool,
    last_first_frame_mismatch: Option<CaptureSizeMismatch>,
    unsupported_size: Option<(u16, u16)>,
}

impl Session {
    fn end_session(&mut self) {
        // Apple LocalUserClosedConnection. Use normal framing even during HP
        // streaming so encrypted sessions receive a valid final control record.
        if self.supports_status {
            self.outbound
                .send(&clip_proto::misc_state_change(STATUS_SESSION_ENDED_BY_USER));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        id: SessionId,
        cfg: Arc<Config>,
        peer: SocketAddr,
        local: SocketAddr,
        auth_key: [u8; 16],
        source: Box<dyn FrameSource>,
        input: Box<dyn InputSink>,
        fb_size: (u16, u16),
        now: Instant,
    ) -> Self {
        Self {
            input_stats: InputStats::default(),
            id,
            input,
            clipboard: None,
            clipboard_ready: false,
            shared_clipboard: false,
            server_clipboard_mimes: Vec::new(),
            display_scale: 1.0,
            keycode_needs_bit1: false,
            display_applied: None,
            pending_display_info: None,
            dynamic_resolution: false,
            hdr_requested: false,
            stats: RfbStats::new(now),
            source,
            media_active: false,
            range_negotiated: false,
            cfg,
            peer,
            local,
            auth_key,
            stream_key: None,
            event_block_mode: None,
            inbound: InboundFramer::default(),
            outbound: OutboundFramer::default(),
            next_encryption_keys: random_encryption_keys,
            pf: PixelFormat::NATIVE,
            encodings: Vec::new(),
            encoding: None,
            encoder: Encoder::default(),
            supports_status: false,
            last_outbound_count: 0,
            last_outbound_at: now,
            skipped_standard_frame: false,
            pending: None,
            auto: None,
            auto_uses_flags: false,
            last_frame_sent: None,
            target_fps: crate::server::DEFAULT_REFRESH_HZ,
            fb_size,
            next_cursor_id: pseudo::FIRST_CURSOR_ID,
            cursor_serial: None,
            cursor_pos: None,
            viewer_app_id: None,
            hp_offered: false,
            hp_offered_at: None,
            hp_offer_deadline: None,
            hp_offer_wait_encryption_until: None,
            hp_bootstrap_full_sent: false,
            hp_bootstrap_nudges: 0,
            coarse_baseline: false,
            deferred_frame: false,
            hp_restarting: false,
            last_first_frame_mismatch: None,
            unsupported_size: None,
        }
    }

    fn select_encoding(&mut self) {
        self.encoding = self
            .encodings
            .iter()
            .copied()
            .find(|&id| id == ENC_ZLIB || (id == ENC_MVS && self.pf.bits_per_pixel == 32));
    }

    fn supports(&self, encoding: i32) -> bool {
        self.encodings.contains(&encoding)
    }

    fn handle_bytes(&mut self, bytes: &[u8], has_notify: bool, now: Instant) -> Result<()> {
        self.inbound.push(bytes);
        loop {
            let was_encrypted = self.inbound.is_encrypted();
            match self.inbound.next_message()? {
                Some(msg) => {
                    self.handle(msg, has_notify, now)?;
                    if !was_encrypted && self.inbound.is_encrypted() {
                        self.hp_offer_wait_encryption_until = None;
                        self.offer_media_stream(now);
                    }
                }
                None => {
                    if !was_encrypted && self.inbound.is_encrypted() {
                        self.hp_offer_wait_encryption_until = None;
                        self.offer_media_stream(now);
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, msg: ClientMessage, has_notify: bool, now: Instant) -> Result<()> {
        match msg {
            ClientMessage::SetPixelFormat(new) => {
                debug!(?new, "SetPixelFormat");
                new.validate()?;
                if new != self.pf {
                    self.cursor_serial = None;
                    self.encoder.forget_damage();
                }
                self.pf = new;
                self.select_encoding();
            }
            ClientMessage::SetEncodings(list) => {
                info!(?list, "SetEncodings");
                self.encodings = list;
                self.cursor_serial = None;
                self.select_encoding();
                if !self.supports(ENC_MEDIA_STREAM) {
                    self.hp_offer_deadline = None;
                    self.hp_offer_wait_encryption_until = None;
                }
                if let Some(display) = self.pending_display_info.take() {
                    self.send_display_info(display);
                }
                debug!(encoding = ?self.encoding, "selected encoding");
                self.offer_media_stream(now);
            }
            ClientMessage::FramebufferUpdateRequest {
                incremental,
                x,
                y,
                w,
                h,
            } => {
                debug!(incremental, x, y, w, h, "FramebufferUpdateRequest");
                // Screen Sharing can request a full refresh alongside a resize. The first
                // HP keyframe supplies it. Encoding the paused RFB source can put a large
                // Raw rectangle ahead of the media answer on this same TCP connection.
                if self.hp_restarting {
                    debug!(w, h, "leaving the resize refresh to HP");
                    return Ok(());
                }
                let rect = clamp((x, y, w, h), self.fb_size);
                if incremental {
                    self.pending = Some(rect);
                    if has_notify {
                        self.poll_and_maybe_send(now)?;
                    }
                } else {
                    let full = (0, 0, self.fb_size.0, self.fb_size.1);
                    if self.viewer_app_id == Some(0)
                        && self.hp_offered
                        && !self.media_active
                        && (x, y, w, h) == full
                    {
                        self.hp_offer_deadline = None;
                        self.deferred_frame = false;
                        let in_dedup = self.hp_offered_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < HP_BOOTSTRAP_DEDUP_WINDOW
                        });
                        if self.hp_bootstrap_full_sent && in_dedup {
                            return Ok(());
                        }
                        self.hp_bootstrap_full_sent = true;
                    }
                    self.pending = None;
                    self.send_frame(&[rect], now)?;
                }
            }
            ClientMessage::AutoFramebufferUpdate {
                flags,
                interval_ms,
                x,
                y,
                w,
                h,
            } => {
                if flags != 0 {
                    self.auto_uses_flags = true;
                }
                let enabled = interval_ms != u32::MAX && (!self.auto_uses_flags || flags != 0);
                let interval = if interval_ms == 0 {
                    Duration::ZERO
                } else {
                    Duration::from_millis(u64::from(interval_ms)).min(MAX_AUTO_INTERVAL)
                };
                info!(enabled, flags, interval_ms, x, y, w, h, "AutoFramebufferUpdate");
                self.auto = enabled.then(|| AutoUpdate {
                    rect: clamp((x, y, w, h), self.fb_size),
                    interval,
                });
                if has_notify {
                    self.poll_and_maybe_send(now)?;
                }
            }
            ClientMessage::KeyEvent { down, keysym } => {
                tracing::trace!(down, keysym = format_args!("{keysym:#x}"), "KeyEvent");
                self.input_stats.keys += 1;
                input_result("key", self.input.key(down, keysym, None));
            }
            ClientMessage::PointerEvent { buttons, x, y } => {
                tracing::trace!(buttons, x, y, "PointerEvent");
                self.input_stats.pointer += 1;
                input_result("pointer", self.input.pointer(x as i32, y as i32, buttons));
            }
            ClientMessage::EncryptedEvent { flags, block } => {
                self.apply_encrypted_event("EncryptedEvent", flags, block, false, None);
            }
            ClientMessage::EventMessage2 { hdr_flags, body } => {
                match Event2::parse(hdr_flags, &body) {
                    Ok(Event2::Scroll(ev)) => {
                        self.input_stats.scroll += 1;
                        input_result("scroll", self.input.scroll(&ev))
                    }
                    Ok(Event2::KeyMouse { flags, block, .. }) => {
                        let meta = body
                            .get(..6)
                            .and_then(|s| s.try_into().ok())
                            .map(|prefix| Event2Meta {
                                hdr_flags,
                                prefix,
                                body_len: body.len(),
                            });
                        self.apply_encrypted_event("EventMessage2/V2", flags, block, true, meta);
                    }
                    Ok(Event2::Gesture(ev)) => {
                        self.input_stats.gesture += 1;
                        input_result("gesture", self.input.gesture(&ev));
                    }
                    Ok(other) => debug!(?other, "EventMessage2 dropped"),
                    Err(e) => warn!("EventMessage2: {e:#}"),
                }
            }
            ClientMessage::HidReport {
                display: display_id,
                report,
            } => match TouchReport::parse(display_id, &report) {
                Some(touch) => {
                    self.input_stats.touch += 1;
                    input_result("touch", self.input.touch(&touch));
                }
                None => debug!(
                    display_id,
                    len = report.len(),
                    report_id = report.first().copied(),
                    "HidReport ignored"
                ),
            },
            ClientMessage::SetKeyboardInputSource(payload) => {
                match input::parse_input_source(&payload) {
                    Some(id) => {
                        info!(%id, "SetKeyboardInputSource");
                        input_result("input source", self.input.set_input_source(&id));
                    }
                    None => warn!(len = payload.len(), "SetKeyboardInputSource not decoded"),
                }
            }
            ClientMessage::ViewerInfo(v) => {
                self.viewer_app_id = Some(v.app_id);
                self.keycode_needs_bit1 = v.app_version[0] > 10;
                self.supports_status = v.features[MSG_MISC_STATUS as usize / 8]
                    & (0x80 >> (MSG_MISC_STATUS % 8))
                    != 0;
                info!(
                    version = v.version,
                    app_id = v.app_id,
                    app_version = ?v.app_version,
                    os_version = ?v.os_version,
                    features = ?v.feature_bits(),
                    "ViewerInfo"
                );
            }
            ClientMessage::SetEncryption {
                cmd,
                param,
                methods,
            } => {
                info!(cmd, param, ?methods, "SetEncryption");
                self.set_encryption(cmd, &methods);
            }
            ClientMessage::MediaStreamConfig(raw) => self.media_stream_config(&raw, now)?,
            ClientMessage::SetDisplayConfiguration(raw) => {
                let mut resized = None;
                match apple::parse_display_configuration(&raw) {
                    Ok(req) => {
                        let pref = req.displays.first().and_then(|d| d.preferred());
                        if let Some(m) = pref {
                            self.target_fps = crate::server::clamp_refresh_hz(
                                m.refresh_hz,
                                crate::server::MAX_REFRESH_HZ,
                            );
                        }
                        info!(
                            displays = req.displays.len(),
                            pixels = ?pref.map(|m| (m.pixel_width, m.pixel_height)),
                            points = ?pref.map(|m| (m.point_width, m.point_height)),
                            scale = ?pref.map(|m| m.scale()),
                            hz = ?pref.map(|m| m.refresh_hz),
                            "SetDisplayConfiguration"
                        );
                        self.hdr_requested =
                            pref.is_some_and(|m| m.flags & apple::MODE_FLAG_HDR != 0);
                        self.dynamic_resolution =
                            req.displays.first().is_some_and(|d| d.dynamic_resolution());
                        // Like Apple's host: stop HP media, resize, then offer a new stream.
                        self.last_first_frame_mismatch = None;
                        self.stop_hp_for_display_change();
                        if let Some(display) = self.cfg.display.clone() {
                            match blocking(|| display.configure(self.id, &req)) {
                                Ok(Some(applied)) => {
                                    self.display_scale = applied.scale;
                                    info!(
                                        ?applied,
                                        dynamic = self.dynamic_resolution,
                                        "output resized for viewer"
                                    );
                                    resized = Some(applied);
                                }
                                Ok(None) => {}
                                Err(e) => warn!("display resize failed: {e:#}"),
                            }
                        }
                    }
                    Err(e) => warn!(
                        len = raw.len(),
                        "SetDisplayConfiguration not decoded: {e:#}"
                    ),
                }
                // The viewer waits for display info after every msg 29, even when the size is
                // unchanged or the resize was refused or failed; without it the viewer hangs.
                match resized {
                    Some(applied) if applied.pixels != self.fb_size => {
                        self.display_applied = Some(applied);
                    }
                    Some(applied) => self.send_display_info(applied),
                    None => self.send_display_info(self.display_at(self.fb_size)),
                }
                self.reoffer_hp(now);
            }
            ClientMessage::ClientCutText(raw) => {
                let text = String::from_utf8_lossy(&raw);
                info!(len = text.len(), "ClientCutText");
                if let Some(clip) = self.clipboard.as_mut() {
                    clip.set_viewer_data(ClipContent::text(&text));
                }
            }
            ClientMessage::AutoPasteboard { cmd } => {
                let on = cmd == clip_proto::AUTO_PASTEBOARD_ON;
                info!(cmd, on, "AutoPasteboard");
                self.shared_clipboard = on;
                if on {
                    self.announce_guest_clipboard();
                }
            }
            ClientMessage::ClipboardRequest { flags, opaque } => {
                debug!(flags, opaque, "ViewerClipboardRequest");
                if let Some(clip) = self.clipboard.as_mut() {
                    if self.server_clipboard_mimes.is_empty() {
                        let empty = clip_proto::server_clipboard_data(opaque, &ClipContent::default());
                        self.outbound.send(&empty);
                    } else {
                        clip.request_server_data(Some(opaque), &self.server_clipboard_mimes);
                    }
                }
            }
            ClientMessage::ClipboardSend {
                flags,
                session,
                uncompressed_len,
                data,
            } => {
                debug!(
                    flags,
                    session,
                    uncompressed_len,
                    len = data.len(),
                    "ViewerClipboardSend"
                );
                if let Some(clip) = self.clipboard.as_mut() {
                    match clip_proto::decode_viewer_send(flags, uncompressed_len, &data) {
                        Ok(clipboard::proto::ViewerPasteboard::Promises(mimes)) => {
                            info!(?mimes, "viewer pasteboard promises");
                            clip.set_viewer_promises(mimes);
                        }
                        Ok(clipboard::proto::ViewerPasteboard::Data(content)) => {
                            info!(types = ?content.summary(), "viewer pasteboard data");
                            clip.set_viewer_data(content);
                        }
                        Err(e) => warn!("viewer pasteboard decode failed: {e:#}"),
                    }
                }
            }
            ClientMessage::Ignored { kind, len } => debug!(kind, len, "ignored client message"),
        }
        Ok(())
    }

    // A guest can already own the clipboard at ServerInit. Marionette expects
    // the encryption update first, so keep only the latest offer until the
    // first framebuffer update or HP answer has been queued.
    fn start_clipboard(&mut self) {
        if !self.clipboard_ready {
            self.clipboard_ready = true;
            self.announce_guest_clipboard();
        }
    }

    fn announce_guest_clipboard(&mut self) {
        if !self.clipboard_ready || self.server_clipboard_mimes.is_empty() {
            return;
        }
        if self.shared_clipboard {
            self.outbound.send(&clip_proto::misc_state_change(
                clip_proto::STATE_PASTEBOARD_UPDATED,
            ));
            debug!(mimes = ?self.server_clipboard_mimes, "sent PasteboardUpdated");
        } else if self.server_clipboard_mimes.contains(&clip_mime::TEXT)
            && let Some(clip) = self.clipboard.as_mut()
        {
            clip.request_server_data(None, &[clip_mime::TEXT]);
        }
    }

    fn drain_clipboard_events(&mut self) {
        while let Some(ev) = self.clipboard.as_mut().and_then(|c| c.poll_event()) {
            match ev {
                ServerClipboardEvent::Updated { offered_mimes } => {
                    self.server_clipboard_mimes = offered_mimes;
                    self.announce_guest_clipboard();
                }
                ServerClipboardEvent::NeedsViewerData => {
                    if self.shared_clipboard {
                        self.outbound.send(&clip_proto::misc_state_change(
                            clip_proto::STATE_PASTEBOARD_NEEDS_DATA,
                        ));
                        debug!("sent PasteboardNeedsData");
                    }
                }
                ServerClipboardEvent::Reply {
                    opaque: Some(session),
                    content,
                } => {
                    let msg = clip_proto::server_clipboard_data(session, &content);
                    self.outbound.send(&msg);
                    info!(session, types = ?content.summary(), "sent ServerClipboardData");
                }
                ServerClipboardEvent::Reply {
                    opaque: None,
                    content,
                } => {
                    if self.clipboard_ready && !self.shared_clipboard
                        && let Some(text) = content.get(clip_mime::TEXT)
                    {
                        self.outbound.send(&clip_proto::server_cut_text(text));
                        debug!(len = text.len(), "sent ServerCutText");
                    }
                }
            }
        }
    }

    fn frame_budget(&self) -> Duration {
        if let Some(auto) = self.auto
            && !auto.interval.is_zero()
        {
            return auto.interval;
        }
        Duration::from_secs_f64(1.0 / f64::from(self.target_fps.max(1)))
    }

    fn observe_mvs_write(&mut self, bytes: usize, elapsed: Duration, budget: Duration) {
        self.encoder.observe_mvs_write(bytes, elapsed, budget);
    }

    fn can_send_now(&self, now: Instant) -> bool {
        if self.pending.is_some() {
            return true;
        }
        let Some(auto) = self.auto else {
            return false;
        };
        if auto.interval.is_zero() {
            return true;
        }
        self.last_frame_sent
            .is_none_or(|last| now.saturating_duration_since(last) >= auto.interval)
    }

    fn next_frame_deadline(
        &self,
        has_notify: bool,
        fallback_poll_at: Instant,
        now: Instant,
    ) -> Option<Instant> {
        if self.media_active {
            return None;
        }
        if self.deferred_frame {
            return self.hp_offer_deadline;
        }
        if !has_notify {
            let throttled = (self.pending.is_none() && self.skipped_standard_frame)
                .then_some(self.auto)
                .flatten()
                .filter(|a| !a.interval.is_zero())
                .and_then(|a| self.last_frame_sent.map(|t| t + a.interval));
            return Some(match throttled {
                Some(t) => t.max(fallback_poll_at),
                None => fallback_poll_at,
            });
        }
        if self.skipped_standard_frame
            && self.pending.is_none()
            && let Some(auto) = self.auto
            && !auto.interval.is_zero()
        {
            return Some(self.last_frame_sent.map_or(now, |t| t + auto.interval));
        }
        None
    }

    fn on_frame_timer(
        &mut self,
        has_notify: bool,
        fallback_poll_at: &mut Instant,
        now: Instant,
    ) -> Result<()> {
        if !has_notify {
            *fallback_poll_at = now + FALLBACK_POLL_INTERVAL;
        }
        self.poll_and_maybe_send(now)
    }

    fn housekeeping(&mut self, cursor: &dyn CursorSource, now: Instant) -> Result<()> {
        self.log_input_stats(now);
        self.check_media(now);
        self.sync_size();
        self.sync_cursor(cursor)?;
        if self
            .hp_offer_wait_encryption_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.offer_media_stream(now);
        }
        if self
            .hp_offer_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.hp_offer_deadline = None;
        }
        if self.deferred_frame && self.hp_offer_deadline.is_none() {
            self.deferred_frame = false;
            if !self.media_active {
                self.pending = None;
                self.skipped_standard_frame = false;
                self.send_frame(&[(0, 0, self.fb_size.0, self.fb_size.1)], now)?;
            }
        }
        if self.viewer_app_id == Some(0)
            && self.hp_offered
            && !self.media_active
            && self.hp_offer_deadline.is_none()
            && self.auto.is_some()
            && self.outbound.is_empty()
            && self.hp_bootstrap_nudges < HP_BOOTSTRAP_MAX_NUDGES
            && self
                .last_frame_sent
                .is_some_and(|t| now.saturating_duration_since(t) >= HP_BOOTSTRAP_NUDGE_INTERVAL)
        {
            self.hp_bootstrap_nudges += 1;
            let nudge = (0, 0, 8.min(self.fb_size.0), 8.min(self.fb_size.1));
            self.send_frame(&[nudge], now)?;
        }
        if self.outbound.sent_count != self.last_outbound_count {
            self.last_outbound_count = self.outbound.sent_count;
            self.last_outbound_at = now;
        } else if self.supports_status
            && now.saturating_duration_since(self.last_outbound_at) >= STATUS_HEARTBEAT_INTERVAL
        {
            self.outbound.send(&STATUS_HEARTBEAT);
            self.last_outbound_count = self.outbound.sent_count;
            self.last_outbound_at = now;
        }
        Ok(())
    }

    fn poll_and_maybe_send(&mut self, now: Instant) -> Result<()> {
        if self.media_active {
            return Ok(());
        }
        let changed = blocking(|| self.source.advance());
        if changed {
            self.sync_size();
        }
        if self
            .hp_offer_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.hp_offer_deadline = None;
        }
        if self.deferred_frame && self.hp_offer_deadline.is_none() {
            self.deferred_frame = false;
            self.pending = None;
            self.skipped_standard_frame = false;
            return self.send_frame(&[(0, 0, self.fb_size.0, self.fb_size.1)], now);
        }
        if !changed && !self.skipped_standard_frame {
            return Ok(());
        }
        if !self.can_send_now(now) {
            self.skipped_standard_frame |= changed;
            return Ok(());
        }
        let full = (0, 0, self.fb_size.0, self.fb_size.1);
        let mut rects = if std::mem::take(&mut self.skipped_standard_frame) {
            vec![full]
        } else {
            damage_rects(self.source.damage(), self.fb_size)
        };
        if self.hp_offer_deadline.is_none() && rects == [full] {
            rects = self
                .encoder
                .changed_bounds(self.source.frame())
                .into_iter()
                .collect();
        }
        if !rects.is_empty() {
            self.pending = None;
            self.send_frame(&rects, now)?;
        }
        Ok(())
    }

    fn send_frame(&mut self, rects: &[Rect], now: Instant) -> Result<()> {
        // Defer all Standard updates during HP_OFFER_GRACE: an immediate 600+ KB MVS frame
        // stalls synchronous TCP writes for seconds on slow links under TCP_NOTSENT_LOWAT, and
        // adaptive viewers (e.g. Ferry / app_id=0) remain in Standard RFB mode instead of
        // sending MediaStreamConfiguration if their initial RFB pull succeeds right away.
        if self.hp_offer_deadline.is_some() {
            self.deferred_frame = true;
            return Ok(());
        }
        // With HP active, fb_size follows the applied display mode while the paused source
        // still holds a frame at the old size.
        let f = self.source.frame();
        let (fw, fh) = (f.width, f.height);
        let rects: Vec<Rect> = rects
            .iter()
            .filter(|&&(x, y, _, _)| x < fw && y < fh)
            .map(|&(x, y, w, h)| (x, y, w.min(fw - x), h.min(fh - y)))
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .collect();
        if rects.is_empty() {
            return Ok(());
        }
        let Some(encoding) = self.encoding else {
            if self.supports(ENC_MEDIA_STREAM) {
                return Ok(());
            }
            bail!(
                "client does not support compressed RFB encodings (MVS or Zlib); Raw encoding is disabled"
            );
        };
        let rects = &rects[..];
        let coarse_mvs = self.hp_offered
            && !self.media_active
            && encoding == ENC_MVS
            && self
                .hp_offered_at
                .is_some_and(|t| now.saturating_duration_since(t) < HP_BOOTSTRAP_COARSE_WINDOW);
        // A standard RFB viewer selects SDR on its first real frame. A
        // bootstrap frame while negotiating HP must not reset a retained HDR mode.
        if !self.range_negotiated && !coarse_mvs {
            self.set_media_mode(None);
        }
        let full_upgrade;
        let rects = if !coarse_mvs && self.coarse_baseline {
            self.coarse_baseline = false;
            self.encoder.forget_damage();
            full_upgrade = [(0, 0, fw, fh)];
            &full_upgrade[..]
        } else {
            if coarse_mvs {
                self.coarse_baseline = true;
            }
            rects
        };
        let t0 = Instant::now();
        let msg = self.encoder.update_rects_with_mode(
            self.source.frame(),
            &self.pf,
            encoding,
            rects,
            coarse_mvs,
        )?;
        self.stats.encode += t0.elapsed();
        let mvs_budget = (encoding == ENC_MVS).then(|| self.frame_budget());
        self.outbound.send_frame(&msg, mvs_budget);
        self.start_clipboard();
        self.last_frame_sent = Some(now);
        self.stats.updates += 1;
        self.stats.bytes += msg.len() as u64;
        self.stats.rects += rects.len() as u64;
        let secs = now.saturating_duration_since(self.stats.since).as_secs_f64();
        if secs >= 5.0 {
            let s = &self.stats;
            info!(
                encoding,
                fps = format_args!("{:.1}", s.updates as f64 / secs),
                mbps = format_args!("{:.1}", s.bytes as f64 * 8.0 / secs / 1e6),
                rects_per_update = format_args!("{:.1}", s.rects as f64 / s.updates as f64),
                encode_ms_avg =
                    format_args!("{:.1}", s.encode.as_secs_f64() * 1000.0 / s.updates as f64),
                "RFB stats"
            );
            self.stats = RfbStats::new(now);
        }
        debug!(
            bytes = msg.len(),
            encoding,
            rects = rects.len(),
            first = ?rects.first(),
            "sent FramebufferUpdate"
        );
        Ok(())
    }

    /// Keep media_active set until the viewer answers the replacement offer.
    fn stop_hp_for_display_change(&mut self) {
        if self.media_active
            && !self.hp_restarting
            && let Some(hp) = &self.cfg.hp
        {
            blocking(|| hp.stop(self.id));
            self.hp_restarting = true;
            info!("HP media stopped for display change");
        }
    }

    /// The viewer ends its resize transition on the new stream's first frame.
    fn reoffer_hp(&mut self, now: Instant) {
        if self.media_active {
            self.sync_size();
            self.hp_offer_deadline = None;
            self.hp_offered = false;
            self.offer_media_stream(now);
        }
    }

    fn renegotiate_for_output(&mut self, resize: media::OutputResize, now: Instant) {
        let pixels = resize.pixels;
        info!(from = ?self.fb_size, to = ?pixels, "renegotiating HP for the new output size");
        // Configure will read the compositor's current scale with the negotiated size.
        self.stop_hp_for_display_change();
        self.display_applied = Some(self.display_at(pixels));
        self.reoffer_hp(now);
    }

    /// Describes `pixels` at the current display scale.
    fn display_at(&self, pixels: (u16, u16)) -> AppliedDisplay {
        let scale = self.display_scale;
        let points = |v: u16| (v as f64 / scale).round() as u16;
        AppliedDisplay {
            pixels,
            points: (points(pixels.0), points(pixels.1)),
            scale,
        }
    }

    fn sync_size(&mut self) {
        // The RFB source stops advancing once HP media is active, so its size can predate the
        // viewer's resize; the applied display mode is the real size then.
        let size = if self.media_active {
            match &self.display_applied {
                Some(a) => a.pixels,
                None => return,
            }
        } else {
            self.source.size()
        };
        if size == self.fb_size {
            self.unsupported_size = None;
            if let Some(applied) = self.display_applied
                && applied.pixels == size
            {
                self.display_applied = None;
                self.send_display_info(applied);
            }
            return;
        }
        let send_display_info2 = self.supports(pseudo::ENC_DISPLAY_INFO2)
            && self
                .display_applied
                .is_some_and(|applied| applied.pixels == size);
        if !send_display_info2 && !self.supports(ENC_DESKTOP_SIZE) {
            if self.unsupported_size != Some(size) {
                warn!(
                    ?size,
                    "framebuffer size changed but the client lacks DesktopSize"
                );
                self.unsupported_size = Some(size);
            }
            return;
        }
        self.unsupported_size = None;
        if !send_display_info2 {
            self.outbound.send(&pseudo::desktop_size(size.0, size.1));
            info!(?size, "sent DesktopSize");
        }
        self.input.set_extent(size.0 as u32, size.1 as u32);
        if let Some(applied) = self.display_applied.take()
            && applied.pixels == size
        {
            self.send_display_info(applied);
        }
        self.encoder.forget_damage();
        self.coarse_baseline = false;
        self.hp_bootstrap_full_sent = false;
        self.hp_bootstrap_nudges = 0;
        self.fb_size = size;
        self.pending = Some((0, 0, size.0, size.1));
        if let Some(auto) = &mut self.auto {
            auto.rect = (0, 0, size.0, size.1);
        }
    }

    fn send_display_info(&mut self, d: AppliedDisplay) {
        const DISPLAY_ID: u32 = 1;
        let (w, h) = d.pixels;
        let msg = if self.supports(pseudo::ENC_DISPLAY_INFO2) {
            let entry = DisplayInfo2Entry {
                backing_scale: d.scale,
                scale_factor: 1.0,
                display_id: DISPLAY_ID,
                points: [0, 0, d.points.1 as i16, d.points.0 as i16],
                framebuffer: [0, 0, h as i16, w as i16],
                flags: if self.dynamic_resolution {
                    SCREEN_FLAG_MAIN | SCREEN_FLAG_DYNAMIC_RESOLUTION
                } else {
                    SCREEN_FLAG_MAIN
                },
            };
            let payload = apple::encode_display_info2(
                d.points,
                d.pixels,
                DISPLAY_ID,
                DISPLAY_INFO2_VIRTUAL | DISPLAY_INFO2_ON_CONSOLE,
                &[entry],
            );
            pseudo::single_rect(0, 0, w, h, pseudo::ENC_DISPLAY_INFO2, &payload)
        } else if self.supports(pseudo::ENC_DISPLAY_INFO) {
            let entry = apple::DisplayInfoEntry {
                display_id: DISPLAY_ID,
                pixel_width: w,
                pixel_height: h,
            };
            let payload = apple::encode_display_info(d.points.0, d.points.1, 0, &[entry]);
            pseudo::single_rect(0, 0, w, h, pseudo::ENC_DISPLAY_INFO, &payload)
        } else {
            // Screen Sharing can send msg 29 before its first SetEncodings.
            self.pending_display_info = Some(d);
            return;
        };
        self.pending_display_info = None;
        self.outbound.send(&msg);
        info!(
            pixels = ?d.pixels,
            points = ?d.points,
            scale = d.scale,
            dynamic = self.dynamic_resolution,
            "sent display info"
        );
    }

    fn sync_cursor(&mut self, cursor: &dyn CursorSource) -> Result<()> {
        if let Some(img) = cursor.image()
            && self.cursor_serial != Some(img.serial)
        {
            let msg = if self.supports(ENC_CURSOR_ALPHA) && self.pf.bits_per_pixel == 32 {
                // The viewer can discard cached shapes without notifying us. An ID-only
                // update would then leave the previous shape selected indefinitely.
                let id = self.next_cursor_id;
                self.next_cursor_id = id.checked_add(1).unwrap_or(pseudo::FIRST_CURSOR_ID);
                Some(pseudo::cursor_alpha(img, id, &self.pf, false)?)
            } else if self.supports(pseudo::ENC_RICH_CURSOR) {
                Some(pseudo::rich_cursor(img, &self.pf))
            } else {
                None
            };
            if let Some(msg) = msg {
                self.outbound.send(&msg);
                debug!(serial = img.serial, bytes = msg.len(), "sent cursor image");
                self.cursor_serial = Some(img.serial);
            }
        }
        if let Some(pos) = cursor.position()
            && self.cursor_pos != Some(pos)
            && self.supports(ENC_CURSOR_POSITION)
            && pos.0 < self.fb_size.0
            && pos.1 < self.fb_size.1
        {
            self.outbound.send(&pseudo::cursor_position(pos.0, pos.1));
            self.cursor_pos = Some(pos);
        }
        Ok(())
    }

    fn offer_media_stream(&mut self, now: Instant) {
        if self.cfg.hp.is_none() || self.hp_offered || !self.supports(ENC_MEDIA_STREAM) {
            return;
        }
        if self.cfg.stream_encryption
            && (self.supports(crypt::ENC_ENCRYPTION) || self.outbound.enc.is_some())
            && !self.inbound.is_encrypted()
        {
            let deadline = *self
                .hp_offer_wait_encryption_until
                .get_or_insert(now + ENCRYPTION_OFFER_GRACE);
            if now < deadline {
                if !self.media_active {
                    self.hp_offer_deadline.get_or_insert(now + HP_OFFER_GRACE);
                }
                debug!("deferring media stream ports (1010 type 1) until stream encryption completes");
                return;
            }
            self.hp_offer_wait_encryption_until = None;
        }
        if self.display_applied.is_some() && !self.media_active {
            blocking(|| self.source.advance());
            self.sync_size();
        }
        let ports = self.cfg.hp.as_ref().unwrap().ports();
        self.outbound.send(&media::ports_update(&ports));
        info!(?ports, "sent media stream ports (1010 type 1)");
        self.hp_offered = true;
        self.hp_offered_at = Some(now);
        self.hp_bootstrap_full_sent = false;
        self.hp_bootstrap_nudges = 0;
        if !self.media_active {
            self.hp_offer_deadline = Some(now + HP_OFFER_GRACE);
        }
    }

    fn set_media_mode(&mut self, answer: Option<&media::MediaAnswer>) {
        self.media_active = answer.is_some();
        self.hp_restarting = false;
        self.hp_offer_deadline = None;
        self.deferred_frame = false;
        self.range_negotiated = true;
        if let Some(display) = &self.cfg.display {
            blocking(|| display.set_hdr(self.id, answer.is_some_and(|a| a.hdr)));
        }
    }

    fn resume_standard_frames(&mut self, now: Instant) -> Result<()> {
        // The paused source can still hold the previous, larger display. Refresh it
        // before encoding so the fallback covers the current framebuffer exactly.
        blocking(|| self.source.advance());
        self.sync_size();
        let full = (0, 0, self.fb_size.0, self.fb_size.1);
        self.pending = Some(full);
        self.send_frame(&[full], now)
    }

    fn media_stream_config(&mut self, raw: &[u8], now: Instant) -> Result<()> {
        if !self.hp_restarting {
            self.hp_offer_deadline = None;
            self.deferred_frame = false;
        }
        let Some(hp) = self.cfg.hp.clone() else {
            warn!(
                len = raw.len(),
                "MediaStreamConfiguration without an HP backend"
            );
            return Ok(());
        };
        let reply = match MediaStreamConfig::parse(raw) {
            Ok(config) => {
                info!(
                    version = config.version,
                    flags = config.flags,
                    video2 = config.video2.is_some(),
                    "MediaStreamConfiguration"
                );
                match blocking(|| {
                    hp.configure(
                        self.id,
                        self.local,
                        self.peer,
                        config,
                        self.hdr_requested,
                    )
                }) {
                    Ok(Some(answer)) => {
                        self.set_media_mode(Some(&answer));
                        if let Some(display) = answer.display
                            && (display.pixels != self.fb_size
                                || display.scale != self.display_scale)
                        {
                            self.display_scale = display.scale;
                            self.display_applied = Some(display);
                        }
                        info!("HP media active; pausing RFB framebuffer updates");
                        // The viewer blanks the session if the new size arrives after the answer.
                        self.sync_size();
                        media::answer_update(&answer)
                    }
                    Ok(None) => return Ok(()),
                    Err(e) => {
                        warn!("HP backend failed: {e:#}");
                        let resume = self.media_active;
                        self.set_media_mode(None);
                        self.hp_offered_at = None;
                        self.outbound.send(&media::error_update(2, 0));
                        if !resume {
                            return Ok(());
                        }
                        return self.resume_standard_frames(now);
                    }
                }
            }
            Err(e) => return Err(e.context("parsing MediaStreamConfiguration")),
        };
        self.outbound.send(&reply);
        self.outbound.push_hp_answer_sent();
        self.start_clipboard();
        Ok(())
    }

    fn set_encryption(&mut self, cmd: u16, methods: &[u32]) {
        if !self.cfg.stream_encryption {
            warn!(
                cmd,
                "SetEncryption received but stream encryption is disabled"
            );
            return;
        }
        if cmd != 1 || self.outbound.enc.is_some() {
            return;
        }
        if !methods.contains(&ENCRYPTION_METHOD) {
            warn!(?methods, "client offered no supported encryption method");
            return;
        }
        let (key, iv) = (self.next_encryption_keys)();
        self.stream_key = Some(key);
        self.event_block_mode = None;
        self.outbound
            .send(&crypt::encryption_update(&self.auth_key, &key, &iv));
        self.outbound.enable_encryption(key, iv);
        self.inbound.set_decrypt_keys(key, iv);
        info!("stream encryption on (server to client)");
    }

    fn decrypt_event_block_for_mode(
        &self,
        mode: EventBlockMode,
        mut raw: [u8; 16],
    ) -> Option<[u8; 16]> {
        match mode {
            EventBlockMode::AuthKey => {
                ecb_decrypt(&self.auth_key, &mut raw);
                Some(raw)
            }
            EventBlockMode::StreamKey => {
                ecb_decrypt(&self.stream_key?, &mut raw);
                Some(raw)
            }
            EventBlockMode::Plaintext => Some(raw),
        }
    }

    fn decode_event_block(
        &mut self,
        what: &str,
        flags: u8,
        block: [u8; 16],
        event2_meta: Option<Event2Meta>,
    ) -> Option<EventBlock> {
        let auth_dec = self
            .decrypt_event_block_for_mode(EventBlockMode::AuthKey, block)
            .expect("auth_key always present");
        if !self.inbound.is_encrypted() {
            return match EventBlock::parse(&auth_dec) {
                Ok(ev) => Some(ev),
                Err(e) => {
                    warn!(
                        what,
                        flags = format_args!("{flags:#04x}"),
                        ?event2_meta,
                        "{e}"
                    );
                    None
                }
            };
        }

        if let Some(latched) = self.event_block_mode
            && let Some(dec) = self.decrypt_event_block_for_mode(latched, block)
            && let Ok(ev) = EventBlock::parse(&dec)
        {
            return Some(ev);
        }

        for mode in [
            EventBlockMode::AuthKey,
            EventBlockMode::StreamKey,
            EventBlockMode::Plaintext,
        ] {
            if self.event_block_mode == Some(mode) {
                continue;
            }
            let Some(dec) = self.decrypt_event_block_for_mode(mode, block) else {
                continue;
            };
            let Some(ev) = EventBlock::parse_strict(&dec) else {
                continue;
            };
            self.event_block_mode = Some(mode);
            info!(
                what,
                ?mode,
                flags = format_args!("{flags:#04x}"),
                has_key = ev.key.is_some(),
                has_mouse = ev.mouse.is_some(),
                ?event2_meta,
                "latched EventBlock mode"
            );
            return Some(ev);
        }

        if self.event_block_mode.is_none()
            && let Ok(ev) = EventBlock::parse(&auth_dec)
        {
            return Some(ev);
        }

        let stream_dec = self.decrypt_event_block_for_mode(EventBlockMode::StreamKey, block);
        warn!(
            what,
            stream_encrypted = self.inbound.is_encrypted(),
            latched = ?self.event_block_mode,
            flags = format_args!("{flags:#04x}"),
            ?event2_meta,
            raw = format_args!("{block:02x?}"),
            auth = format_args!("{auth_dec:02x?}"),
            stream = format_args!("{stream_dec:02x?}"),
            "EventBlock decode failed"
        );
        None
    }

    fn apply_encrypted_event(
        &mut self,
        what: &str,
        flags: u8,
        block: [u8; 16],
        event_message2: bool,
        event2_meta: Option<Event2Meta>,
    ) {
        self.input_stats.encrypted += 1;
        let Some(ev) = self.decode_event_block(what, flags, block, event2_meta) else {
            return;
        };
        if let Some((down, keysym)) = ev.key {
            tracing::trace!(
                flags,
                down,
                keysym = format_args!("{keysym:#x}"),
                "{what} key"
            );
            self.input_stats.enc_keys += 1;
        }
        if let Some(mouse) = ev.mouse {
            let (buttons, x, y) = mouse;
            tracing::trace!(flags, buttons, x, y, "{what} pointer");
            record_mouse_stats(&mut self.input_stats, Some(mouse), event_message2);
            self.input_stats.scroll += u64::from(ev.is_wheel());
        }
        let r = input::apply_event_block(
            self.input.as_mut(),
            flags,
            &ev,
            self.keycode_needs_bit1,
        );
        input_result(what, r);
    }
}

/// Runs blocking work (capture, encoder setup) without stalling other tasks on the runtime.
fn blocking<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

/// Clips damage to the framebuffer and falls back to one bounding box when there are many rects.
fn damage_rects(damage: Vec<Rect>, (fw, fh): (u16, u16)) -> Vec<Rect> {
    let clipped: Vec<Rect> = damage
        .into_iter()
        .filter_map(|(x, y, w, h)| {
            let (x1, y1) = (
                (x as u32 + w as u32).min(fw as u32),
                (y as u32 + h as u32).min(fh as u32),
            );
            (x < fw && y < fh && x1 > x as u32 && y1 > y as u32)
                .then(|| (x, y, (x1 - x as u32) as u16, (y1 - y as u32) as u16))
        })
        .collect();
    if clipped.len() <= MAX_RECTS {
        return clipped;
    }
    let x0 = clipped.iter().map(|r| r.0).min().unwrap();
    let y0 = clipped.iter().map(|r| r.1).min().unwrap();
    let x1 = clipped.iter().map(|r| r.0 + r.2).max().unwrap();
    let y1 = clipped.iter().map(|r| r.1 + r.3).max().unwrap();
    vec![(x0, y0, x1 - x0, y1 - y0)]
}

fn clamp((x, y, w, h): Rect, (fw, fh): (u16, u16)) -> Rect {
    let x = x.min(fw);
    let y = y.min(fh);
    let w = w.min(fw - x);
    let h = h.min(fh - y);
    if w == 0 || h == 0 {
        (0, 0, fw, fh)
    } else {
        (x, y, w, h)
    }
}

fn record_mouse_stats(stats: &mut InputStats, mouse: Option<(u8, i16, i16)>, event_message2: bool) {
    if let Some(mouse) = mouse {
        if event_message2 {
            stats.msg23_mouse += 1;
        } else {
            stats.msg16_mouse += 1;
        }
        stats.mouse_button_masks[(mouse.0 & 7) as usize] += 1;
        stats.mouse_raw = Some(mouse);
    }
}

impl Session {
    /// Falls back to RFB framebuffer updates when HP media stopped on its own.
    fn check_media(&mut self, now: Instant) {
        let Some(hp) = &self.cfg.hp else {
            return;
        };
        if !self.media_active {
            return;
        }
        if self.hp_restarting {
            // Housekeeping runs after the offer has been written. Do not charge display
            // reconfiguration or a slow TCP flush against the viewer's response time.
            let deadline = *self.hp_offer_deadline.get_or_insert(now + HP_OFFER_GRACE);
            if now < deadline {
                return;
            }
            warn!(size = ?self.fb_size, "no HP configuration after display change");
        } else if hp.active(self.id) {
            return;
        }
        // Without DesktopSize the viewer can't be told the new size, so a new stream would
        // only be stretched again.
        if let Some(resize) = hp.take_output_resize(self.id)
            && (self.supports(ENC_DESKTOP_SIZE) || self.supports(pseudo::ENC_DISPLAY_INFO2))
        {
            let mismatch = CaptureSizeMismatch {
                negotiated: self.fb_size,
                captured: resize.pixels,
            };
            let repeated =
                resize.first_frame_mismatch && self.last_first_frame_mismatch == Some(mismatch);
            self.last_first_frame_mismatch = resize.first_frame_mismatch.then_some(mismatch);
            if !repeated {
                self.renegotiate_for_output(resize, now);
                return;
            }
            warn!(
                ?mismatch,
                "HP capture size repeatedly differs from the negotiated size"
            );
        }
        warn!("HP media stopped; falling back to Standard mode");
        blocking(|| hp.stop(self.id));
        self.set_media_mode(None);
        self.hp_offered_at = None;
        self.outbound.send(&media::error_update(3, 0));
        if let Err(e) = self.resume_standard_frames(now) {
            warn!("sending Standard fallback frame: {e:#}");
        }
    }
}

impl Session {
    fn log_input_stats(&mut self, now: Instant) {
        let st = &mut self.input_stats;
        let since = *st.since.get_or_insert(now);
        if now.saturating_duration_since(since) < Duration::from_secs(5) {
            return;
        }
        if st.keys + st.pointer + st.scroll + st.touch + st.gesture + st.encrypted > 0 {
            info!(
                keys = st.keys,
                pointer = st.pointer,
                scroll = st.scroll,
                touch = st.touch,
                gesture = st.gesture,
                encrypted = st.encrypted,
                enc_keys = st.enc_keys,
                msg16_mouse = st.msg16_mouse,
                msg23_mouse = st.msg23_mouse,
                mouse_button_masks = ?st.mouse_button_masks,
                mouse_last = ?st.mouse_raw,
                media_active = self.media_active,
                display_scale = self.display_scale,
                "input stats"
            );
        }
        *st = InputStats {
            since: Some(now),
            ..Default::default()
        };
    }
}

/// Teardown on every exit path, including errors and panics in the session task.
impl Drop for Session {
    fn drop(&mut self) {
        input_result("release", self.input.release_all());
        if let Some(hp) = &self.cfg.hp {
            hp.stop(self.id);
        }
        if let Some(display) = &self.cfg.display
            && let Err(e) = display.restore(self.id)
        {
            warn!("restoring output failed: {e:#}");
        }
        debug!(session = self.id, "session torn down");
    }
}

pub(crate) fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        v4 => v4,
    }
}

/// Detects silently dropped viewers (sleep, Wi-Fi loss) within about 30 s.
pub(crate) fn set_keepalive(stream: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(5));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let ka = ka.with_retries(3);
    if let Err(e) = socket2::SockRef::from(stream).set_tcp_keepalive(&ka) {
        warn!("TCP keepalive: {e}");
    }
}

/// Cap unsent bytes in the kernel TCP send queue so Standard-mode `write_all` backpressures
/// promptly without disabling `SO_SNDBUF` autotuning.
#[cfg(target_os = "linux")]
fn set_notsent_lowat(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    const NOTSENT_LOWAT: libc::c_int = 64 * 1024;
    let ret = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&NOTSENT_LOWAT as *const libc::c_int).cast(),
            size_of_val(&NOTSENT_LOWAT) as libc::socklen_t,
        )
    };
    if ret != 0 {
        warn!("TCP_NOTSENT_LOWAT: {}", std::io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "linux"))]
fn set_notsent_lowat(_stream: &TcpStream) {}

fn input_result(what: &str, r: Result<()>) {
    if let Err(e) = r {
        warn!("input {what}: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::StaticPassword;
    use crate::rfb::media::{MediaAnswer, MediaPorts, MediaStreamConfig};
    use crate::rfb::{AuthConfig, DisplayControl, handshake::tests::drive_client};
    use std::sync::Mutex;
    use std::sync::Mutex as StdMutex;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct Log(StdMutex<Vec<String>>);
    impl Log {
        fn push(&self, s: String) {
            self.0.lock().unwrap().push(s);
        }
        fn has(&self, s: &str) -> bool {
            self.0.lock().unwrap().iter().any(|x| x == s)
        }
    }

    struct FakeDisplay(Arc<Log>);
    impl DisplayControl for FakeDisplay {
        fn set_hdr(&self, _: SessionId, enabled: bool) {
            self.0.push(format!("hdr {enabled}"));
        }
        fn session_started(&self, session: SessionId) -> Result<()> {
            self.0.push(format!("start {session}"));
            Ok(())
        }

        fn configure(
            &self,
            session: SessionId,
            _: &apple::DisplayRequest,
        ) -> Result<Option<AppliedDisplay>> {
            self.0.push(format!("configure {session}"));
            Ok(None)
        }
        fn restore(&self, session: SessionId) -> Result<()> {
            self.0.push(format!("restore {session}"));
            Ok(())
        }
    }

    struct FakeHp(Arc<Log>);
    impl media::HpBackend for FakeHp {
        fn ports(&self) -> MediaPorts {
            MediaPorts::default()
        }
        fn configure(
            &self,
            _: SessionId,
            _: SocketAddr,
            _: SocketAddr,
            _: MediaStreamConfig,
            _: bool,
        ) -> Result<Option<MediaAnswer>> {
            Ok(None)
        }
        fn stop(&self, session: SessionId) {
            self.0.push(format!("hp stop {session}"));
        }
    }

    struct FakeInput(Arc<Log>);
    impl InputSink for FakeInput {
        fn key(&mut self, _: bool, _: u32, _: Option<u16>) -> Result<()> {
            Ok(())
        }
        fn pointer(&mut self, x: i32, _: i32, _: u8) -> Result<()> {
            assert!(x != 666, "simulated input backend panic");
            self.0.push(format!("pointer {x}"));
            Ok(())
        }
        fn scroll(&mut self, _: &input::ScrollEvent) -> Result<()> {
            Ok(())
        }
        fn set_extent(&mut self, _: u32, _: u32) {}
        fn set_input_source(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<()> {
            self.0.push("release".into());
            Ok(())
        }
    }

    fn test_config() -> Config {
        Config::new(
            "t",
            64,
            48,
            AuthConfig {
                dh: Some(Arc::new(StaticPassword::new("wes", "pw"))),
                srp: None,
            },
        )
    }

    /// Runs one session on loopback; returns the client positioned after ServerInit.
    async fn start(cfg: Config) -> Result<(TcpStream, tokio::task::JoinHandle<Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            run(stream, Arc::new(cfg), 7).await
        });
        let mut client = TcpStream::connect(addr).await?;
        assert_eq!(drive_client(&mut client, "wes", "pw").await?, 0);
        client.write_all(&[0x81]).await?;
        let mut init = [0u8; 24];
        client.read_exact(&mut init).await?;
        let mut name = vec![0u8; u32::from_be_bytes(init[20..24].try_into().unwrap()) as usize];
        client.read_exact(&mut name).await?;
        Ok((client, server))
    }

    const WAIT: Duration = Duration::from_secs(10);

    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !cond() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn has_seq(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    async fn read_until(
        client: &mut TcpStream,
        what: &str,
        done: impl Fn(&[u8]) -> bool,
    ) -> Vec<u8> {
        let deadline = tokio::time::Instant::now() + WAIT;
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        while !done(&got) {
            match tokio::time::timeout_at(deadline, client.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => got.extend_from_slice(&buf[..n]),
                Ok(r) => panic!("connection ended while waiting for {what}: {r:?}"),
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
        got
    }

    async fn session_with(log: Arc<Log>, after_init: &[u8], until: &str) -> Result<()> {
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(FakeDisplay(log.clone())));
        cfg.hp = Some(Arc::new(FakeHp(log.clone())));
        let input_log = log.clone();
        cfg.session_input = Some(Arc::new(move |id, username, _, _| {
            assert_eq!((id, username), (7, "wes"));
            Ok(Box::new(FakeInput(input_log.clone())) as Box<dyn InputSink>)
        }));
        let (mut client, server) = start(cfg).await?;
        client.write_all(after_init).await?;
        wait_until(until, || log.has(until)).await;
        drop(client);
        match server.await {
            Ok(r) => r,
            Err(e) => Err(anyhow!("session task: {e}")),
        }
    }

    async fn read_msg(client: &mut TcpStream, n: usize) -> Vec<u8> {
        let mut b = vec![0u8; n];
        tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut b))
            .await
            .unwrap()
            .unwrap();
        b
    }

    fn viewer_with_status() -> Vec<u8> {
        let mut vi = vec![0; 66];
        vi[..4].copy_from_slice(&[33, 0, 0, 62]);
        vi[36] = 0x08; // ViewerInfo, MSB-first bit 20
        vi
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_tears_down_live_sessions() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(FakeDisplay(log.clone())));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::rfb::serve_on(listener, Arc::new(cfg), async {
            let _ = stop_rx.await;
        }));
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(drive_client(&mut client, "wes", "pw").await.unwrap(), 0);
        client.write_all(&[0x81]).await.unwrap();
        client.write_all(&viewer_with_status()).await.unwrap();
        client
            .write_all(include_bytes!("../../tests/fixtures/msg29-0.bin"))
            .await
            .unwrap();
        wait_until("configure 1", || log.has("configure 1")).await;
        stop_tx.send(()).unwrap();
        let mut bytes = vec![];
        tokio::time::timeout(WAIT, client.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert!(bytes.ends_with(&[20, 0, 0, 4, 0, 1, 0, 1]));
        drop(client);
        server.await.unwrap().unwrap();
        assert!(log.has("restore 1"), "{:?}", log.0.lock().unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn teardown_on_disconnect() {
        let log = Arc::new(Log::default());
        let mut msgs = include_bytes!("../../tests/fixtures/msg29-0.bin").to_vec();
        msgs.extend_from_slice(&[5, 0, 0, 1, 0, 1]);
        session_with(log.clone(), &msgs, "pointer 1").await.unwrap();
        for e in [
            "start 7",
            "configure 7",
            "pointer 1",
            "release",
            "hp stop 7",
            "restore 7",
        ] {
            assert!(log.has(e), "missing {e:?} in {:?}", log.0.lock().unwrap());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_cursor_source_before_auth() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.session_input = Some(Arc::new(|_, _, _, _| panic!("input before authentication")));
        cfg.display = Some(Arc::new(FakeDisplay(log.clone())));
        let cursor_log = log.clone();
        cfg.cursor_source = Arc::new(move || {
            cursor_log.push("cursor".into());
            Box::new(crate::source::TestCursor::default())
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            run(stream, Arc::new(cfg), 7).await
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(drive_client(&mut client, "wes", "nope").await.unwrap(), 1);
        assert!(server.await.unwrap().is_err());
        assert!(!log.has("cursor"));
        assert!(!log.has("start 7"));
        assert!(!log.has("restore 7"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn display_lifecycle_without_a_resize_request() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(FakeDisplay(log.clone())));
        let (client, server) = start(cfg).await.unwrap();
        wait_until("display start", || log.has("start 7")).await;
        drop(client);
        server.await.unwrap().unwrap();
        assert_eq!(*log.0.lock().unwrap(), ["start 7", "restore 7"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_display_start_still_runs_teardown() {
        struct FailedDisplay(Arc<Log>);
        impl DisplayControl for FailedDisplay {
            fn session_started(&self, _: SessionId) -> Result<()> {
                self.0.push("start".into());
                anyhow::bail!("simulated partial display failure");
            }
            fn configure(
                &self,
                _: SessionId,
                _: &apple::DisplayRequest,
            ) -> Result<Option<AppliedDisplay>> {
                unreachable!()
            }
            fn restore(&self, _: SessionId) -> Result<()> {
                self.0.push("restore".into());
                Ok(())
            }
        }
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(FailedDisplay(log.clone())));
        let (client, server) = start(cfg).await.unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("partial display failure"));
        assert_eq!(*log.0.lock().unwrap(), ["start", "restore"]);
        drop(client);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn teardown_on_panic() {
        let log = Arc::new(Log::default());
        let mut msgs = include_bytes!("../../tests/fixtures/msg29-0.bin").to_vec();
        msgs.extend_from_slice(&[5, 0, 0x02, 0x9a, 0, 1]);
        let r = session_with(log.clone(), &msgs, "release").await;
        assert!(r.unwrap_err().to_string().contains("panic"));
        for e in [
            "start 7",
            "configure 7",
            "release",
            "hp stop 7",
            "restore 7",
        ] {
            assert!(log.has(e), "missing {e:?} in {:?}", log.0.lock().unwrap());
        }
    }

    /// Issue #72: a refused or failed resize still answers msg 29 with the current geometry.
    #[tokio::test(flavor = "multi_thread")]
    async fn msg29_without_resize_still_sends_display_info() {
        struct BrokenDisplay;
        impl DisplayControl for BrokenDisplay {
            fn configure(
                &self,
                _: SessionId,
                _: &apple::DisplayRequest,
            ) -> Result<Option<AppliedDisplay>> {
                anyhow::bail!("simulated resize failure")
            }
            fn restore(&self, _: SessionId) -> Result<()> {
                Ok(())
            }
        }
        let refused: Arc<dyn DisplayControl> = Arc::new(FakeDisplay(Arc::default()));
        for display in [refused, Arc::new(BrokenDisplay)] {
            let mut cfg = test_config();
            cfg.display = Some(display);
            let (mut client, server) = start(cfg).await.unwrap();
            let mut msgs = vec![2, 0, 0, 1];
            msgs.extend_from_slice(&pseudo::ENC_DISPLAY_INFO.to_be_bytes());
            msgs.extend_from_slice(include_bytes!("../../tests/fixtures/msg29-0.bin"));
            client.write_all(&msgs).await.unwrap();
            let payload = apple::encode_display_info(
                64,
                48,
                0,
                &[apple::DisplayInfoEntry {
                    display_id: 1,
                    pixel_width: 64,
                    pixel_height: 48,
                }],
            );
            let info = pseudo::single_rect(0, 0, 64, 48, pseudo::ENC_DISPLAY_INFO, &payload);
            read_until(&mut client, "display info", |got| has_seq(got, &info)).await;
            drop(client);
            server.await.unwrap().unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn msg29_before_encodings_defers_display_info() {
        let (mut client, server) = start(test_config()).await.unwrap();
        client
            .write_all(include_bytes!("../../tests/fixtures/msg29-0.bin"))
            .await
            .unwrap();
        let mut encodings = vec![2, 0, 0, 1];
        encodings.extend_from_slice(&pseudo::ENC_DISPLAY_INFO.to_be_bytes());
        client.write_all(&encodings).await.unwrap();
        let payload = apple::encode_display_info(
            64,
            48,
            0,
            &[apple::DisplayInfoEntry {
                display_id: 1,
                pixel_width: 64,
                pixel_height: 48,
            }],
        );
        let expected = pseudo::single_rect(0, 0, 64, 48, pseudo::ENC_DISPLAY_INFO, &payload);
        read_until(&mut client, "deferred display info", |got| {
            has_seq(got, &expected)
        })
        .await;
        drop(client);
        server.await.unwrap().unwrap();
    }

    struct ResizingDisplay;
    impl DisplayControl for ResizingDisplay {
        fn configure(
            &self,
            _: SessionId,
            _: &apple::DisplayRequest,
        ) -> Result<Option<AppliedDisplay>> {
            Ok(Some(AppliedDisplay {
                pixels: (80, 48),
                points: (40, 24),
                scale: 2.0,
            }))
        }
        fn restore(&self, _: SessionId) -> Result<()> {
            Ok(())
        }
    }

    /// Running between `configure` and `stop`; `configure` fails while the third field is set.
    struct ActiveHp(
        Arc<Log>,
        std::sync::atomic::AtomicBool,
        std::sync::atomic::AtomicBool,
    );
    impl ActiveHp {
        fn new(log: Arc<Log>) -> Self {
            Self(log, Default::default(), Default::default())
        }
    }
    impl media::HpBackend for ActiveHp {
        fn ports(&self) -> MediaPorts {
            self.0.push("ports".into());
            MediaPorts::default()
        }
        fn configure(
            &self,
            _: SessionId,
            _: SocketAddr,
            _: SocketAddr,
            _: MediaStreamConfig,
            _: bool,
        ) -> Result<Option<MediaAnswer>> {
            if self.2.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(anyhow!("configure failed"));
            }
            self.1.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(Some(MediaAnswer {
                hdr: true,
                display: None,
                flags: 0,
                audio: Vec::new(),
                video1: Vec::new(),
                video2: Vec::new(),
            }))
        }
        fn stop(&self, _: SessionId) {
            self.1.store(false, std::sync::atomic::Ordering::Relaxed);
            self.0.push("hp stop".into());
        }
        fn active(&self, _: SessionId) -> bool {
            self.1.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    /// The display grows to 80x48 after HP starts, while the paused RFB source still holds a
    /// 64x48 frame; a full update request must not read past it.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_update_after_hp_resize() {
        use crate::rfb::media::{KEY_LEN, StreamOffer};
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(ResizingDisplay));
        cfg.hp = Some(Arc::new(ActiveHp::new(Arc::new(Log::default()))));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 2];
        msgs.extend_from_slice(&ENC_ZLIB.to_be_bytes());
        msgs.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
        msgs.extend_from_slice(include_bytes!("../../tests/fixtures/msg29-0.bin"));
        let offer = |seed| StreamOffer {
            key_viewer_to_server: [seed; KEY_LEN],
            key_server_to_viewer: [seed; KEY_LEN],
            offer: vec![seed; 40],
        };
        let config = MediaStreamConfig {
            version: 3,
            flags: 0b101,
            v3: 0,
            v4: 0,
            session_id: [0; 16],
            audio: offer(1),
            video1: offer(2),
            video2: None,
        };
        msgs.extend_from_slice(&config.encode());
        client.write_all(&msgs).await.unwrap();
        let size = pseudo::desktop_size(80, 48);
        read_until(&mut client, "DesktopSize", |got| has_seq(got, &size)).await;
        client
            .write_all(&[3, 0, 0, 0, 0, 0, 0, 80, 0, 48])
            .await
            .unwrap();
        let zlib = [0, 0, 0, 0, 0, 64, 0, 48, 0, 0, 0, 6];
        read_until(&mut client, "full update", |got| has_seq(got, &zlib)).await;
        drop(client);
        if let Err(e) = server.await.unwrap() {
            assert!(!format!("{e:#}").contains("panic"), "{e:#}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn display_info2_resize_omits_desktop_size() {
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(ResizingDisplay));
        cfg.hp = Some(Arc::new(ActiveHp::new(Arc::new(Log::default()))));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 3];
        for e in [
            ENC_MEDIA_STREAM,
            ENC_DESKTOP_SIZE,
            pseudo::ENC_DISPLAY_INFO2,
        ] {
            msgs.extend_from_slice(&e.to_be_bytes());
        }
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        let answer = media::answer_update(&MediaAnswer::default());
        read_until(&mut client, "initial answer", |got| has_seq(got, &answer)).await;

        client
            .write_all(include_bytes!("../../tests/fixtures/msg29-0.bin"))
            .await
            .unwrap();
        let ports = media::ports_update(&MediaPorts::default());
        let got = read_until(&mut client, "reoffer ports", |got| has_seq(got, &ports)).await;
        let desktop_size = pseudo::desktop_size(80, 48);
        assert!(
            !has_seq(&got, &desktop_size),
            "DesktopSize (-223) must not be sent alongside DisplayInfo2 (1105)"
        );
        let info2_header = [0, 0, 0, 1, 0, 0, 0, 0, 0, 80, 0, 48, 0, 0, 4, 81];
        assert!(
            has_seq(&got, &info2_header),
            "expected DisplayInfo2 (1105) rect for 80x48"
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    fn media_config() -> MediaStreamConfig {
        use crate::rfb::media::{KEY_LEN, StreamOffer};
        let offer = |seed| StreamOffer {
            key_viewer_to_server: [seed; KEY_LEN],
            key_server_to_viewer: [seed; KEY_LEN],
            offer: vec![seed; 40],
        };
        MediaStreamConfig {
            version: 3,
            flags: 0b101,
            v3: 0,
            v4: 0,
            session_id: [0; 16],
            audio: offer(1),
            video1: offer(2),
            video2: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn successful_media_answer_activates_backend() {
        struct DeferredHp(Arc<Log>);
        impl media::HpBackend for DeferredHp {
            fn ports(&self) -> MediaPorts {
                MediaPorts::default()
            }
            fn configure(
                &self,
                _: SessionId,
                _: SocketAddr,
                _: SocketAddr,
                _: MediaStreamConfig,
                _: bool,
            ) -> Result<Option<MediaAnswer>> {
                self.0.push("prepared".into());
                Ok(Some(MediaAnswer::default()))
            }
            fn answer_sent(&self, _: SessionId) {
                self.0.push("activated".into());
            }
        }
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(DeferredHp(log.clone())));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 1];
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        let answer = media::answer_update(&MediaAnswer::default());
        read_until(&mut client, "media answer", |got| has_seq(got, &answer)).await;
        wait_until("audio activation", || log.has("activated")).await;
        assert_eq!(*log.0.lock().unwrap(), ["prepared", "activated"]);
        drop(client);
        let _ = server.await.unwrap();
    }

    struct ResizedHp {
        log: Arc<Log>,
        resize_reported: std::sync::atomic::AtomicBool,
    }
    impl media::HpBackend for ResizedHp {
        fn ports(&self) -> MediaPorts {
            self.log.push("ports".into());
            MediaPorts::default()
        }
        fn configure(
            &self,
            _: SessionId,
            _: SocketAddr,
            _: SocketAddr,
            _: MediaStreamConfig,
            _: bool,
        ) -> Result<Option<MediaAnswer>> {
            Ok(Some(MediaAnswer::default()))
        }
        fn active(&self, _: SessionId) -> bool {
            false
        }
        fn take_output_resize(&self, _: SessionId) -> Option<media::OutputResize> {
            let first = !self
                .resize_reported
                .swap(true, std::sync::atomic::Ordering::Relaxed);
            first.then_some(media::OutputResize {
                pixels: (80, 48),
                first_frame_mismatch: false,
            })
        }
        fn stop(&self, _: SessionId) {
            self.log.push("hp stop".into());
        }
    }

    async fn resized_session(
        encodings: &[i32],
    ) -> (Arc<Log>, TcpStream, tokio::task::JoinHandle<Result<()>>) {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(ResizedHp {
            log: log.clone(),
            resize_reported: Default::default(),
        }));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, encodings.len() as u8];
        for e in encodings {
            msgs.extend_from_slice(&e.to_be_bytes());
        }
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        (log, client, server)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_resize_renegotiates_hp() {
        let (log, mut client, server) =
            resized_session(&[ENC_MEDIA_STREAM, ENC_DESKTOP_SIZE]).await;
        let size = pseudo::desktop_size(80, 48);
        let got = read_until(&mut client, "DesktopSize", |got| has_seq(got, &size)).await;
        assert!(
            !has_seq(&got, &media::error_update(3, 0)),
            "fell back to Standard"
        );
        wait_until("renegotiation", || log.0.lock().unwrap().len() >= 3).await;
        assert_eq!(*log.0.lock().unwrap(), ["ports", "hp stop", "ports"]);
        drop(client);
        let _ = server.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_resize_without_desktop_size_falls_back_once() {
        let (log, mut client, server) = resized_session(&[ENC_MEDIA_STREAM]).await;
        let err = media::error_update(3, 0);
        read_until(&mut client, "Standard fallback", |got| has_seq(got, &err)).await;
        read_for(&mut client, Duration::from_millis(300)).await;
        assert_eq!(*log.0.lock().unwrap(), ["ports", "hp stop"]);
        drop(client);
        let _ = server.await.unwrap();
    }

    struct NegotiatingHp {
        log: Arc<Log>,
        configurations: std::sync::atomic::AtomicUsize,
        persistent_mismatch: bool,
    }

    impl media::HpBackend for NegotiatingHp {
        fn ports(&self) -> MediaPorts {
            self.log.push("ports".into());
            MediaPorts::default()
        }

        fn configure(
            &self,
            _: SessionId,
            _: SocketAddr,
            _: SocketAddr,
            _: MediaStreamConfig,
            _: bool,
        ) -> Result<Option<MediaAnswer>> {
            let n = self
                .configurations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pixels = if n == 0 || self.persistent_mismatch {
                (64, 48)
            } else {
                (96, 64)
            };
            Ok(Some(MediaAnswer {
                display: Some(AppliedDisplay {
                    pixels,
                    points: (pixels.0 / 2, pixels.1 / 2),
                    scale: 2.0,
                }),
                ..Default::default()
            }))
        }

        fn active(&self, _: SessionId) -> bool {
            !self.persistent_mismatch
                && self
                    .configurations
                    .load(std::sync::atomic::Ordering::Relaxed)
                    >= 2
        }

        fn take_output_resize(&self, _: SessionId) -> Option<media::OutputResize> {
            Some(media::OutputResize {
                pixels: (80, 48),
                first_frame_mismatch: self.persistent_mismatch,
            })
        }
    }

    struct ExtentInput(Arc<Mutex<(u32, u32)>>);
    impl InputSink for ExtentInput {
        fn key(&mut self, _: bool, _: u32, _: Option<u16>) -> Result<()> {
            Ok(())
        }
        fn pointer(&mut self, _: i32, _: i32, _: u8) -> Result<()> {
            Ok(())
        }
        fn scroll(&mut self, _: &input::ScrollEvent) -> Result<()> {
            Ok(())
        }
        fn set_extent(&mut self, width: u32, height: u32) {
            *self.0.lock().unwrap() = (width, height);
        }
        fn set_input_source(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn second_output_resize_is_sent_before_the_negotiated_answer() {
        let log = Arc::new(Log::default());
        let extent = Arc::new(Mutex::new((64, 48)));
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(NegotiatingHp {
            log: log.clone(),
            configurations: Default::default(),
            persistent_mismatch: false,
        }));
        let input_extent = extent.clone();
        cfg.input = Some(Arc::new(move |_, _| {
            Ok(Box::new(ExtentInput(input_extent.clone())))
        }));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 3];
        for e in [ENC_MEDIA_STREAM, ENC_DESKTOP_SIZE, pseudo::ENC_DISPLAY_INFO] {
            msgs.extend_from_slice(&e.to_be_bytes());
        }
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        let first_size = pseudo::desktop_size(80, 48);
        read_until(&mut client, "first resize", |got| has_seq(got, &first_size)).await;
        wait_until("reoffer", || log.0.lock().unwrap().len() == 2).await;

        client.write_all(&media_config().encode()).await.unwrap();
        let answer = media::answer_update(&MediaAnswer::default());
        let got = read_until(&mut client, "second answer", |got| has_seq(got, &answer)).await;
        let size = pseudo::desktop_size(96, 64);
        let payload = apple::encode_display_info(
            48,
            32,
            0,
            &[apple::DisplayInfoEntry {
                display_id: 1,
                pixel_width: 96,
                pixel_height: 64,
            }],
        );
        let info = pseudo::single_rect(0, 0, 96, 64, pseudo::ENC_DISPLAY_INFO, &payload);
        let pos = |bytes: &[u8]| got.windows(bytes.len()).position(|w| w == bytes).unwrap();
        assert!(pos(&size) < pos(&info));
        assert!(pos(&info) < pos(&answer));
        assert_eq!(*extent.lock().unwrap(), (96, 64));

        client.write_all(&media_config().encode()).await.unwrap();
        let got = read_until(&mut client, "unchanged answer", |got| has_seq(got, &answer)).await;
        assert!(!has_seq(&got, &size));
        assert!(!has_seq(&got, &info));
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_first_frame_size_mismatch_falls_back_instead_of_reoffering() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(NegotiatingHp {
            log: log.clone(),
            configurations: Default::default(),
            persistent_mismatch: true,
        }));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 3];
        for e in [ENC_ZLIB, ENC_MEDIA_STREAM, ENC_DESKTOP_SIZE] {
            msgs.extend_from_slice(&e.to_be_bytes());
        }
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        let first_size = pseudo::desktop_size(80, 48);
        read_until(&mut client, "first resize", |got| has_seq(got, &first_size)).await;
        wait_until("reoffer", || log.0.lock().unwrap().len() == 2).await;
        client.write_all(&media_config().encode()).await.unwrap();
        let err = media::error_update(3, 0);
        let mut got = read_until(&mut client, "Standard fallback", |got| has_seq(got, &err)).await;
        got.extend(read_for(&mut client, Duration::from_millis(100)).await);
        assert_eq!(log.0.lock().unwrap().len(), 2, "offered HP again");
        assert_eq!(got.windows(err.len()).filter(|w| *w == err).count(), 1);
        assert!(
            has_seq(&got, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 64, 0, 48, 0, 0, 0, 6]),
            "no Standard framebuffer update"
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    /// A msg 29 during HP stops the media and offers a new stream (1010 type 1), as Apple's
    /// host does; the viewer only ends its resize transition on a new stream.
    #[tokio::test(flavor = "multi_thread")]
    async fn resize_during_hp_renegotiates() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(ResizingDisplay));
        cfg.hp = Some(Arc::new(ActiveHp::new(log.clone())));
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 2];
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        msgs.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
        msgs.extend_from_slice(include_bytes!("../../tests/fixtures/msg29-0.bin"));
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        wait_until("first offer", || log.has("ports")).await;
        assert!(!log.has("hp stop"), "{:?}", log.0.lock().unwrap());
        client
            .write_all(include_bytes!("../../tests/fixtures/msg29-0.bin"))
            .await
            .unwrap();
        wait_until("renegotiation", || log.0.lock().unwrap().len() >= 3).await;
        let events = log.0.lock().unwrap().clone();
        assert_eq!(events, ["ports", "hp stop", "ports"]);
        // The deliberate stop must not look like a media failure (1010 type 3 to the viewer).
        let got = read_for(&mut client, Duration::from_millis(100)).await;
        let err = media::error_update(3, 0);
        assert!(!has_seq(&got, &err), "sent a media error");
        drop(client);
        let _ = server.await.unwrap();
    }

    async fn read_for(client: &mut TcpStream, wait: Duration) -> Vec<u8> {
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(Ok(n)) = tokio::time::timeout(wait, client.read(&mut buf)).await {
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        got
    }

    /// A failed renegotiation after a resize falls back to Standard framebuffer updates.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_hp_renegotiation_resumes_updates() {
        let log = Arc::new(Log::default());
        let hp = Arc::new(ActiveHp::new(log.clone()));
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(ResizingDisplay));
        cfg.hp = Some(hp.clone());
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 3];
        msgs.extend_from_slice(&ENC_ZLIB.to_be_bytes());
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        msgs.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        wait_until("HP start", || {
            hp.1.load(std::sync::atomic::Ordering::Relaxed)
        })
        .await;
        client
            .write_all(include_bytes!("../../tests/fixtures/msg29-0.bin"))
            .await
            .unwrap();
        wait_until("renegotiation", || log.0.lock().unwrap().len() >= 3).await;
        hp.2.store(true, std::sync::atomic::Ordering::Relaxed);
        client.write_all(&media_config().encode()).await.unwrap();
        let err = media::error_update(2, 0);
        let zlib = [0, 0, 0, 0, 0, 64, 0, 48, 0, 0, 0, 6];
        read_until(&mut client, "Standard update after media error", |got| {
            got.windows(err.len())
                .position(|w| w == err)
                .is_some_and(|at| has_seq(&got[at..], &zlib))
        })
        .await;
        drop(client);
        let _ = server.await.unwrap();
    }

    /// Falling back to Standard stops what is left of the HP backend, such as audio.
    #[tokio::test(flavor = "multi_thread")]
    async fn hp_fallback_stops_backend() {
        let log = Arc::new(Log::default());
        let hp = Arc::new(ActiveHp::new(log.clone()));
        let mut cfg = test_config();
        cfg.display = Some(Arc::new(FakeDisplay(log.clone())));
        cfg.hp = Some(hp.clone());
        let (mut client, server) = start(cfg).await.unwrap();
        let mut msgs = vec![2, 0, 0, 1];
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        msgs.extend_from_slice(&media_config().encode());
        client.write_all(&msgs).await.unwrap();
        wait_until("HP start", || {
            hp.1.load(std::sync::atomic::Ordering::Relaxed)
        })
        .await;
        hp.1.store(false, std::sync::atomic::Ordering::Relaxed);
        let err = media::error_update(3, 0);
        read_until(&mut client, "fallback", |got| has_seq(got, &err)).await;
        wait_until("hp stop", || log.has("hp stop")).await;
        assert!(log.has("hdr true") && log.has("hdr false"));
        drop(client);
        let _ = server.await.unwrap();
    }

    #[test]
    fn damage_is_clipped_and_merged() {
        assert_eq!(
            damage_rects(
                vec![(5, 5, 10, 10), (95, 0, 10, 1), (200, 0, 1, 1)],
                (100, 50)
            ),
            [(5, 5, 10, 10), (95, 0, 5, 1)]
        );
        let many: Vec<Rect> = (0..100).map(|i| (i, i % 40, 1, 1)).collect();
        assert_eq!(damage_rects(many, (100, 50)), [(0, 0, 100, 40)]);
    }

    struct NotifyHandle {
        latest: Arc<StdMutex<(u64, u32)>>,
        tx: tokio::sync::watch::Sender<u64>,
    }

    impl NotifyHandle {
        fn new(width: u16, height: u16) -> (Self, crate::source::FrameSourceFactory) {
            let latest = Arc::new(StdMutex::new((0u64, 0u32)));
            let (tx, _rx) = tokio::sync::watch::channel(0u64);
            let h = Self {
                latest: latest.clone(),
                tx: tx.clone(),
            };
            let factory: crate::source::FrameSourceFactory = Arc::new(move || {
                let (seq, pixel) = *latest.lock().unwrap();
                Ok(Box::new(NotifySource {
                    width,
                    height,
                    seq,
                    latest: latest.clone(),
                    tx: tx.clone(),
                    frame: crate::source::Frame {
                        width,
                        height,
                        pixels: vec![pixel; width as usize * height as usize],
                    },
                }))
            });
            (h, factory)
        }

        fn publish(&self, pixel: u32) {
            let mut g = self.latest.lock().unwrap();
            g.0 += 1;
            g.1 = pixel;
            let seq = g.0;
            drop(g);
            self.tx.send_replace(seq);
        }
    }

    struct NotifySource {
        width: u16,
        height: u16,
        seq: u64,
        latest: Arc<StdMutex<(u64, u32)>>,
        tx: tokio::sync::watch::Sender<u64>,
        frame: crate::source::Frame,
    }

    impl crate::source::FrameSource for NotifySource {
        fn size(&self) -> (u16, u16) {
            (self.width, self.height)
        }
        fn advance(&mut self) -> bool {
            let (seq, pixel) = *self.latest.lock().unwrap();
            if seq == self.seq {
                return false;
            }
            self.seq = seq;
            self.frame.pixels.fill(pixel);
            true
        }
        fn frame(&self) -> &crate::source::Frame {
            &self.frame
        }
        fn frame_updates(&self) -> Option<crate::source::FrameUpdates> {
            Some(self.tx.subscribe())
        }
    }

    fn auto_msg(flags: u16, interval_ms: u32, w: u16, h: u16) -> Vec<u8> {
        let mut msg = vec![9, 0];
        msg.extend_from_slice(&flags.to_be_bytes());
        msg.extend_from_slice(&interval_ms.to_be_bytes());
        for v in [0u16, 0, w, h] {
            msg.extend_from_slice(&v.to_be_bytes());
        }
        msg
    }

    fn set_zlib_encoding_msg() -> Vec<u8> {
        let mut msg = vec![2, 0, 0, 1];
        msg.extend_from_slice(&ENC_ZLIB.to_be_bytes());
        msg
    }

    async fn read_zlib_fbu(
        client: &mut TcpStream,
        decomp: &mut flate2::Decompress,
        w: u16,
        h: u16,
    ) -> Vec<u8> {
        let hdr = read_msg(client, 16).await;
        assert_eq!(hdr[0], 0, "expected FramebufferUpdate header, got {hdr:?}");
        assert_eq!(
            i32::from_be_bytes(hdr[12..16].try_into().unwrap()),
            ENC_ZLIB
        );
        let rw = u16::from_be_bytes([hdr[8], hdr[9]]) as usize;
        let rh = u16::from_be_bytes([hdr[10], hdr[11]]) as usize;
        assert!(rw <= w as usize && rh <= h as usize);
        let len = u32::from_be_bytes(read_msg(client, 4).await.try_into().unwrap()) as usize;
        let compressed = read_msg(client, len).await;
        let mut out = vec![0u8; rw * rh * 4];
        let before = decomp.total_out();
        decomp
            .decompress(&compressed, &mut out, flate2::FlushDecompress::Sync)
            .unwrap();
        out.truncate((decomp.total_out() - before) as usize);
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pull_requests_deliver_immediately_on_frame_notify() {
        let (handle, factory) = NotifyHandle::new(16, 16);
        let mut cfg = test_config();
        cfg.width = 16;
        cfg.height = 16;
        cfg.frame_source = factory;
        let (mut client, server) = start(cfg).await.unwrap();
        client.write_all(&set_zlib_encoding_msg()).await.unwrap();
        let mut decomp = flate2::Decompress::new(true);

        let t0 = std::time::Instant::now();
        for i in 1..=5u32 {
            client
                .write_all(&[3, 1, 0, 0, 0, 0, 0, 16, 0, 16])
                .await
                .unwrap();
            handle.publish(i);
            let pixels = read_zlib_fbu(&mut client, &mut decomp, 16, 16).await;
            assert_eq!(&pixels[..4], &(i.to_le_bytes()));
        }
        assert!(
            t0.elapsed() < Duration::from_millis(120),
            "5 notified pull frames took {:?}",
            t0.elapsed()
        );
        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_update_respects_zero_paced_and_disabled_intervals() {
        let (handle, factory) = NotifyHandle::new(16, 16);
        let mut cfg = test_config();
        cfg.width = 16;
        cfg.height = 16;
        cfg.frame_source = factory;
        let (mut client, server) = start(cfg).await.unwrap();
        client.write_all(&set_zlib_encoding_msg()).await.unwrap();
        let mut decomp = flate2::Decompress::new(true);

        // interval = 0 pushes immediately on each publish.
        client.write_all(&auto_msg(0, 0, 16, 16)).await.unwrap();
        let t0 = std::time::Instant::now();
        for i in 1..=4u32 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            handle.publish(i);
            let pixels = read_zlib_fbu(&mut client, &mut decomp, 16, 16).await;
            assert_eq!(&pixels[..4], &(i.to_le_bytes()));
        }
        assert!(t0.elapsed() < Duration::from_millis(100));

        // interval = 80 ms paces bursts and coalesces intermediate publishes.
        client.write_all(&auto_msg(0, 80, 16, 16)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(90)).await;
        handle.publish(10);
        let first_at = std::time::Instant::now();
        let p1 = read_zlib_fbu(&mut client, &mut decomp, 16, 16).await;
        assert_eq!(&p1[..4], &10u32.to_le_bytes());
        for i in 11..=14u32 {
            tokio::time::sleep(Duration::from_millis(8)).await;
            handle.publish(i);
        }
        let p2 = read_zlib_fbu(&mut client, &mut decomp, 16, 16).await;
        let spacing = first_at.elapsed();
        assert_eq!(&p2[..4], &14u32.to_le_bytes());
        assert!(spacing >= Duration::from_millis(60), "spacing={spacing:?}");

        // interval = u32::MAX disables auto updates.
        client
            .write_all(&auto_msg(0, u32::MAX, 16, 16))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle.publish(20);
        assert!(read_for(&mut client, Duration::from_millis(80)).await.is_empty());

        drop(client);
        server.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auto_update_flags_disable_updates() {
        let (handle, factory) = NotifyHandle::new(16, 16);
        let mut cfg = test_config();
        cfg.width = 16;
        cfg.height = 16;
        cfg.frame_source = factory;
        let (mut client, server) = start(cfg).await.unwrap();
        client.write_all(&set_zlib_encoding_msg()).await.unwrap();
        let mut decomp = flate2::Decompress::new(true);

        // noVNC-ARD flags=1 enables, flags=0 disables.
        client.write_all(&auto_msg(1, 5000, 16, 16)).await.unwrap();
        handle.publish(1);
        let _ = read_zlib_fbu(&mut client, &mut decomp, 16, 16).await;

        client.write_all(&auto_msg(0, 0, 16, 16)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle.publish(2);
        assert!(read_for(&mut client, Duration::from_millis(80)).await.is_empty());

        drop(client);
        server.await.unwrap().unwrap();
    }

    struct StaticSource {
        frame: crate::source::Frame,
        dirty: bool,
    }

    impl StaticSource {
        fn new(w: u16, h: u16, pixel: u32) -> Self {
            Self {
                frame: crate::source::Frame {
                    width: w,
                    height: h,
                    pixels: vec![pixel; w as usize * h as usize],
                },
                dirty: true,
            }
        }
    }

    impl FrameSource for StaticSource {
        fn size(&self) -> (u16, u16) {
            (self.frame.width, self.frame.height)
        }
        fn advance(&mut self) -> bool {
            std::mem::take(&mut self.dirty)
        }
        fn frame(&self) -> &crate::source::Frame {
            &self.frame
        }
    }

    #[derive(Default)]
    struct StaticCursor {
        image: Option<crate::source::CursorImage>,
        position: Option<(u16, u16)>,
    }

    impl CursorSource for StaticCursor {
        fn image(&self) -> Option<&crate::source::CursorImage> {
            self.image.as_ref()
        }
        fn position(&self) -> Option<(u16, u16)> {
            self.position
        }
    }

    #[derive(Default)]
    struct RecordingInput {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl InputSink for RecordingInput {
        fn key(&mut self, down: bool, keysym: u32, keycode: Option<u16>) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("key:{down}:{keysym:#x}:{keycode:?}"));
            Ok(())
        }
        fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("ptr:{x}:{y}:{buttons}"));
            Ok(())
        }
        fn scroll(&mut self, ev: &input::ScrollEvent) -> Result<()> {
            self.events
                .lock()
                .unwrap()
                .push(format!("scroll:{}:{}", ev.x, ev.y));
            Ok(())
        }
        fn set_extent(&mut self, _: u32, _: u32) {}
        fn set_input_source(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<()> {
            self.events.lock().unwrap().push("release".into());
            Ok(())
        }
    }

    fn fixed_keys() -> ([u8; 16], [u8; 16]) {
        ([0x41; 16], [0x52; 16])
    }

    fn make_sans_io_session(
        cfg: Config,
        now: Instant,
    ) -> (Session, Arc<Mutex<Vec<String>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let addr: SocketAddr = "127.0.0.1:5900".parse().unwrap();
        let source = Box::new(StaticSource::new(16, 16, 0x0011_2233));
        let input = Box::new(RecordingInput {
            events: events.clone(),
        });
        let mut s = Session::new(
            1,
            Arc::new(cfg),
            addr,
            addr,
            [0x77; 16],
            source,
            input,
            (16, 16),
            now,
        );
        s.next_encryption_keys = fixed_keys;
        (s, events)
    }

    struct GuestClipboard(VecDeque<ServerClipboardEvent>);

    impl ClipboardSession for GuestClipboard {
        fn poll_event(&mut self) -> Option<ServerClipboardEvent> {
            self.0.pop_front()
        }

        fn wait_ready(&mut self) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            unreachable!("sans-IO tests drain events directly")
        }

        fn set_viewer_promises(&mut self, _: Vec<&'static str>) {}
        fn set_viewer_data(&mut self, _: ClipContent) {}

        fn request_server_data(&mut self, opaque: Option<u32>, _: &[&'static str]) {
            self.0.push_back(ServerClipboardEvent::Reply {
                opaque,
                content: ClipContent::text("guest"),
            });
        }
    }

    fn offer_guest_text(s: &mut Session) {
        s.clipboard = Some(Box::new(GuestClipboard(VecDeque::from([
            ServerClipboardEvent::Updated {
                offered_mimes: vec![clip_mime::TEXT],
            },
        ]))));
        s.drain_clipboard_events();
    }

    #[test]
    fn sans_io_clipboard_waits_for_encrypted_hp_setup() {
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(ActiveHp::new(Arc::new(Log::default()))));
        let now = Instant::now();
        let (mut s, _) = make_sans_io_session(cfg, now);
        // The guest can offer text before the viewer has sent any capabilities.
        offer_guest_text(&mut s);
        assert!(s.outbound.is_empty(), "premature plaintext ServerCutText");
        s.handle_bytes(&[21, 0, 0, 1, 0, 0, 0, 0], true, now)
            .unwrap();
        assert!(s.outbound.is_empty(), "premature PasteboardUpdated");
        s.handle_bytes(&[18, 0, 0, 1, 0, 1, 0, 1, 0, 0, 0, 1], true, now)
            .unwrap();
        let (key, iv) = fixed_keys();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected encryption update");
        };
        assert_eq!(bytes, crypt::encryption_update(&[0x77; 16], &key, &iv));
        assert!(s.outbound.is_empty());

        let mut writer = RecordWriter::new(&key, &iv);
        let mut reader = crypt::RecordReader::new(&key, &iv);
        let mut wire = vec![18, 0, 0, 2, 0, 1, 0, 0];
        let mut encodings = vec![2, 0, 0, 1];
        encodings.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        writer.seal(&encodings, &mut wire);
        writer.seal(&media_config().encode(), &mut wire);
        s.handle_bytes(&wire, true, now).unwrap();
        let mut read = |s: &mut Session| {
            let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
                panic!("expected encrypted message");
            };
            reader.open(&bytes[2..]).unwrap()
        };
        assert_eq!(read(&mut s), media::ports_update(&MediaPorts::default()));
        assert_eq!(read(&mut s), media::answer_update(&MediaAnswer::default()));
        assert_eq!(s.outbound.pop_front(), Some(OutboundAction::HpAnswerSent));
        assert_eq!(
            read(&mut s),
            clip_proto::misc_state_change(clip_proto::STATE_PASTEBOARD_UPDATED)
        );
        assert!(s.outbound.is_empty());
    }

    #[test]
    fn sans_io_clipboard_delivers_classic_text_after_first_frame() {
        let now = Instant::now();
        let (mut s, _) = make_sans_io_session(test_config(), now);
        s.handle_bytes(&set_zlib_encoding_msg(), true, now).unwrap();
        offer_guest_text(&mut s);
        assert!(s.outbound.is_empty());
        let pull = [3, 0, 0, 0, 0, 0, 0, 16, 0, 16];
        for first in [true, false] {
            s.handle_bytes(&pull, true, now).unwrap();
            s.drain_clipboard_events();
            assert!(
                matches!(s.outbound.pop_front(), Some(OutboundAction::Send { bytes, .. }) if bytes[0] == 0)
            );
            if first {
                let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
                    panic!("expected ServerCutText");
                };
                assert_eq!(bytes, clip_proto::server_cut_text(b"guest"));
            }
            assert!(s.outbound.is_empty());
        }
    }

    #[test]
    fn sans_io_stream_encryption_switchover_and_early_switch_error() {
        let mut cfg = test_config();
        cfg.stream_encryption = true;
        let t0 = Instant::now();

        // Client enabling encryption before keys were sent must fail without sockets/tasks.
        let (mut bad, _) = make_sans_io_session(test_config(), t0);
        assert!(bad.handle_bytes(&[18, 0, 0, 2, 0, 1, 0, 0], true, t0).is_err());

        let (mut s, events) = make_sans_io_session(cfg, t0);
        // Client offers method 1 -> plaintext encryption_update queued.
        s.handle_bytes(&[18, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], true, t0)
            .unwrap();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected encryption_update");
        };
        let (key, iv) = fixed_keys();
        assert_eq!(bytes, crypt::encryption_update(&[0x77; 16], &key, &iv));
        assert!(s.outbound.pop_front().is_none());

        // Client confirms switch (cmd=2, param=1) and immediately pipelines encrypted SetEncodings + KeyEvent + FBUR.
        let mut client_writer = RecordWriter::new(&key, &iv);
        let mut payload = vec![18, 0, 0, 2, 0, 1, 0, 0];
        let mut encrypted = Vec::new();
        client_writer.seal(&set_zlib_encoding_msg(), &mut encrypted);
        client_writer.seal(&[4, 1, 0, 0, 0, 0, 0, b'a'], &mut encrypted);
        client_writer.seal(&[3, 0, 0, 0, 0, 0, 0, 16, 0, 16], &mut encrypted);
        payload.extend_from_slice(&encrypted);

        s.handle_bytes(&payload, true, t0).unwrap();
        assert_eq!(events.lock().unwrap().as_slice(), ["key:true:0x61:None"]);

        // Server response must be CBC-sealed under (key, iv) and decrypt to FramebufferUpdate.
        let OutboundAction::Send { bytes: sealed, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected encrypted FramebufferUpdate");
        };
        use crate::rfb::crypt::RecordReader;
        let mut client_reader = RecordReader::new(&key, &iv);
        let t = u16::from_be_bytes([sealed[0], sealed[1]]) as usize;
        assert_eq!(sealed.len(), 2 + t);
        let plain = client_reader.open(&sealed[2..]).unwrap();
        assert_eq!(&plain[..16], &[0, 0, 0, 1, 0, 0, 0, 0, 0, 16, 0, 16, 0, 0, 0, 6]);
        assert!(plain.len() > 20);
    }

    #[test]
    fn sans_io_stream_encryption_implicit_switchover() {
        let mut cfg = test_config();
        cfg.stream_encryption = true;
        let t0 = Instant::now();
        let (mut s, events) = make_sans_io_session(cfg, t0);

        s.handle_bytes(&[18, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], true, t0)
            .unwrap();
        assert!(matches!(
            s.outbound.pop_front(),
            Some(OutboundAction::Send { .. })
        ));
        assert!(s.outbound.pop_front().is_none());

        let (key, iv) = fixed_keys();
        let mut client_writer = RecordWriter::new(&key, &iv);
        let mut encrypted = Vec::new();
        client_writer.seal(&[18, 0, 0, 2, 0, 1, 0, 0], &mut encrypted);
        client_writer.seal(&[4, 1, 0, 0, 0, 0, 0, b'a'], &mut encrypted);

        s.handle_bytes(&encrypted[..20], true, t0).unwrap();
        assert!(events.lock().unwrap().is_empty());
        s.handle_bytes(&encrypted[20..], true, t0).unwrap();
        assert_eq!(events.lock().unwrap().as_slice(), ["key:true:0x61:None"]);
    }

    #[test]
    fn sans_io_hp_offer_waits_for_stream_encryption_when_1103_advertised() {
        let mut cfg = test_config();
        assert!(cfg.stream_encryption);
        cfg.hp = Some(Arc::new(FakeHp(Arc::new(Log::default()))));
        let t0 = Instant::now();
        let (mut s, _) = make_sans_io_session(cfg, t0);
        s.handle_bytes(&set_zlib_encoding_msg(), true, t0).unwrap();

        let mut msgs = vec![2, 0, 0, 2];
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        msgs.extend_from_slice(&crypt::ENC_ENCRYPTION.to_be_bytes());
        msgs.extend_from_slice(&[18, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]);
        msgs.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 16, 0, 16]);
        s.handle_bytes(&msgs, true, t0).unwrap();

        let (key, iv) = fixed_keys();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected plaintext encryption_update");
        };
        assert_eq!(bytes, crypt::encryption_update(&[0x77; 16], &key, &iv));
        assert!(s.outbound.pop_front().is_none());

        s.handle_bytes(&[18, 0, 0, 2, 0, 1, 0, 0], true, t0).unwrap();
        let OutboundAction::Send { bytes: sealed, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected encrypted ports_update");
        };
        assert!(s.outbound.pop_front().is_none());
        let mut client_reader = crate::rfb::crypt::RecordReader::new(&key, &iv);
        let t = u16::from_be_bytes([sealed[0], sealed[1]]) as usize;
        assert_eq!(sealed.len(), 2 + t);
        let plain = client_reader.open(&sealed[2..]).unwrap();
        assert_eq!(plain, media::ports_update(&media::MediaPorts::default()));

        let mut cfg2 = test_config();
        cfg2.hp = Some(Arc::new(FakeHp(Arc::new(Log::default()))));
        let (mut s2, _) = make_sans_io_session(cfg2, t0);
        let mut set_enc = vec![2, 0, 0, 2];
        set_enc.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        set_enc.extend_from_slice(&crypt::ENC_ENCRYPTION.to_be_bytes());
        s2.handle_bytes(&set_enc, true, t0).unwrap();
        assert!(s2.outbound.pop_front().is_none());

        s2.housekeeping(
            &StaticCursor::default(),
            t0 + ENCRYPTION_OFFER_GRACE - Duration::from_millis(1),
        )
        .unwrap();
        assert!(s2.outbound.pop_front().is_none());

        s2.housekeeping(&StaticCursor::default(), t0 + ENCRYPTION_OFFER_GRACE)
            .unwrap();
        let OutboundAction::Send { bytes, .. } = s2.outbound.pop_front().unwrap() else {
            panic!("expected fallback plaintext ports_update");
        };
        assert_eq!(bytes, media::ports_update(&media::MediaPorts::default()));
    }

    #[test]
    fn sans_io_hp_offer_waits_for_stream_encryption_without_1103_encoding() {
        let mut cfg = test_config();
        assert!(cfg.stream_encryption);
        cfg.hp = Some(Arc::new(FakeHp(Arc::new(Log::default()))));
        let t0 = Instant::now();
        let (mut s, _) = make_sans_io_session(cfg, t0);
        s.handle_bytes(&set_zlib_encoding_msg(), true, t0).unwrap();

        let mut msgs = vec![18, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];
        msgs.extend_from_slice(&[2, 0, 0, 1]);
        msgs.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        s.handle_bytes(&msgs, true, t0).unwrap();

        let (key, iv) = fixed_keys();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected plaintext encryption_update");
        };
        assert_eq!(bytes, crypt::encryption_update(&[0x77; 16], &key, &iv));
        assert!(s.outbound.pop_front().is_none());

        s.handle_bytes(&[18, 0, 0, 2, 0, 1, 0, 0], true, t0).unwrap();
        let OutboundAction::Send { bytes: sealed, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected encrypted ports_update");
        };
        assert!(s.outbound.pop_front().is_none());
        let mut client_reader = crate::rfb::crypt::RecordReader::new(&key, &iv);
        let t = u16::from_be_bytes([sealed[0], sealed[1]]) as usize;
        assert_eq!(sealed.len(), 2 + t);
        let plain = client_reader.open(&sealed[2..]).unwrap();
        assert_eq!(plain, media::ports_update(&media::MediaPorts::default()));
    }

    fn hp_resize_session(now: Instant) -> Session {
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(ActiveHp::new(Arc::new(Log::default()))));
        cfg.display = Some(Arc::new(ResizingDisplay));
        let (mut s, _) = make_sans_io_session(cfg, now);
        let mut set = vec![2, 0, 0, 4];
        for id in [
            ENC_MEDIA_STREAM,
            ENC_MVS,
            ENC_ZLIB,
            pseudo::ENC_DISPLAY_INFO2,
        ] {
            set.extend_from_slice(&id.to_be_bytes());
        }
        s.handle_bytes(&set, true, now).unwrap();
        s.handle_bytes(&media_config().encode(), true, now).unwrap();
        s.outbound.actions.clear();
        s
    }

    #[test]
    fn hp_resize_full_pull_cannot_block_the_media_answer() {
        let now = Instant::now();
        let mut s = hp_resize_session(now);
        s.source = Box::new(crate::source::BlankFrame::new(3840, 2160));
        s.fb_size = (3840, 2160);
        s.display_scale = 2.0;
        s.dynamic_resolution = true;
        // Neither edge is an 8-pixel boundary in the paused 4K source. An MVS
        // pull against that source would send 16,302,752 bytes of Raw pixels.
        let (w, h) = (2692u16, 1514u16);
        s.renegotiate_for_output(
            media::OutputResize {
                pixels: (w, h),
                first_frame_mismatch: false,
            },
            now,
        );
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected DisplayInfo2");
        };
        assert_eq!(&bytes[8..10], &w.to_be_bytes());
        assert_eq!(&bytes[10..12], &h.to_be_bytes());
        assert_eq!(&bytes[12..16], &pseudo::ENC_DISPLAY_INFO2.to_be_bytes());
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected media ports");
        };
        assert_eq!(bytes, media::ports_update(&MediaPorts::default()));

        let mut pull = vec![3, 0, 0, 0, 0, 0];
        pull.extend_from_slice(&w.to_be_bytes());
        pull.extend_from_slice(&h.to_be_bytes());
        s.handle_bytes(&pull, true, now).unwrap();
        assert!(s.outbound.is_empty());
        s.housekeeping(&StaticCursor::default(), now).unwrap();
        pull.extend_from_slice(&auto_msg(1, 0, w, h));
        pull.extend_from_slice(&media_config().encode());
        s.handle_bytes(&pull, true, now).unwrap();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected media answer");
        };
        assert_eq!(bytes, media::answer_update(&MediaAnswer::default()));
        assert_eq!(s.outbound.pop_front(), Some(OutboundAction::HpAnswerSent));
        s.housekeeping(&StaticCursor::default(), now + HP_OFFER_GRACE)
            .unwrap();
        assert!(s.outbound.is_empty());
        assert!(s.media_active && !s.hp_restarting);
        assert_eq!(s.fb_size, (w, h));
    }

    #[test]
    fn hp_resize_timeout_tracks_the_latest_offer_and_allows_a_late_answer() {
        let now = Instant::now();
        let mut s = hp_resize_session(now);
        let (handle, factory) = NotifyHandle::new(80, 48);
        s.source = factory().unwrap();
        handle.publish(0x0011_2233);
        let resize = include_bytes!("../../tests/fixtures/msg29-0.bin");
        let cursor = StaticCursor::default();
        for time in [now, now + HP_OFFER_GRACE / 2] {
            s.handle_bytes(resize, true, time).unwrap();
            s.outbound.actions.clear();
            s.handle_bytes(&[3, 0, 0, 0, 0, 0, 0, 80, 0, 48], true, time)
                .unwrap();
            assert!(s.outbound.is_empty());
            s.housekeeping(&cursor, time).unwrap();
        }
        s.housekeeping(&cursor, now + HP_OFFER_GRACE).unwrap();
        assert!(s.hp_restarting && s.outbound.is_empty());
        let timeout = now + HP_OFFER_GRACE / 2 + HP_OFFER_GRACE;
        s.housekeeping(&cursor, timeout).unwrap();
        assert!(!s.media_active && !s.hp_restarting);
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected timeout error");
        };
        assert_eq!(bytes, media::error_update(3, 0));
        assert_eq!(s.source.frame().pixels[0], 0x0011_2233);
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected updated Standard frame");
        };
        assert_eq!(&bytes[8..12], &[0, 80, 0, 48]);
        s.housekeeping(&cursor, timeout + Duration::from_millis(33))
            .unwrap();
        assert!(s.outbound.is_empty());
        s.handle_bytes(
            &media_config().encode(),
            true,
            timeout + Duration::from_secs(1),
        )
        .unwrap();
        assert!(s.media_active && !s.hp_restarting);
    }

    #[test]
    fn sans_io_hp_offer_grace_defers_until_exact_synthetic_deadline() {
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(FakeHp(log)));
        let t0 = Instant::now();
        let (mut s, _) = make_sans_io_session(cfg, t0);
        s.handle_bytes(&set_zlib_encoding_msg(), true, t0).unwrap();

        let mut set_enc = vec![2, 0, 0, 2];
        set_enc.extend_from_slice(&ENC_ZLIB.to_be_bytes());
        set_enc.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        s.handle_bytes(&set_enc, true, t0).unwrap();
        // Consumes ports_update (1010 type 1).
        assert!(matches!(s.outbound.pop_front(), Some(OutboundAction::Send { .. })));

        // Non-incremental update requests during HP_OFFER_GRACE are deferred so large RFB
        // frames neither block TCP under TCP_NOTSENT_LOWAT nor keep adaptive viewers (Ferry)
        // in Standard RFB mode.
        s.handle_bytes(&[3, 0, 0, 0, 0, 0, 0, 16, 0, 16], true, t0)
            .unwrap();
        assert!(s.outbound.pop_front().is_none());
        assert_eq!(
            s.next_frame_deadline(true, t0 + FALLBACK_POLL_INTERVAL, t0),
            Some(t0 + HP_OFFER_GRACE)
        );

        // Before deadline: still deferred.
        s.housekeeping(&StaticCursor::default(), t0 + HP_OFFER_GRACE - Duration::from_millis(1))
            .unwrap();
        assert!(s.outbound.pop_front().is_none());

        // At exact deadline: deferred full frame flushes cleanly.
        s.housekeeping(&StaticCursor::default(), t0 + HP_OFFER_GRACE)
            .unwrap();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected deferred FramebufferUpdate");
        };
        assert_eq!(&bytes[..4], &[0, 0, 0, 1]);
    }

    #[test]
    fn sans_io_auto_update_throttles_and_advances_deadline_deterministically() {
        let t0 = Instant::now();
        let mut cfg = test_config();
        cfg.frame_source = Arc::new(|| Ok(Box::new(StaticSource::new(16, 16, 0x0001_0203))));
        let (mut s, _) = make_sans_io_session(cfg, t0);
        s.handle_bytes(&set_zlib_encoding_msg(), true, t0).unwrap();

        // Enable 100 ms AutoFramebufferUpdate.
        let mut msg = vec![9, 0, 0, 1];
        msg.extend_from_slice(&100u32.to_be_bytes());
        for v in [0u16, 0, 16, 16] {
            msg.extend_from_slice(&v.to_be_bytes());
        }
        s.handle_bytes(&msg, true, t0).unwrap();
        assert!(matches!(s.outbound.pop_front(), Some(OutboundAction::Send { .. })));

        // Replace frame source with dirty frame at +30 ms -> throttled until +100 ms.
        s.source = Box::new(StaticSource::new(16, 16, 0x00aa_bbcc));
        s.poll_and_maybe_send(t0 + Duration::from_millis(30))
            .unwrap();
        assert!(s.outbound.pop_front().is_none());
        assert_eq!(
            s.next_frame_deadline(true, t0 + FALLBACK_POLL_INTERVAL, t0 + Duration::from_millis(30)),
            Some(t0 + Duration::from_millis(100))
        );

        // At +100 ms, frame timer flushes the pending update.
        let mut fallback = t0 + FALLBACK_POLL_INTERVAL;
        s.on_frame_timer(true, &mut fallback, t0 + Duration::from_millis(100))
            .unwrap();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected throttled FramebufferUpdate");
        };
        assert_eq!(&bytes[..4], &[0, 0, 0, 1]);
        assert_eq!(
            s.next_frame_deadline(true, fallback, t0 + Duration::from_millis(100)),
            None
        );
    }

    #[test]
    fn returning_cursor_shape_does_not_require_viewer_cache() {
        let (mut s, _) = make_sans_io_session(test_config(), Instant::now());
        s.encodings = vec![ENC_CURSOR_ALPHA];
        let mut cursor = StaticCursor::default();
        for (id, serial) in (pseudo::FIRST_CURSOR_ID..).zip([1, 2, 1]) {
            cursor.image = Some(crate::source::CursorImage {
                serial,
                width: 1,
                height: 1,
                hotspot: (0, 0),
                pixels: vec![0xff00_0000 | serial as u32],
            });
            s.sync_cursor(&cursor).unwrap();
            let Some(OutboundAction::Send { bytes, .. }) = s.outbound.pop_front() else {
                panic!("missing cursor update");
            };
            let expected = pseudo::cursor_alpha(cursor.image().unwrap(), id, &s.pf, false).unwrap();
            assert_eq!(bytes, expected);

            s.sync_cursor(&cursor).unwrap();
            assert!(s.outbound.pop_front().is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn renegotiating_encodings_replays_the_current_cursor() -> Result<()> {
        let (mut client, server) = start(test_config()).await?;
        let mut encodings = vec![2, 0, 0, 1];
        encodings.extend_from_slice(&ENC_CURSOR_ALPHA.to_be_bytes());
        let cursor = crate::source::TestCursor::default();
        for id in [pseudo::FIRST_CURSOR_ID, pseudo::FIRST_CURSOR_ID + 1] {
            client.write_all(&encodings).await?;
            let expected =
                pseudo::cursor_alpha(cursor.image().unwrap(), id, &PixelFormat::NATIVE, false)?;
            assert_eq!(read_msg(&mut client, expected.len()).await, expected);
        }
        drop(client);
        server.await?
    }

    #[test]
    fn sans_io_encrypted_input_cursor_and_hp_answer_order() {
        use crate::rfb::dh::ecb_encrypt;
        let log = Arc::new(Log::default());
        let mut cfg = test_config();
        cfg.hp = Some(Arc::new(NegotiatingHp {
            log: log.clone(),
            configurations: Default::default(),
            persistent_mismatch: false,
        }));
        let t0 = Instant::now();
        let (mut s, events) = make_sans_io_session(cfg, t0);

        // Advertise CursorAlpha, CursorPosition, DesktopSize, MediaStream, DisplayInfo.
        let mut encodings = vec![2, 0, 0, 5];
        for e in [
            ENC_CURSOR_ALPHA,
            ENC_CURSOR_POSITION,
            ENC_DESKTOP_SIZE,
            ENC_MEDIA_STREAM,
            pseudo::ENC_DISPLAY_INFO,
        ] {
            encodings.extend_from_slice(&e.to_be_bytes());
        }
        s.handle_bytes(&encodings, true, t0).unwrap();
        // ports_update queued.
        assert!(matches!(s.outbound.pop_front(), Some(OutboundAction::Send { .. })));

        // EncryptedEvent (msg 16) key down + EventMessage2 (msg 23) mouse move.
        let mut key_block = [0u8; 16];
        key_block[0] = 0xff;
        key_block[1] = 1;
        key_block[2..6].copy_from_slice(&0x0062u32.to_be_bytes());
        ecb_encrypt(&[0x77; 16], &mut key_block);
        let mut msg16 = vec![16, 0];
        msg16.extend_from_slice(&key_block);

        let mut ptr_block = [0u8; 16];
        ptr_block[10] = 0xff;
        ptr_block[11] = 1;
        ptr_block[12..14].copy_from_slice(&5i16.to_be_bytes());
        ptr_block[14..16].copy_from_slice(&7i16.to_be_bytes());
        ecb_encrypt(&[0x77; 16], &mut ptr_block);
        let mut msg23_body = vec![0x00, 0x00, 0x00, 12, 0x00, 0x00];
        msg23_body.extend_from_slice(&ptr_block);
        let mut msg23 = vec![23, 0];
        msg23.extend_from_slice(&(msg23_body.len() as u16).to_be_bytes());
        msg23.extend_from_slice(&msg23_body);

        s.handle_bytes(&msg16, true, t0).unwrap();
        s.handle_bytes(&msg23, true, t0).unwrap();
        let evs = events.lock().unwrap().clone();
        assert!(evs.iter().any(|e| e.starts_with("key:true:0x62")));
        assert!(evs.iter().any(|e| e == "ptr:5:7:1"));

        // Housekeeping emits cursor alpha and cursor position.
        let cursor = StaticCursor {
            image: Some(crate::source::CursorImage {
                serial: 9,
                width: 2,
                height: 2,
                hotspot: (0, 0),
                pixels: vec![0xff00_00ff; 4],
            }),
            position: Some((4, 5)),
        };
        s.housekeeping(&cursor, t0).unwrap();
        let mut housekeeping_msgs = Vec::new();
        while let Some(OutboundAction::Send { bytes, .. }) = s.outbound.pop_front() {
            housekeeping_msgs.push(bytes);
        }
        assert_eq!(housekeeping_msgs.len(), 2);

        // MediaStreamConfig queues DesktopSize, DisplayInfo, MediaAnswer, THEN HpAnswerSent.
        s.handle_bytes(&media_config().encode(), true, t0).unwrap();
        let mut actions = Vec::new();
        while let Some(act) = s.outbound.pop_front() {
            actions.push(act);
        }
        assert!(matches!(actions.last(), Some(OutboundAction::HpAnswerSent)));
        assert!(actions[..actions.len() - 1]
            .iter()
            .all(|a| matches!(a, OutboundAction::Send { .. })));
    }

    #[test]
    fn sans_io_event_block_modes_under_stream_encryption() {
        use crate::rfb::dh::ecb_encrypt;

        fn encode_event_msgs(mode: EventBlockMode, auth_key: &[u8; 16], stream_key: &[u8; 16]) -> Vec<u8> {
            let wrap = |b: &mut [u8; 16]| match mode {
                EventBlockMode::AuthKey => ecb_encrypt(auth_key, b),
                EventBlockMode::StreamKey => ecb_encrypt(stream_key, b),
                EventBlockMode::Plaintext => {}
            };

            let mut down = [0u8; 16];
            down[0] = 0xff;
            down[1] = 1;
            down[2..6].copy_from_slice(&0x0061u32.to_be_bytes());
            down[6..10].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            wrap(&mut down);

            let mut up = [0u8; 16];
            up[0] = 0xff;
            up[1] = 0;
            up[2..6].copy_from_slice(&0x0061u32.to_be_bytes());
            wrap(&mut up);

            let mut ptr = [0u8; 16];
            ptr[10] = 0xff;
            ptr[11] = 1;
            ptr[12..14].copy_from_slice(&12i16.to_be_bytes());
            ptr[14..16].copy_from_slice(&34i16.to_be_bytes());
            wrap(&mut ptr);

            let mut key16 = [0u8; 16];
            key16[0] = 0xff;
            key16[1] = 1;
            key16[2..6].copy_from_slice(&0x0062u32.to_be_bytes());
            wrap(&mut key16);

            let mut plain = Vec::new();
            for blk in [down, up] {
                let mut body = vec![0x00, 0x00, 0x00, 12, 0x00, 0x00];
                body.extend_from_slice(&blk);
                plain.extend_from_slice(&[23, 0]);
                plain.extend_from_slice(&(body.len() as u16).to_be_bytes());
                plain.extend_from_slice(&body);
            }
            for blk in [ptr, key16] {
                plain.extend_from_slice(&[16, 0]);
                plain.extend_from_slice(&blk);
            }
            plain
        }

        let t0 = Instant::now();
        let auth_key = [0x77; 16];
        let (stream_key, iv) = fixed_keys();

        for mode in [
            EventBlockMode::AuthKey,
            EventBlockMode::StreamKey,
            EventBlockMode::Plaintext,
        ] {
            let cfg = test_config();
            let (mut s, events) = make_sans_io_session(cfg, t0);

            s.handle_bytes(&[18, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1], true, t0)
                .unwrap();
            let _ = s.outbound.pop_front().unwrap();
            s.handle_bytes(&[18, 0, 0, 2, 0, 1, 0, 0], true, t0)
                .unwrap();

            let mut writer = RecordWriter::new(&stream_key, &iv);
            let mut sealed = Vec::new();
            writer.seal(&encode_event_msgs(mode, &auth_key, &stream_key), &mut sealed);
            s.handle_bytes(&sealed, true, t0).unwrap();

            assert_eq!(s.event_block_mode, Some(mode));
            assert_eq!(s.input_stats.encrypted, 4);
            assert_eq!(s.input_stats.enc_keys, 3);
            assert_eq!(
                events.lock().unwrap().as_slice(),
                [
                    "key:true:0x61:None",
                    "key:false:0x61:None",
                    "ptr:12:34:1",
                    "key:true:0x62:None",
                ]
            );
        }
    }

    #[test]
    fn sans_io_plaintext_event_block_rejected_without_stream_encryption() {
        let t0 = Instant::now();
        let (mut s, events) = make_sans_io_session(test_config(), t0);

        let mut plain_key = [0u8; 16];
        plain_key[0] = 0xff;
        plain_key[1] = 1;
        plain_key[2..6].copy_from_slice(&0x0061u32.to_be_bytes());

        let mut msg23_body = vec![0x00, 0x00, 0x00, 12, 0x00, 0x00];
        msg23_body.extend_from_slice(&plain_key);
        let mut msg23 = vec![23, 0];
        msg23.extend_from_slice(&(msg23_body.len() as u16).to_be_bytes());
        msg23.extend_from_slice(&msg23_body);

        let mut msg16 = vec![16, 0];
        msg16.extend_from_slice(&plain_key);

        s.handle_bytes(&msg23, true, t0).unwrap();
        s.handle_bytes(&msg16, true, t0).unwrap();

        assert!(events.lock().unwrap().is_empty());
        assert_eq!(s.input_stats.encrypted, 2);
        assert_eq!(s.input_stats.enc_keys, 0);
    }

    #[test]
    fn sans_io_forbids_raw_and_prefers_compressed_encodings() {
        let t0 = Instant::now();
        let (mut s, _) = make_sans_io_session(test_config(), t0);

        // Raw-only SetEncodings must be rejected when a Standard frame is requested.
        let mut raw_only = vec![2, 0, 0, 1];
        raw_only.extend_from_slice(&0i32.to_be_bytes());
        s.handle_bytes(&raw_only, true, t0).unwrap();
        assert_eq!(s.encoding, None);
        let fbur = [3, 0, 0, 0, 0, 0, 0, 64, 0, 48];
        assert!(s.handle_bytes(&fbur, true, t0).is_err());

        // When Raw is listed ahead of MVS and Zlib (as Marionette does), pick MVS.
        let mut mixed = vec![2, 0, 0, 3];
        for e in [0i32, ENC_MVS, ENC_ZLIB] {
            mixed.extend_from_slice(&e.to_be_bytes());
        }
        s.handle_bytes(&mixed, true, t0).unwrap();
        assert_eq!(s.encoding, Some(ENC_MVS));
        s.handle_bytes(&fbur, true, t0).unwrap();
        assert!(s.outbound.pop_front().is_some());
    }

    #[test]
    fn sans_io_sends_status_heartbeat_when_idle() {
        let t0 = Instant::now();
        let (mut s, _) = make_sans_io_session(test_config(), t0);

        s.handle_bytes(&viewer_with_status(), true, t0).unwrap();
        assert!(s.supports_status);

        s.housekeeping(&StaticCursor::default(), t0 + Duration::from_secs(1))
            .unwrap();
        assert!(s.outbound.pop_front().is_none());

        s.housekeeping(&StaticCursor::default(), t0 + STATUS_HEARTBEAT_INTERVAL)
            .unwrap();
        let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected MiscStatus heartbeat");
        };
        assert_eq!(bytes, STATUS_HEARTBEAT);
        assert!(s.outbound.pop_front().is_none());
    }

    #[test]
    fn disconnect_requires_status_support_and_uses_the_active_record_stream() {
        let now = Instant::now();
        let (mut s, _) = make_sans_io_session(test_config(), now);
        s.end_session();
        assert!(s.outbound.is_empty());
        s.handle_bytes(&viewer_with_status(), true, now).unwrap();
        let (key, iv) = fixed_keys();
        s.outbound.enable_encryption(key, iv);
        s.outbound.send(&STATUS_HEARTBEAT);
        s.end_session();
        let mut reader = crypt::RecordReader::new(&key, &iv);
        for expected in [STATUS_HEARTBEAT, [20, 0, 0, 4, 0, 1, 0, 1]] {
            let OutboundAction::Send { bytes, .. } = s.outbound.pop_front().unwrap() else {
                panic!("missing status record");
            };
            assert_eq!(reader.open(&bytes[2..]).unwrap(), expected);
        }
        assert!(s.outbound.is_empty());
    }

    #[test]
    fn sans_io_ferry_skips_hp_grace_with_coarse_bootstrap_and_nudges() {
        fn viewer_info_msg(app_id: u32) -> Vec<u8> {
            let mut vi = vec![33, 0, 0, 62];
            vi.extend_from_slice(&1u16.to_be_bytes());
            vi.extend_from_slice(&app_id.to_be_bytes());
            vi.extend_from_slice(&[0u8; 56]);
            vi
        }

        // 1) app_id = 2 (RootShell / Marionette) still defers non-incremental full pulls during HP_OFFER_GRACE.
        let mut cfg_rs = test_config();
        cfg_rs.hp = Some(Arc::new(FakeHp(Arc::new(Log::default()))));
        let t0 = Instant::now();
        let (mut s_rs, _) = make_sans_io_session(cfg_rs, t0);
        s_rs.handle_bytes(&viewer_info_msg(2), true, t0).unwrap();
        let mut set_enc = vec![2, 0, 0, 2];
        set_enc.extend_from_slice(&ENC_MVS.to_be_bytes());
        set_enc.extend_from_slice(&ENC_MEDIA_STREAM.to_be_bytes());
        s_rs.handle_bytes(&set_enc, true, t0).unwrap();
        assert!(matches!(s_rs.outbound.pop_front(), Some(OutboundAction::Send { .. })));
        s_rs.handle_bytes(&[3, 0, 0, 0, 0, 0, 0, 16, 0, 16], true, t0)
            .unwrap();
        assert!(s_rs.outbound.pop_front().is_none());

        // 2) app_id = 0 (Ferry) ignores pre-resize stale dimensions, answers the first matching
        // full-screen pull immediately with compact coarse MVS, deduplicates back-to-back / retry
        // pulls, and emits tiny 8x8 housekeeping nudges until MediaStreamConfig arrives.
        let (w, h) = (320u16, 240u16);
        let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h));
        for y in 0..u32::from(h) {
            for x in 0..u32::from(w) {
                let grain = ((x.wrapping_mul(17) ^ y.wrapping_mul(31)) & 15) * 2;
                let r = ((x * 160 / u32::from(w)) + grain).min(255);
                let g = ((y * 140 / u32::from(h)) + (grain / 2)).min(255);
                let b = (70 + grain).min(255);
                pixels.push((r << 16) | (g << 8) | b);
            }
        }
        let noisy_frame = crate::source::Frame {
            width: w,
            height: h,
            pixels: pixels.clone(),
        };
        let full_mvs_len = Encoder::default()
            .update_rects_with_mode(&noisy_frame, &PixelFormat::NATIVE, ENC_MVS, &[(0, 0, w, h)], false)
            .unwrap()
            .len();

        struct FixedFrameSource(crate::source::Frame);
        impl FrameSource for FixedFrameSource {
            fn size(&self) -> (u16, u16) {
                (self.0.width, self.0.height)
            }
            fn advance(&mut self) -> bool {
                false
            }
            fn frame(&self) -> &crate::source::Frame {
                &self.0
            }
        }

        let hp = Arc::new(ActiveHp::new(Arc::new(Log::default())));
        let mut cfg = test_config();
        cfg.hp = Some(hp.clone());
        let (mut s, _) = make_sans_io_session(cfg, t0);
        s.source = Box::new(FixedFrameSource(noisy_frame));
        s.fb_size = (w, h);

        s.handle_bytes(&viewer_info_msg(0), true, t0).unwrap();
        s.handle_bytes(&set_enc, true, t0).unwrap();
        // Consumes ports_update (1010 type 1).
        assert!(matches!(s.outbound.pop_front(), Some(OutboundAction::Send { .. })));

        // Stale pre-resize pull (wrong dimensions) stays deferred during HP_OFFER_GRACE.
        let mut stale_pull = vec![3, 0, 0, 0, 0, 0];
        stale_pull.extend_from_slice(&640u16.to_be_bytes());
        stale_pull.extend_from_slice(&480u16.to_be_bytes());
        s.handle_bytes(&stale_pull, true, t0).unwrap();
        assert!(s.outbound.pop_front().is_none());

        // Matching full-screen pull + AutoFramebufferUpdate + duplicate pull.
        let mut batch = vec![3, 0, 0, 0, 0, 0];
        batch.extend_from_slice(&w.to_be_bytes());
        batch.extend_from_slice(&h.to_be_bytes());
        batch.extend_from_slice(&[9, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        batch.extend_from_slice(&w.to_be_bytes());
        batch.extend_from_slice(&h.to_be_bytes());
        batch.extend_from_slice(&[3, 0, 0, 0, 0, 0]);
        batch.extend_from_slice(&w.to_be_bytes());
        batch.extend_from_slice(&h.to_be_bytes());
        s.handle_bytes(&batch, true, t0 + Duration::from_millis(50))
            .unwrap();

        let OutboundAction::Send { bytes: bootstrap, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected immediate coarse MVS bootstrap frame");
        };
        assert!(
            bootstrap.len() * 6 < full_mvs_len,
            "expected coarse bootstrap ({}) to be >6x smaller than full MVS ({full_mvs_len})",
            bootstrap.len()
        );
        // Duplicate pull in the same batch was deduplicated.
        assert!(s.outbound.pop_front().is_none());

        // Retry pull at +1.2s is also deduplicated while HP bootstrap is in flight.
        let mut retry_pull = vec![3, 0, 0, 0, 0, 0];
        retry_pull.extend_from_slice(&w.to_be_bytes());
        retry_pull.extend_from_slice(&h.to_be_bytes());
        s.handle_bytes(&retry_pull, true, t0 + Duration::from_millis(1200))
            .unwrap();
        assert!(s.outbound.pop_front().is_none());

        // Housekeeping emits a tiny 8x8 MVS nudge once >= 180 ms has elapsed with an empty queue.
        s.housekeeping(&StaticCursor::default(), t0 + Duration::from_millis(250))
            .unwrap();
        let OutboundAction::Send { bytes: nudge, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected tiny 8x8 HP upgrade nudge");
        };
        assert!(nudge.len() < 120, "expected tiny nudge, got {} bytes", nudge.len());
        assert_eq!(s.hp_bootstrap_nudges, 1);

        // Once MediaStreamConfig activates HP, housekeeping stops emitting RFB nudges.
        s.handle_bytes(&media_config().encode(), true, t0 + Duration::from_millis(300))
            .unwrap();
        while s.outbound.pop_front().is_some() {}
        s.housekeeping(&StaticCursor::default(), t0 + Duration::from_millis(600))
            .unwrap();
        assert!(s.outbound.pop_front().is_none());
        assert_eq!(s.hp_bootstrap_nudges, 1);

        // If HP later fails and falls back to Standard RFB, coarse_baseline upgrades back to full MVS.
        use crate::rfb::media::HpBackend;
        hp.stop(s.id);
        s.housekeeping(&StaticCursor::default(), t0 + Duration::from_millis(900))
            .unwrap();
        // error_update(3, 0) followed by full-sharpness MVS fallback frame.
        let _ = s.outbound.pop_front().unwrap();
        let OutboundAction::Send { bytes: fallback, .. } = s.outbound.pop_front().unwrap() else {
            panic!("expected full-sharpness Standard fallback frame");
        };
        assert_eq!(fallback.len(), full_mvs_len);
    }
}
