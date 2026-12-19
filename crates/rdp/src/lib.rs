//! Multi-viewer RDP listener over `rdp-server`, EGFX (NVENC H.264 + ClearCodec), and Display Control.
mod avc444;
mod bitrate;
mod cliprdr;
mod cursor;
mod gfx;
mod h264;
pub mod input;
mod nvenc;
mod png_dib;
mod rdpsnd;
mod reconnect;
mod session;
mod streamer;
mod tls;
mod touch;

pub use streamer::{DEFAULT_RDP_LISTEN, RdpConfig, serve};

use anyhow::{Context, Result};
use bytes::Bytes;
use gfx::Graphics;
pub use h264::Encoder;
use ironrdp_displaycontrol::server::DisplayControlServer;
use rdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, ServerConfig,
    server::serve_connection_with_reconnect,
};
pub(crate) use session::SubmitFrame;
use session::{Cursor, Display, DisplayControl, Frame, Frames, Session};
pub use session::{EventHandler, RdpEvent};
use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroUsize},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
};
use tokio_rustls::TlsAcceptor;
use vvv_bridge_client::ViewerSeat;
use vvv_desktop::CursorImage;

pub struct Receiver {
    frames: watch::Sender<Option<Frame>>,
    next_seq: AtomicU64,
    cursor: watch::Sender<DisplayUpdate>,
    refresh_hz: Arc<AtomicU32>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    completion: watch::Receiver<Option<Result<(), String>>>,
}

#[derive(Clone)]
struct Peer {
    frames: Frames,
    cursor: Cursor,
    handler: EventHandler,
    refresh_hz: Arc<AtomicU32>,
    audio: vvv_desktop::AudioHub,
    seat: Option<Arc<ViewerSeat>>,
    mux: Option<(Arc<vvv_mux::Desktop>, reconnect::SharedSessions)>,
    // The bridge screen keeps a weak reference to the output.
    _output: Option<Arc<dyn vvv_bridge_client::DesktopOutput>>,
}

async fn serve_peer<S>(
    stream: S,
    server_config: Arc<ServerConfig>,
    source: Peer,
    managed: bool,
    encoder: Encoder,
    peer_label: impl std::fmt::Display,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tracing::info!("IronRDP peer {peer_label} connected");
    let Peer {
        frames: frame_rx,
        cursor: cursor_rx,
        handler,
        refresh_hz,
        audio,
        seat,
        mux,
        _output,
    } = source;
    let mut session = Session::new(seat, handler);
    let (cancel, cancelled) = oneshot::channel();
    let reconnect = mux.map(|(desktop, sessions)| {
        let connection = reconnect::Connection::new(sessions, desktop.controls.clone(), cancel);
        session.mux = Some(desktop);
        Box::new(connection) as Box<dyn rdp_server::acceptor::AutoReconnect>
    });
    struct Retire(Session);
    impl Drop for Retire {
        fn drop(&mut self) {
            self.0.retire();
        }
    }
    let _retire = Retire(session.clone());
    let size = frame_rx
        .borrow()
        .as_ref()
        .map(Frame::desktop_size)
        .unwrap_or(DesktopSize {
            width: 1280,
            height: 720,
        });
    let gfx = Graphics::new(encoder, refresh_hz);
    let display = Display {
        gfx: gfx.clone(),
        frames: frame_rx.clone(),
        cursor: cursor_rx.clone(),
        session: session.clone(),
        size: Arc::new(Mutex::new(size)),
        initial: true,
        managed,
        encoder,
    };
    let display_control = DisplayControl {
        session: session.clone(),
        encoder,
    };
    tokio::select! {
        Ok(()) = cancelled => tracing::info!("IronRDP peer {peer_label} reconnected"),
        _ = async {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if session.seat.is_none() || session.viewer.get().is_some() {
                std::future::pending::<()>().await;
            }
        } => (),
        res = serve_connection_with_reconnect(stream, &server_config, reconnect, session.clone(), display, |registry, ctx| {
            let snd_channels = ctx.channels.clone();
            let clip_channels = ctx.channels.clone();
            let clip_session = session.clone();
            gfx.attach(ctx.channels);
            registry.add_static_channel(rdpsnd::RdpsndServer::new(snd_channels, audio));
            registry.add_static_channel(cliprdr::CliprdrServer::new(clip_channels, clip_session));
            if let Some(channel) = touch::TouchChannel::server(&session) {
                registry.add_dynamic_channel(channel);
            }
            registry.add_dynamic_channel(gfx.dvc_bridge());
            registry.add_dynamic_channel(DisplayControlServer::new(Box::new(display_control)));
        }) => if let Err(error) = res {
            tracing::warn!("IronRDP peer {peer_label}: {error:#}");
        },
    }
}

async fn accept_loop(
    listener: std::net::TcpListener,
    mut server_config: ServerConfig,
    managed: bool,
    encoder: Encoder,
    stopped: impl std::future::Future,
    exclusive: bool,
    source: impl Fn() -> Result<Peer>,
) -> Result<()> {
    tokio::pin!(stopped);
    let listener = TcpListener::from_std(listener)?;
    let mut peers = tokio::task::JoinSet::new();
    let (stop, shutdown) = watch::channel(());
    server_config.shutdown = Some(shutdown);
    server_config.honor_client_desktop_size = managed.then_some(DesktopSize {
        width: 8192,
        height: 8192,
    });
    let server_config = Arc::new(server_config);
    loop {
        let (stream, peer) = tokio::select! {
            _ = &mut stopped => break,
            accepted = listener.accept() => accepted?,
            Some(_) = peers.join_next(), if !peers.is_empty() => continue,
        };
        if exclusive {
            peers.abort_all();
            while peers.join_next().await.is_some() {}
        }
        let server_config = server_config.clone();
        let source = source()?;
        peers.spawn(async move {
            if let Err(error) = stream.set_nodelay(true) {
                tracing::warn!("IronRDP peer {peer}: {error}");
                return;
            }
            set_notsent_lowat(&stream);
            serve_peer(stream, server_config, source, managed, encoder, peer).await;
        });
    }
    drop(listener);
    let _ = stop.send(());
    // Bound shutdown even if a peer is mid-handshake or stalled on a write.
    if tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while peers.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        peers.shutdown().await;
    }
    Ok(())
}

/// Cap unsent bytes in the kernel TCP send queue without disabling `SO_SNDBUF` autotuning.
#[cfg(target_os = "linux")]
fn set_notsent_lowat(stream: &tokio::net::TcpStream) {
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
        tracing::warn!("TCP_NOTSENT_LOWAT: {}", std::io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "linux"))]
fn set_notsent_lowat(_stream: &tokio::net::TcpStream) {}

/// Start an RDP listener on the current Tokio runtime using an ephemeral self-signed TLS certificate.
pub fn start_on(
    addr: SocketAddr,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    seat: Option<Arc<ViewerSeat>>,
) -> Result<Receiver> {
    let tls = tls::build_tls_acceptor()?;
    start_on_with_tls(addr, tls, handler, managed, encoder, seat)
}

/// Start an RDP listener on the current Tokio runtime using a caller-provided [`TlsAcceptor`].
pub fn start_on_with_tls(
    addr: SocketAddr,
    tls: TlsAcceptor,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    seat: Option<Arc<ViewerSeat>>,
) -> Result<Receiver> {
    start_on_with_audio(
        addr,
        tls,
        handler,
        managed,
        encoder,
        seat,
        vvv_desktop::AudioHub::new(),
    )
}

pub(crate) fn start_on_with_audio(
    addr: SocketAddr,
    tls: TlsAcceptor,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    seat: Option<Arc<ViewerSeat>>,
    audio: vvv_desktop::AudioHub,
) -> Result<Receiver> {
    let listener = std::net::TcpListener::bind(addr).context("bind RDP listener")?;
    listener.set_nonblocking(true)?;
    let (frames, frame_rx) = watch::channel::<Option<Frame>>(None);
    let (cursor, cursor_rx) = watch::channel(DisplayUpdate::DefaultPointer);
    let refresh_hz = Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ));
    let (stop, stopped) = oneshot::channel();
    let (done, completion) = watch::channel(None);
    let served_hz = refresh_hz.clone();
    let task = tokio::spawn(async move {
        let source = Peer {
            frames: frame_rx,
            cursor: cursor_rx,
            handler,
            refresh_hz: served_hz,
            audio,
            seat,
            mux: None,
            _output: None,
        };
        let result = accept_loop(
            listener,
            ServerConfig::new(tls),
            managed,
            encoder,
            stopped,
            source.seat.is_none(),
            move || Ok(source.clone()),
        )
        .await;
        let result = result.map_err(|error| {
            tracing::warn!("IronRDP listener: {error:#}");
            format!("{error:#}")
        });
        done.send_replace(Some(result));
    });
    Ok(Receiver {
        frames,
        next_seq: AtomicU64::new(1),
        cursor,
        refresh_hz,
        stop: Some(stop),
        task: Some(task),
        completion,
    })
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Receiver {
    fn channels() -> Self {
        Self {
            frames: watch::channel(None).0,
            next_seq: AtomicU64::new(1),
            cursor: watch::channel(DisplayUpdate::DefaultPointer).0,
            refresh_hz: Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ)),
            stop: None,
            task: None,
            completion: watch::channel(None).1,
        }
    }

    /// Updates the refresh-rate hint (clamped to [`MIN_REFRESH_HZ..=MAX_REFRESH_HZ`](vvv_desktop::MAX_REFRESH_HZ))
    /// used when configuring or reconfiguring the NVENC H.264 stream.
    pub fn set_refresh_hz(&self, hz: u32) {
        self.refresh_hz.store(
            hz.clamp(vvv_desktop::MIN_REFRESH_HZ, vvv_desktop::MAX_REFRESH_HZ),
            Ordering::Release,
        );
    }

    /// Observe listener termination, including a worker that exits before reporting.
    /// Individual peer disconnects do not end the listener.
    pub async fn finished(&self) -> Result<()> {
        let mut completion = self.completion.clone();
        let status = completion
            .wait_for(Option::is_some)
            .await
            .context("RDP worker exited without reporting completion")?;
        status.as_ref().unwrap().clone().map_err(anyhow::Error::msg)
    }

    pub fn shared_gpu_frame(&self, buffer: Arc<cuda_scanout::buffer::DmabufBuffer>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        self.frames.send_replace(Some(Frame::Gpu(seq, buffer)));
    }

    pub fn frame(&self, w: u32, h: u32, stride: u32, bytes: Bytes) {
        if w == 0
            || h == 0
            || w > 8192
            || h > 8192
            || stride < w * 4
            || bytes.len() < stride as usize * (h as usize - 1) + w as usize * 4
        {
            return;
        }
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        self.frames.send_replace(Some(Frame::Bitmap(
            seq,
            BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(w as u16).unwrap(),
                height: NonZeroU16::new(h as u16).unwrap(),
                format: PixelFormat::BgrX32,
                data: bytes,
                stride: NonZeroUsize::new(stride as usize).unwrap(),
            },
        )));
    }

    pub fn refresh_views(&self) {
        self.frames.send_modify(|_| {});
    }

    pub fn cursor(&self, image: Option<&CursorImage>) {
        let next = cursor::to_display_update(image);
        self.cursor.send_if_modified(|previous| {
            if cursor::same_pointer(previous, &next) {
                return false;
            }
            *previous = next;
            true
        });
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use ironrdp_pdu::rdp::{client_info::ClientAutoReconnect, session_info::ServerAutoReconnect};
    use rdp_server::{InputHandler as _, KeyboardEvent, MouseButton, MouseEvent};
    use tokio_rustls::rustls;

    fn test_receiver() -> (Receiver, watch::Receiver<DisplayUpdate>) {
        let rx = Receiver::channels();
        let cursor_rx = rx.cursor.subscribe();
        (rx, cursor_rx)
    }

    #[tokio::test]
    async fn reports_worker_failure_even_to_a_late_observer() {
        let (done, completion) = watch::channel(None);
        let mut receiver = Receiver {
            frames: watch::channel(None).0,
            next_seq: AtomicU64::new(1),
            cursor: watch::channel(DisplayUpdate::DefaultPointer).0,
            refresh_hz: Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ)),
            stop: None,
            task: None,
            completion,
        };
        done.send_replace(Some(Err("accept failed".into())));
        drop(done);
        assert_eq!(
            receiver.finished().await.unwrap_err().to_string(),
            "accept failed"
        );

        let (done, completion) = watch::channel(None);
        receiver.completion = completion;
        drop(done);
        assert!(
            receiver
                .finished()
                .await
                .unwrap_err()
                .to_string()
                .contains("without reporting")
        );
    }

    #[test]
    fn receiver_cursor_deduplicates_including_hotspot() {
        let (receiver, mut cursor_rx) = test_receiver();

        receiver.cursor(None);
        assert!(matches!(
            &*cursor_rx.borrow_and_update(),
            DisplayUpdate::HidePointer
        ));

        let img = CursorImage {
            serial: 1,
            width: 32,
            height: 32,
            hotspot: (4, 8),
            pixels: vec![0xff_33_22_11; 32 * 32],
        };
        receiver.cursor(Some(&img));
        assert!(matches!(
            &*cursor_rx.borrow_and_update(),
            DisplayUpdate::ColorPointer(cp) if (cp.hot_x, cp.hot_y) == (4, 8)
        ));

        // Identical image and hotspot does not notify again.
        assert!(!cursor_rx.has_changed().unwrap());
        receiver.cursor(Some(&img));
        assert!(!cursor_rx.has_changed().unwrap());

        // Same pixels with a different hotspot DOES notify.
        let mut shifted = img;
        shifted.hotspot = (10, 8);
        receiver.cursor(Some(&shifted));
        assert!(cursor_rx.has_changed().unwrap());
        assert!(matches!(
            &*cursor_rx.borrow_and_update(),
            DisplayUpdate::ColorPointer(cp) if (cp.hot_x, cp.hot_y) == (10, 8)
        ));
    }

    #[test]
    fn session_input_and_viewer_seat_gating_and_takeover() {
        let events = Arc::new(Mutex::new(Vec::<RdpEvent>::new()));
        let ev_log = events.clone();
        let handler: EventHandler = Arc::new(move |e| {
            ev_log.lock().unwrap().push(e);
        });
        let seat = Arc::new(ViewerSeat::default());

        let mut session = Session::new(Some(seat.clone()), handler.clone());
        // Inactive session drops input until activate().
        session.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        assert!(events.lock().unwrap().is_empty());

        session.activate();
        assert_eq!(seat.subscribe().borrow().status(), None); // 1 member -> no observer yet
        session.keyboard(KeyboardEvent::Pressed {
            code: 0x1c,
            extended: true,
        });
        session.keyboard(KeyboardEvent::UnicodePressed(u16::from(b'x')));
        session.mouse(MouseEvent::Button {
            x: 20,
            y: 20,
            button: MouseButton::Left,
            pressed: true,
        });
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[
                RdpEvent::Key {
                    code: 0x1c,
                    extended: true,
                    down: true,
                },
                RdpEvent::Unicode(u16::from(b'x')),
                RdpEvent::Move { x: 20, y: 20 },
                RdpEvent::Button {
                    code: 272,
                    down: true,
                },
            ]
        );
        events.lock().unwrap().clear();

        // Second session joins as observer: normal input/buttons outside hit rect are gated.
        let mut observer = Session::new(Some(seat.clone()), handler);
        observer.activate();
        observer.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        observer.mouse(MouseEvent::Button {
            x: 300,
            y: 300,
            button: MouseButton::Left,
            pressed: true,
        });
        observer.mouse(MouseEvent::Button {
            x: 300,
            y: 300,
            button: MouseButton::Left,
            pressed: false,
        });
        assert!(events.lock().unwrap().is_empty());

        // Clicking inside TAKE CONTROL triggers handoff (Reset on old primary), then next click goes through.
        observer.mouse(MouseEvent::Button {
            x: 20,
            y: 20,
            button: MouseButton::Left,
            pressed: true,
        });
        assert!(events.lock().unwrap().contains(&RdpEvent::Reset));
        events.lock().unwrap().clear();
        observer.mouse(MouseEvent::Button {
            x: 20,
            y: 20,
            button: MouseButton::Left,
            pressed: false,
        });
        observer.keyboard(KeyboardEvent::Pressed {
            code: 0x1e,
            extended: false,
        });
        assert!(events.lock().unwrap().contains(&RdpEvent::Key {
            code: 0x1e,
            extended: false,
            down: true,
        }));

        session.retire();
        observer.retire();
        assert!(seat.subscribe().borrow().status().is_none());
    }

    #[tokio::test]
    async fn serve_peer_duplex_tls_handshake_and_clean_eof_retires_viewer() {
        duplex_peer(Client::Direct).await;
    }

    #[tokio::test]
    async fn mux_disconnect_sends_user_requested_pdus_before_tls_eof() {
        tokio::time::timeout(std::time::Duration::from_secs(5), duplex_peer(Client::Mux))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mux_cookie_reconnects_without_password_and_disconnect_invalidates_it() {
        use rdp_server::acceptor::AutoReconnect;
        let sessions = reconnect::SharedSessions::default();
        let connect = |cookie| {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                duplex_peer(Client::Auto(sessions.clone(), cookie)),
            )
        };
        let first = connect(None).await.unwrap().unwrap();
        let second = connect(Some(first.clone())).await.unwrap().unwrap();
        assert_eq!(first.logon_id, second.logon_id);
        assert_ne!(first.random_bits, second.random_bits);
        let mut retry = reconnect::Connection::new(sessions, Arc::default(), oneshot::channel().0);
        assert!(!retry.try_resume(&ClientAutoReconnect::from_server_cookie(&second)));
    }

    enum Client {
        Direct,
        Mux,
        Auto(reconnect::SharedSessions, Option<ServerAutoReconnect>),
    }

    async fn duplex_peer(client: Client) -> Option<ServerAutoReconnect> {
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_pdu::find_size;
        use ironrdp_pdu::gcc::{
            ClientCoreData, ClientCoreOptionalData, ClientEarlyCapabilityFlags, ClientGccBlocks,
            ClientNetworkData, ClientSecurityData, ColorDepth, ConnectionType, EncryptionMethod,
            HighColorDepth, KeyboardType, RdpVersion, SecureAccessSequence, SupportedColorDepths,
        };
        use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
        use ironrdp_pdu::mcs::{
            AttachUserConfirm, AttachUserRequest, ConnectInitial, ConnectResponse, ErectDomainPdu,
            SendDataRequest,
        };
        use ironrdp_pdu::nego::{
            ConnectionConfirm, ConnectionRequest, RequestFlags, SecurityProtocol,
        };
        use ironrdp_pdu::rdp::ClientInfoPdu;
        use ironrdp_pdu::rdp::capability_sets::{
            Bitmap, BitmapDrawingFlags, CapabilitySet, ClientConfirmActive, DemandActive, General,
            GeneralExtraFlags,
        };
        use ironrdp_pdu::rdp::client_info::{
            AddressFamily, ClientInfo, ClientInfoFlags, CompressionType, Credentials,
            ExtendedClientInfo, ExtendedClientOptionalInfo,
        };
        use ironrdp_pdu::rdp::finalization_messages::{
            ControlAction, ControlPdu, FontPdu, SynchronizePdu,
        };
        use ironrdp_pdu::rdp::headers::{
            BasicSecurityHeader, BasicSecurityHeaderFlags, CompressionFlags, ShareControlHeader,
            ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
        };
        use ironrdp_pdu::x224::{X224, X224Data};
        use std::borrow::Cow;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn read_tpkt<S: tokio::io::AsyncRead + Unpin>(
            stream: &mut S,
            buf: &mut bytes::BytesMut,
        ) -> bytes::BytesMut {
            loop {
                if let Some(info) = find_size(buf).unwrap()
                    && buf.len() >= info.length
                {
                    return buf.split_to(info.length);
                }
                let n = stream.read_buf(buf).await.unwrap();
                assert!(n > 0, "unexpected EOF waiting for server PDU");
            }
        }

        fn send_data<T: ironrdp_core::Encode>(user: u16, io: u16, msg: &T) -> Vec<u8> {
            let user_data = encode_vec(msg).unwrap();
            encode_vec(&X224(SendDataRequest {
                initiator_id: user,
                channel_id: io,
                user_data: Cow::Owned(user_data),
            }))
            .unwrap()
        }

        fn wrap_share_data(io: u16, pdu: ShareDataPdu) -> ShareControlHeader {
            ShareControlHeader {
                share_id: 0,
                pdu_source: io,
                share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
                    share_data_pdu: pdu,
                    stream_priority: StreamPriority::Medium,
                    compression_flags: CompressionFlags::empty(),
                    compression_type: CompressionType::K8,
                }),
            }
        }

        let (cert, acceptor) = tls::generate_self_signed_tls().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client_cfg =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

        let (server_io, mut client_io) = tokio::io::duplex(256 * 1024);
        let (_frame_tx, frame_rx) = watch::channel(None);
        let (_cursor_tx, cursor_rx) = watch::channel(DisplayUpdate::DefaultPointer);
        let events = Arc::new(Mutex::new(Vec::<RdpEvent>::new()));
        let ev_tx = events.clone();
        let handler: EventHandler = Arc::new(move |e| {
            ev_tx.lock().unwrap().push(e);
        });
        let seat = Arc::new(ViewerSeat::default());
        let mut server_cfg = ServerConfig::new(acceptor);
        let auto = matches!(client, Client::Auto(..));
        let mux_disconnect = !matches!(client, Client::Direct);
        let (sessions, cookie) = match client {
            Client::Auto(sessions, cookie) => (sessions, cookie),
            _ => (Arc::default(), None),
        };
        let mux = mux_disconnect.then(|| {
            server_cfg.check_login =
                Some(|u, p| u == vvv_mux::DEV_USER && p == vvv_mux::DEV_PASSWORD);
            (
                Arc::new(vvv_mux::Desktop::new(vvv_mux::Mux::new(|| Ok(vec![])))),
                sessions,
            )
        });
        let peer_handle = tokio::spawn(serve_peer(
            server_io,
            Arc::new(server_cfg),
            Peer {
                frames: frame_rx,
                cursor: cursor_rx,
                handler,
                refresh_hz: Arc::new(AtomicU32::new(60)),
                audio: vvv_desktop::AudioHub::new(),
                seat: Some(seat.clone()),
                mux,
                _output: None,
            },
            false,
            Encoder::ClearCodec,
            "duplex-test",
        ));

        // 1. X.224 Connection Request / Confirm before TLS upgrade.
        let req = encode_vec(&X224(ConnectionRequest {
            nego_data: None,
            flags: RequestFlags::empty(),
            protocol: SecurityProtocol::SSL,
            correlation_info: None,
        }))
        .unwrap();
        client_io.write_all(&req).await.unwrap();
        let mut rbuf = bytes::BytesMut::with_capacity(8192);
        let resp = read_tpkt(&mut client_io, &mut rbuf).await;
        assert!(matches!(
            decode::<X224<ConnectionConfirm>>(&resp).unwrap().0,
            ConnectionConfirm::Response { .. }
        ));
        assert!(rbuf.is_empty());

        // 2. TLS upgrade.
        let server_name = rustls::pki_types::ServerName::try_from("vvv-streamer").unwrap();
        let mut tls = connector.connect(server_name, client_io).await.unwrap();

        // 3. MCS ConnectInitial / ErectDomain / AttachUser (SKIP_CHANNELJOIN).
        let gcc = ClientGccBlocks {
            core: ClientCoreData {
                version: RdpVersion::V5_PLUS,
                desktop_width: 800,
                desktop_height: 600,
                color_depth: ColorDepth::Bpp24,
                sec_access_sequence: SecureAccessSequence::Del,
                keyboard_layout: 0x0409,
                client_build: 2600,
                client_name: "duplex".into(),
                keyboard_type: KeyboardType::IBM_ENHANCED,
                keyboard_subtype: 0,
                keyboard_functional_keys_count: 12,
                ime_file_name: String::new(),
                optional_data: ClientCoreOptionalData {
                    post_beta2_color_depth: Some(ColorDepth::Bpp24),
                    client_product_id: Some(1),
                    serial_number: Some(0),
                    high_color_depth: Some(HighColorDepth::Bpp24),
                    supported_color_depths: Some(SupportedColorDepths::BPP24),
                    early_capability_flags: Some(
                        ClientEarlyCapabilityFlags::SUPPORT_ERR_INFO_PDU
                            | ClientEarlyCapabilityFlags::SUPPORT_MONITOR_LAYOUT_PDU
                            | ClientEarlyCapabilityFlags::SUPPORT_SKIP_CHANNELJOIN,
                    ),
                    dig_product_id: Some(String::new()),
                    connection_type: Some(ConnectionType::Lan),
                    server_selected_protocol: Some(SecurityProtocol::SSL),
                    desktop_physical_width: None,
                    desktop_physical_height: None,
                    desktop_orientation: None,
                    desktop_scale_factor: None,
                    device_scale_factor: None,
                },
            },
            security: ClientSecurityData {
                encryption_methods: EncryptionMethod::empty(),
                ext_encryption_methods: 0,
            },
            network: Some(ClientNetworkData { channels: vec![] }),
            cluster: None,
            monitor: None,
            message_channel: None,
            multi_transport_channel: None,
            monitor_extended: None,
        };
        let init = encode_vec(&X224(X224Data {
            data: Cow::Owned(encode_vec(&ConnectInitial::with_gcc_blocks(gcc).unwrap()).unwrap()),
        }))
        .unwrap();
        tls.write_all(&init).await.unwrap();
        let conn_resp_raw = read_tpkt(&mut tls, &mut rbuf).await;
        let conn_resp_x224 = decode::<X224<X224Data<'_>>>(&conn_resp_raw).unwrap().0;
        let gcc_resp = decode::<ConnectResponse>(conn_resp_x224.data.as_ref())
            .unwrap()
            .conference_create_response
            .into_gcc_blocks();
        let io_ch = gcc_resp.network.io_channel;

        tls.write_all(
            &encode_vec(&X224(ErectDomainPdu {
                sub_height: 0,
                sub_interval: 0,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        tls.write_all(&encode_vec(&X224(AttachUserRequest)).unwrap())
            .await
            .unwrap();
        let attach_raw = read_tpkt(&mut tls, &mut rbuf).await;
        let user_id = decode::<X224<AttachUserConfirm>>(&attach_raw)
            .unwrap()
            .0
            .initiator_id;

        // 4. ClientInfo -> read server License/DemandActive/MonitorLayout -> ConfirmActive + Finalization.
        let info = ClientInfoPdu {
            security_header: BasicSecurityHeader {
                flags: BasicSecurityHeaderFlags::INFO_PKT,
            },
            client_info: ClientInfo {
                credentials: Credentials {
                    username: vvv_mux::DEV_USER.into(),
                    password: if cookie.is_some() {
                        String::new()
                    } else {
                        vvv_mux::DEV_PASSWORD.into()
                    },
                    domain: None,
                },
                code_page: 0,
                flags: ClientInfoFlags::UNICODE,
                compression_type: CompressionType::K8,
                alternate_shell: String::new(),
                work_dir: String::new(),
                extra_info: ExtendedClientInfo {
                    address_family: AddressFamily::INET,
                    address: "127.0.0.1".into(),
                    dir: String::new(),
                    optional_data: cookie.as_ref().map_or_else(
                        ExtendedClientOptionalInfo::default,
                        |c| {
                            ExtendedClientOptionalInfo::builder()
                                .timezone(Default::default())
                                .session_id(0)
                                .performance_flags(Default::default())
                                .reconnect_cookie(
                                    ClientAutoReconnect::from_server_cookie(c).to_bytes(),
                                )
                                .build()
                        },
                    ),
                },
            },
        };
        tls.write_all(&send_data(user_id, io_ch, &info))
            .await
            .unwrap();
        for _ in 0..3 {
            let _ = read_tpkt(&mut tls, &mut rbuf).await;
        }
        let mut extra_flags = GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED;
        if auto {
            extra_flags |= GeneralExtraFlags::AUTORECONNECT_SUPPORTED;
        }
        let confirm = ShareControlHeader {
            share_id: 0,
            pdu_source: io_ch,
            share_control_pdu: ShareControlPdu::ClientConfirmActive(ClientConfirmActive {
                originator_id: 1002,
                pdu: DemandActive {
                    source_descriptor: String::new(),
                    capability_sets: vec![
                        CapabilitySet::General(General {
                            extra_flags,
                            ..Default::default()
                        }),
                        CapabilitySet::Bitmap(Bitmap {
                            pref_bits_per_pix: 32,
                            desktop_width: 1280,
                            desktop_height: 720,
                            desktop_resize_flag: true,
                            drawing_flags: BitmapDrawingFlags::empty(),
                        }),
                    ],
                },
            }),
        };
        tls.write_all(&send_data(user_id, io_ch, &confirm))
            .await
            .unwrap();
        for pdu in [
            ShareDataPdu::Synchronize(SynchronizePdu {
                target_user_id: user_id,
            }),
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::Cooperate,
                grant_id: 0,
                control_id: 0,
            }),
            ShareDataPdu::Control(ControlPdu {
                action: ControlAction::RequestControl,
                grant_id: 0,
                control_id: 0,
            }),
            ShareDataPdu::FontList(FontPdu::default()),
        ] {
            tls.write_all(&send_data(user_id, io_ch, &wrap_share_data(io_ch, pdu)))
                .await
                .unwrap();
        }
        for _ in 0..4 {
            let _ = read_tpkt(&mut tls, &mut rbuf).await;
        }

        let mut issued = None;
        if auto {
            use ironrdp_pdu::mcs::SendDataIndication;
            use ironrdp_pdu::rdp::session_info::InfoData;
            let packet = read_tpkt(&mut tls, &mut rbuf).await;
            let ind = decode::<X224<SendDataIndication<'_>>>(&packet).unwrap().0;
            let header = decode::<ShareControlHeader>(&ind.user_data).unwrap();
            let ShareControlPdu::Data(data) = header.share_control_pdu else {
                panic!("expected data")
            };
            let ShareDataPdu::SaveSessionInfo(info) = data.share_data_pdu else {
                panic!("expected Save Session Info")
            };
            let InfoData::LogonExtended(logon) = info.info_data else {
                panic!("expected extended logon")
            };
            issued = logon.auto_reconnect;
            if cookie.is_none() {
                // Drop the transport on the first connection. On the next,
                // use the grid's explicit Disconnect action instead.
                drop(tls);
                peer_handle.await.unwrap();
                return issued;
            }
        }

        if mux_disconnect {
            use ironrdp_pdu::mcs::{
                DisconnectProviderUltimatum, DisconnectReason, SendDataIndication,
            };
            use ironrdp_pdu::rdp::server_error_info::{
                ErrorInfo, ProtocolIndependentCode, ServerSetErrorInfoPdu,
            };
            let keys = FastPathInput::new(vec![
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x0f),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x0f),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1c),
            ])
            .unwrap();
            tls.write_all(&encode_vec(&keys).unwrap()).await.unwrap();
            let info = loop {
                let packet = read_tpkt(&mut tls, &mut rbuf).await;
                // Skip FastPath cursor updates.
                if packet[0] == 3 {
                    break packet;
                }
            };
            let ind = decode::<X224<SendDataIndication<'_>>>(&info).unwrap().0;
            let header = decode::<ShareControlHeader>(&ind.user_data).unwrap();
            let ShareControlPdu::Data(data) = header.share_control_pdu else {
                panic!("expected data")
            };
            assert_eq!(
                data.share_data_pdu,
                ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(
                    ErrorInfo::ProtocolIndependentCode(
                        ProtocolIndependentCode::RpcInitiatedDisconnectByuser
                    )
                ))
            );
            let end = read_tpkt(&mut tls, &mut rbuf).await;
            assert_eq!(
                decode::<X224<DisconnectProviderUltimatum>>(&end)
                    .unwrap()
                    .0
                    .reason,
                DisconnectReason::UserRequested
            );
            assert!(rbuf.is_empty());
            assert_eq!(tls.read(&mut [0u8; 1]).await.unwrap(), 0);
            peer_handle.await.unwrap();
            assert!(
                !events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, RdpEvent::Key { .. }))
            );
            return issued;
        }

        // Send a FastPath key event and verify EventHandler receives RdpEvent::Key.
        let fp = FastPathInput::new(vec![FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            0x1e,
        )])
        .unwrap();
        tls.write_all(&encode_vec(&fp).unwrap()).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if events.lock().unwrap().contains(&RdpEvent::Key {
                    code: 0x1e,
                    extended: false,
                    down: true,
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(tls);

        tokio::time::timeout(std::time::Duration::from_secs(2), peer_handle)
            .await
            .unwrap()
            .unwrap();
        // Viewer retired on exit -> seat resets old primary.
        assert!(events.lock().unwrap().contains(&RdpEvent::Reset));
        None
    }
}
