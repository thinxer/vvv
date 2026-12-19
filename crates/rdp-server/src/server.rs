use ironrdp_core::decode;
use ironrdp_dvc::{DrdynvcServer, DvcMessage, DvcServerProcessor, encode_dvc_messages};
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent};
use ironrdp_pdu::input::{InputEvent, InputEventPdu};
use ironrdp_pdu::mcs::{self, McsMessage};
use ironrdp_pdu::rdp::capability_sets::{CapabilitySet, CmdFlags, GeneralExtraFlags};
use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
use ironrdp_pdu::x224::X224;
use ironrdp_svc::{ChannelFlags, StaticChannelSet, SvcMessage, SvcServerProcessor, server_encode_svc_messages};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use crate::acceptor::{
    AcceptedSession, Acceptor, AutoReconnect, DesktopSize, StepOutcome, encode_cookie,
    encode_deactivate_all, encode_disconnect,
};
use crate::capabilities::DEFAULT_MAX_REQUEST_SIZE;
use crate::display::{DisplayHandler, DisplayUpdate, DisplayUpdates as _};
use crate::encoder::UpdateEncoder;
use crate::error::{Error, Result};
use crate::framing::FramedStream;
use crate::input::InputHandler;

/// Per-connection registry for arbitrary static (`SvcServerProcessor`) and dynamic (`DvcServerProcessor`) channels.
pub struct ChannelRegistry {
    static_channels: StaticChannelSet,
    drdynvc: Option<DrdynvcServer>,
}

impl Default for ChannelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelRegistry {
    pub fn new() -> Self {
        Self {
            static_channels: StaticChannelSet::new(),
            drdynvc: None,
        }
    }

    /// Attach an upstream or custom static virtual channel processor.
    pub fn add_static_channel<T: SvcServerProcessor + 'static>(&mut self, processor: T) -> &mut Self {
        self.static_channels.insert(processor);
        self
    }

    /// Attach an upstream or custom dynamic virtual channel processor under `DRDYNVC`.
    pub fn add_dynamic_channel<T: DvcServerProcessor + 'static>(&mut self, processor: T) -> &mut Self {
        let server = self.drdynvc.take().unwrap_or_else(DrdynvcServer::new);
        self.drdynvc = Some(server.with_dynamic_channel(processor));
        self
    }

    pub(crate) fn into_static_channels(mut self) -> StaticChannelSet {
        if let Some(dvc) = self.drdynvc {
            self.static_channels.insert(dvc);
        }
        self.static_channels
    }
}

pub(crate) struct CompletionGuard(Option<Box<dyn FnOnce() + Send>>);

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

pub(crate) enum OutboundEvent {
    Svc {
        channel_name: ChannelName,
        messages: Vec<SvcMessage>,
        on_written: Option<CompletionGuard>,
    },
}

/// Clonable handle for sending unsolicited SVC/DVC messages.
#[derive(Clone)]
pub struct ChannelSender {
    pub(crate) tx: mpsc::UnboundedSender<OutboundEvent>,
}

impl ChannelSender {
    /// Send messages on any attached static virtual channel by name.
    pub fn send_svc(&self, channel_name: ChannelName, messages: Vec<SvcMessage>) -> Result<()> {
        self.send_svc_inner(channel_name, messages, None)
    }

    fn send_svc_inner(
        &self,
        channel_name: ChannelName,
        messages: Vec<SvcMessage>,
        on_written: Option<CompletionGuard>,
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        self.tx
            .send(OutboundEvent::Svc {
                channel_name,
                messages,
                on_written,
            })
            .map_err(|_| Error::protocol("RDP connection closed"))
    }

    /// Frame and send DVC messages, invoking `on_written` once the bytes are written to the
    /// transport (or immediately if the send fails or the connection closes).
    pub fn send_dvc_with_callback(
        &self,
        dvc_channel_id: u32,
        messages: Vec<DvcMessage>,
        on_written: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        let guard = CompletionGuard(Some(Box::new(on_written)));
        if messages.is_empty() {
            return Ok(());
        }
        let svc_messages = encode_dvc_messages(dvc_channel_id, messages, ChannelFlags::SHOW_PROTOCOL)?;
        self.send_svc_inner(DrdynvcServer::NAME, svc_messages, Some(guard))
    }
}

/// Per-connection context passed to channel builders.
#[derive(Clone)]
pub struct SessionContext {
    pub channels: ChannelSender,
    pub display_suppressed: watch::Receiver<bool>,
}

/// TLS-only RDP server configuration.
#[derive(Clone)]
pub struct ServerConfig {
    pub tls: TlsAcceptor,
    /// Broadcast a change to gracefully disconnect all established connections.
    pub shutdown: Option<watch::Receiver<()>>,
    /// Optional login check for credentials sent in Client Info over TLS.
    pub check_login: Option<fn(&str, &str) -> bool>,
    pub max_request_size: u32,
    pub honor_client_desktop_size: Option<DesktopSize>,
}

impl ServerConfig {
    /// Construct a default configuration using [`DEFAULT_MAX_REQUEST_SIZE`].
    pub fn new(tls: TlsAcceptor) -> Self {
        Self {
            tls,
            shutdown: None,
            max_request_size: DEFAULT_MAX_REQUEST_SIZE,
            honor_client_desktop_size: None,
            check_login: None,
        }
    }
}

enum LoopExit {
    Disconnect,
    ServerDisconnect { user_requested: bool },
    Reactivate(DesktopSize),
}

/// Serve one accepted TCP connection from X.224 initiation through TLS, virtual channels, and reactivation loops.
pub async fn serve_connection<S, I, D, F>(
    stream: S,
    config: &ServerConfig,
    input: I,
    display: D,
    register_channels: F,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    I: InputHandler,
    D: DisplayHandler,
    F: FnOnce(&mut ChannelRegistry, SessionContext),
{
    serve_connection_with_reconnect(stream, config, None, input, display, register_channels).await
}

/// Like [`serve_connection`], with an optional per-viewer auto-reconnect policy.
pub async fn serve_connection_with_reconnect<S, I, D, F>(
    stream: S,
    config: &ServerConfig,
    reconnect: Option<Box<dyn AutoReconnect>>,
    mut input: I,
    mut display: D,
    register_channels: F,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    I: InputHandler,
    D: DisplayHandler,
    F: FnOnce(&mut ChannelRegistry, SessionContext),
{
    let initial_size = display.size().await;
    let (display_suppressed_tx, display_suppressed_rx) = watch::channel(false);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session_ctx = SessionContext {
        channels: ChannelSender { tx },
        display_suppressed: display_suppressed_rx,
    };
    let mut registry = ChannelRegistry::new();
    register_channels(&mut registry, session_ctx.clone());

    let mut acceptor = Acceptor::new(
        initial_size,
        config.max_request_size,
        config.honor_client_desktop_size,
        registry.into_static_channels(),
    );

    acceptor.check_login = config.check_login;
    if let Some(handler) = reconnect {
        acceptor.enable_reconnect(handler);
    }
    let mut plain = FramedStream::new(stream);
    drive_until_tls(&mut plain, &mut acceptor).await?;
    let tls_stream = config
        .tls
        .accept(plain.into_inner_no_leftover()?)
        .await
        .map_err(Error::custom)?;

    let mut framed = FramedStream::new(tls_stream);
    let shutdown = async {
        if let Some(mut stop) = config.shutdown.clone() {
            let _ = stop.changed().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(shutdown);
    let mut refresh = tokio::time::interval(std::time::Duration::from_secs(3600));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut cookies = None;
    loop {
        let mut session = drive_until_accepted(&mut framed, &mut acceptor).await?;

        if !session.reactivation {
            if let Some(mut handler) = acceptor.reconnect.take() {
                if session.client_capabilities.iter().any(|cap| matches!(cap,
                    CapabilitySet::General(g) if g.extra_flags.contains(GeneralExtraFlags::AUTORECONNECT_SUPPORTED)
                )) {
                    let cookie = handler.new_cookie();
                    framed.write_all(&encode_cookie(&session, cookie.clone())?).await?;
                    handler.issued(cookie);
                    cookies = Some(handler);
                    refresh.reset();
                } else {
                    handler.logoff();
                }
            }
            for (_key, channel, channel_id) in session.static_channels.iter_by_key_mut() {
                let Some(channel_id) = channel_id else {
                    continue;
                };
                let start_pdus = channel.start()?;
                if !start_pdus.is_empty() {
                    let wire = server_encode_svc_messages(
                        start_pdus,
                        channel_id,
                        session.user_channel_id,
                    )?;
                    framed.write_all(&wire).await?;
                }
            }
        }

        let caps = negotiate_client_caps(&session.client_capabilities, &mut display).await?;

        for bytes in std::mem::take(&mut session.backlog) {
            let header = bytes
                .first()
                .copied()
                .ok_or_else(|| Error::protocol("empty backlog packet"))?;
            let action = Action::from_fp_output_header(header)
                .map_err(|b| Error::protocol(format!("invalid backlog packet header {b:#x}")))?;
            let mut reply = Vec::new();
            let disconnect = dispatch_incoming(
                action,
                &bytes,
                &mut input,
                &mut session.static_channels,
                session.io_channel_id,
                session.user_channel_id,
                &display_suppressed_tx,
                &mut reply,
            )?;
            if !reply.is_empty() {
                framed.write_all(&reply).await?;
            }
            if disconnect {
                if let Some(handler) = &mut cookies {
                    handler.logoff();
                }
                let _ = framed.shutdown().await;
                return Ok(());
            }
        }

        let desktop_size = display.size().await;
        let mut encoder = UpdateEncoder::new(
            desktop_size,
            caps.surface_flags,
            config.max_request_size,
            caps.color_pointer_cache_size,
            caps.pointer_cache_size,
        );
        let mut updates = display.updates(&session_ctx).await?;
        let (mut reader, mut writer) = framed.into_split();
        let mut fastpath_buf = vec![0u8; 4096];

        let outcome = loop {
            // Includes input delivered through a dynamic channel (RDPEI)
            // and packets buffered during reactivation.
            if input.disconnect_requested() {
                break LoopExit::ServerDisconnect {
                    user_requested: true,
                };
            }
            tokio::select! {
                _ = &mut shutdown => break LoopExit::ServerDisconnect { user_requested: false },
                _ = refresh.tick(), if cookies.is_some() => {
                    let handler = cookies.as_mut().unwrap();
                    let cookie = handler.new_cookie();
                    writer.write_all(&encode_cookie(&session, cookie.clone())?).await?;
                    handler.issued(cookie);
                }
                pdu = reader.read_pdu() => {
                    let (action, bytes) = pdu?;
                    let mut reply = Vec::new();
                    let disconnect = dispatch_incoming(
                        action,
                        &bytes,
                        &mut input,
                        &mut session.static_channels,
                        session.io_channel_id,
                        session.user_channel_id,
                        &display_suppressed_tx,
                        &mut reply,
                    )?;
                    if !reply.is_empty() {
                        writer.write_all(&reply).await?;
                    }
                    if disconnect {
                        break LoopExit::Disconnect;
                    }
                }
                upd = updates.next_update() => {
                    match upd? {
                        None => break LoopExit::Disconnect,
                        Some(DisplayUpdate::Resize(new_size)) => {
                            let deactivate = encode_deactivate_all(
                                session.user_channel_id,
                                session.io_channel_id,
                            )?;
                            writer.write_all(&deactivate).await?;
                            break LoopExit::Reactivate(new_size);
                        }
                        Some(update) => {
                            for mut fragmenter in encoder.encode_update(update)? {
                                if fragmenter.size_hint() > fastpath_buf.len() {
                                    fastpath_buf.resize(fragmenter.size_hint(), 0);
                                }
                                while let Some(len) = fragmenter.next(&mut fastpath_buf) {
                                    writer.write_all(&fastpath_buf[..len]).await?;
                                }
                            }
                        }
                    }
                }
                maybe_ev = rx.recv() => {
                    let Some(first) = maybe_ev else {
                        break LoopExit::Disconnect;
                    };
                    let mut batch = vec![first];
                    while let Ok(ev) = rx.try_recv() {
                        batch.push(ev);
                    }
                    for ev in batch {
                        let OutboundEvent::Svc {
                            channel_name,
                            messages,
                            on_written,
                        } = ev;
                        if let Some(channel_id) = session.static_channels.get_channel_id_by_channel_name(&channel_name) {
                            let wire = server_encode_svc_messages(messages, channel_id, session.user_channel_id)?;
                            writer.write_all(&wire).await?;
                        } else {
                            warn!(?channel_name, "Ignoring message for unattached static channel");
                        }
                        drop(on_written);
                    }
                }
            }
        };

        framed = FramedStream::from_split(reader, writer);
        if !matches!(outcome, LoopExit::Reactivate(_))
            && let Some(handler) = &mut cookies
        {
            handler.logoff();
        }
        match outcome {
            LoopExit::ServerDisconnect { user_requested } => {
                framed
                    .write_all(&encode_disconnect(&session, user_requested)?)
                    .await?;
                return framed.shutdown_and_drain().await;
            }
            LoopExit::Disconnect => {
                let _ = framed.shutdown().await;
                return Ok(());
            }
            LoopExit::Reactivate(new_size) => {
                acceptor.start_reactivation(session.static_channels, new_size);
            }
        }
    }
}

async fn drive_acceptor<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    framed: &mut FramedStream<S>,
    acceptor: &mut Acceptor,
) -> Result<Option<AcceptedSession>> {
    let mut pending: Option<bytes::BytesMut> = None;
    loop {
        match acceptor.step(pending.as_deref())? {
            StepOutcome::NeedInput => {
                let (_action, bytes) = framed.read_pdu().await?;
                pending = Some(bytes);
            }
            StepOutcome::Write(bytes) => {
                framed.write_all(&bytes).await?;
                pending = None;
            }
            StepOutcome::Reject { write, reason } => {
                let _ = framed.write_all(&write).await;
                return Err(Error::protocol(reason));
            }
            StepOutcome::UpgradeTls => return Ok(None),
            StepOutcome::Accepted(session) => return Ok(Some(session)),
        }
    }
}

async fn drive_until_tls<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    framed: &mut FramedStream<S>,
    acceptor: &mut Acceptor,
) -> Result<()> {
    match drive_acceptor(framed, acceptor).await? {
        None => Ok(()),
        Some(_) => Err(Error::protocol("accepted before TLS upgrade")),
    }
}

async fn drive_until_accepted<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    framed: &mut FramedStream<S>,
    acceptor: &mut Acceptor,
) -> Result<AcceptedSession> {
    match drive_acceptor(framed, acceptor).await? {
        Some(session) => Ok(session),
        None => Err(Error::protocol("unexpected secondary TLS upgrade")),
    }
}

struct NegotiatedCaps {
    surface_flags: CmdFlags,
    color_pointer_cache_size: u16,
    pointer_cache_size: u16,
}

async fn negotiate_client_caps<D: DisplayHandler>(
    caps: &[CapabilitySet],
    display: &mut D,
) -> Result<NegotiatedCaps> {
    let mut surface_flags = CmdFlags::empty();
    let mut color_pointer_cache_size = 0u16;
    let mut pointer_cache_size = 0u16;

    for cap in caps {
        match cap {
            CapabilitySet::General(g) => {
                if !g.extra_flags.contains(GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED) {
                    return Err(Error::protocol("client lacks Fast-Path output support"));
                }
            }
            CapabilitySet::Bitmap(b) => {
                if !b.desktop_resize_flag {
                    debug!("Client disabled desktop resize flag");
                    continue;
                }
                let client_size = DesktopSize {
                    width: b.desktop_width,
                    height: b.desktop_height,
                };
                let server_size = display.request_initial_size(client_size).await;
                if client_size.width < server_size.width || client_size.height < server_size.height {
                    warn!(?client_size, ?server_size, "Client desktop smaller than server display");
                }
            }
            CapabilitySet::SurfaceCommands(s) => surface_flags = s.flags,
            CapabilitySet::Pointer(p) => {
                color_pointer_cache_size = p.color_pointer_cache_size;
                pointer_cache_size = p.pointer_cache_size;
            }
            _ => {}
        }
    }

    Ok(NegotiatedCaps {
        surface_flags,
        color_pointer_cache_size,
        pointer_cache_size,
    })
}

fn dispatch_incoming(
    action: Action,
    bytes: &[u8],
    input: &mut impl InputHandler,
    static_channels: &mut StaticChannelSet,
    io_channel_id: u16,
    user_channel_id: u16,
    display_suppressed: &watch::Sender<bool>,
    reply: &mut Vec<u8>,
) -> Result<bool> {
    match action {
        Action::FastPath => {
            dispatch_fastpath(decode::<FastPathInput>(bytes)?, input);
            Ok(false)
        }
        Action::X224 => handle_x224(
            bytes,
            input,
            static_channels,
            io_channel_id,
            user_channel_id,
            display_suppressed,
            reply,
        ),
    }
}

fn dispatch_fastpath(pdu: FastPathInput, input: &mut impl InputHandler) {
    for event in pdu.input_events().iter().copied() {
        match event {
            FastPathInputEvent::KeyboardEvent(flags, key) => input.keyboard((key, flags).into()),
            FastPathInputEvent::UnicodeKeyboardEvent(flags, key) => {
                input.keyboard((key, flags).into());
            }
            FastPathInputEvent::SyncEvent(flags) => input.keyboard(flags.into()),
            FastPathInputEvent::MouseEvent(mouse) => input.mouse(mouse.into()),
            FastPathInputEvent::MouseEventEx(mouse) => input.mouse(mouse.into()),
            FastPathInputEvent::MouseEventRel(mouse) => input.mouse(mouse.into()),
            FastPathInputEvent::QoeEvent(quality) => warn!(quality, "Received Fast-Path QoE"),
        }
    }
}

fn handle_x224(
    bytes: &[u8],
    input: &mut impl InputHandler,
    static_channels: &mut StaticChannelSet,
    io_channel_id: u16,
    user_channel_id: u16,
    display_suppressed: &watch::Sender<bool>,
    reply: &mut Vec<u8>,
) -> Result<bool> {
    match decode::<X224<McsMessage<'_>>>(bytes)?.0 {
        McsMessage::SendDataRequest(data) => {
            if data.channel_id == io_channel_id {
                return handle_io_channel_data(data, input, display_suppressed);
            }
            if let Some(svc) = static_channels.get_by_channel_id_mut(data.channel_id) {
                let responses = svc.process(&data.user_data)?;
                if !responses.is_empty() {
                    reply.extend_from_slice(&server_encode_svc_messages(
                        responses,
                        data.channel_id,
                        user_channel_id,
                    )?);
                }
            } else {
                debug!(channel_id = data.channel_id, "Ignoring PDU for unattached MCS channel");
            }
        }
        McsMessage::DisconnectProviderUltimatum(disconnect) => {
            debug!(reason = ?disconnect.reason, "Client sent DisconnectProviderUltimatum");
            return Ok(true);
        }
        other => warn!(?other, "Unexpected MCS message"),
    }
    Ok(false)
}

fn handle_io_channel_data(
    data: mcs::SendDataRequest<'_>,
    input: &mut impl InputHandler,
    display_suppressed: &watch::Sender<bool>,
) -> Result<bool> {
    let control = decode::<ShareControlHeader>(data.user_data.as_ref())?;
    match control.share_control_pdu {
        ShareControlPdu::Data(header) => match header.share_data_pdu {
            ShareDataPdu::Input(pdu) => dispatch_slowpath_input(pdu, input),
            ShareDataPdu::ShutdownRequest => return Ok(true),
            ShareDataPdu::SuppressOutput(pdu) => {
                let suppressed = pdu.desktop_rect.is_none();
                display_suppressed.send_if_modified(|s| {
                    if *s != suppressed {
                        *s = suppressed;
                        true
                    } else {
                        false
                    }
                });
            }
            ShareDataPdu::RefreshRectangle(_) => {
                display_suppressed.send_replace(false);
            }
            other => debug!(?other, "Ignoring ShareData PDU"),
        },
        other => warn!(?other, "Ignoring unexpected ShareControl PDU"),
    }
    Ok(false)
}

fn dispatch_slowpath_input(pdu: InputEventPdu, input: &mut impl InputHandler) {
    for event in pdu.0 {
        match event {
            InputEvent::ScanCode(key) => input.keyboard((key.key_code, key.flags).into()),
            InputEvent::Unicode(key) => input.keyboard((key.unicode_code, key.flags).into()),
            InputEvent::Sync(sync) => input.keyboard(sync.flags.into()),
            InputEvent::Mouse(mouse) => input.mouse(mouse.into()),
            InputEvent::MouseX(mouse) => input.mouse(mouse.into()),
            InputEvent::MouseRel(mouse) => input.mouse(mouse.into()),
            InputEvent::Unused(_) => {}
        }
    }
}
