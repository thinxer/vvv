pub mod input;
pub use vvv_session::{Viewer, ViewerSeat, Views};
mod avc444;
mod bitrate;
mod gfx;
mod h264;
mod nvenc;
use anyhow::{Context, Result};
use bytes::Bytes;
use gfx::{Graphics, Submission};
pub use h264::Encoder;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_displaycontrol::server::{DisplayControlHandler, DisplayControlServer};
use rdp_server::*;
use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroUsize},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    thread,
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
};
use tokio_rustls::{TlsAcceptor, rustls};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Event {
    Reset,
    Key,
    Unicode,
    Move,
    Button,
    Wheel,
    Resize,
    Relative,
    /// Horizontal right and vertical up, in 1/120 detent units.
    Wheel120,
}

#[derive(Clone)]
struct Session {
    seat: Option<Arc<ViewerSeat>>,
    viewer: Arc<std::sync::OnceLock<Viewer>>,
    pointer: Arc<Mutex<(i32, i32)>>,
    target: Arc<Mutex<Option<EventHandler>>>,
}

impl Session {
    fn layout(&self, layout: vvv_desktop::DisplayLayout) -> bool {
        let target = self.target.lock().unwrap();
        let Some(handler) = target.as_ref() else {
            return false;
        };
        eprintln!("RDP display {layout:?}");
        if self.seat.is_some() {
            return self.viewer.get().is_some_and(|v| v.layout(layout));
        }
        let (w, h) = layout.backing;
        handler(Event::Resize, w.into(), h.into());
        true
    }

    fn activate(&self) {
        if let Some(seat) = &self.seat {
            let target = self.target.lock().unwrap();
            if let Some(handler) = target.as_ref() {
                self.viewer.get_or_init(|| {
                    let release = handler.clone();
                    let resize = handler.clone();
                    seat.join(
                        "RDP",
                        move || release(Event::Reset, 0, 0),
                        move |layout| resize(Event::Resize, layout.backing.0.into(), layout.backing.1.into()),
                    )
                });
            }
        }
    }
    fn emit(&self, event: Event, a: i32, b: i32) {
        self.dispatch(event, a, b);
    }
    fn dispatch(&self, event: Event, a: i32, b: i32) -> bool {
        let target = self.target.lock().unwrap();
        let Some(handler) = target.as_ref() else {
            return false;
        };
        if self.seat.is_none() {
            handler(event, a, b);
            return true;
        }
        let Some(viewer) = self.viewer.get() else {
            return false;
        };
        match event {
            Event::Move => {
                *self.pointer.lock().unwrap() = (a, b);
                viewer.input(|| handler(event, a, b)).is_some()
            }
            Event::Relative => {
                let mut pos = self.pointer.lock().unwrap();
                *pos = (
                    pos.0.saturating_add(a).max(0),
                    pos.1.saturating_add(b).max(0),
                );
                viewer.input(|| handler(event, a, b)).is_some()
            }
            Event::Button => {
                let mask = 1 << (a - 272);
                viewer
                    .pointer(
                        mask,
                        if b != 0 { mask } else { 0 },
                        *self.pointer.lock().unwrap(),
                        || handler(event, a, b),
                    )
                    .is_some()
            }
            _ => viewer.input(|| handler(event, a, b)).is_some(),
        }
    }
    fn button(&self, button: MouseButton, pressed: bool) {
        let code = match button {
            MouseButton::Left => 272,
            MouseButton::Right => 273,
            MouseButton::Middle => 274,
            MouseButton::X1 => 275,
            MouseButton::X2 => 276,
            _ => return,
        };
        self.emit(Event::Button, code, i32::from(pressed));
    }

    fn retire(&self) {
        if let Some(handler) = self.target.lock().unwrap().take() {
            if let Some(viewer) = self.viewer.get() {
                viewer.leave();
            } else if self.seat.is_none() {
                handler(Event::Reset, 0, 0);
            }
        }
    }
}

impl InputHandler for Session {
    fn keyboard(&mut self, event: KeyboardEvent) {
        use KeyboardEvent::*;
        match event {
            Pressed { code, extended } | Released { code, extended } => self.emit(
                Event::Key,
                i32::from(code) | (i32::from(extended) << 8),
                i32::from(matches!(event, Pressed { .. })),
            ),
            UnicodePressed(ch) => self.emit(Event::Unicode, ch.into(), 0),
            UnicodeReleased(_) => (),
            Synchronize(_) => self.emit(Event::Reset, 0, 0),
        }
    }
    fn mouse(&mut self, event: MouseEvent) {
        use MouseEvent::*;
        match event {
            Move { x, y } => self.emit(Event::Move, x.into(), y.into()),
            RelMove { x, y } => self.emit(Event::Relative, x, y),
            VerticalScroll { value } => self.emit(Event::Wheel120, 0, value.into()),
            HorizontalScroll { value } => self.emit(Event::Wheel120, value.into(), 0),
            Scroll { x, y } => self.emit(Event::Wheel120, x, y),
            Button {
                x,
                y,
                button,
                pressed,
            } => {
                self.emit(Event::Move, x.into(), y.into());
                self.button(button, pressed);
            }
            ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                self.emit(Event::Relative, x, y);
                self.button(button, pressed);
            }
            _ => (),
        }
    }
}

#[derive(Clone)]
enum Frame {
    Bitmap(u64, BitmapUpdate),
    Gpu(u64, Arc<cuda_scanout::buffer::DmabufBuffer>),
}
impl Frame {
    fn seq(&self) -> u64 {
        match self {
            Self::Bitmap(seq, _) | Self::Gpu(seq, _) => *seq,
        }
    }
    fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Bitmap(_, f) => (f.width.get(), f.height.get()),
            Self::Gpu(_, f) => (f.width as u16, f.height as u16),
        }
    }
}

pub(crate) enum SubmitFrame<'a> {
    Gpu(&'a cuda_scanout::buffer::DmabufBuffer),
    Observer(&'a cuda_scanout::overlay::ObserverCanvas),
    Bitmap(&'a BitmapUpdate),
}
impl SubmitFrame<'_> {
    fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Gpu(b) => (b.width as u16, b.height as u16),
            Self::Observer(c) => c.size(),
            Self::Bitmap(b) => (b.width.get(), b.height.get()),
        }
    }
    pub(crate) fn is_gpu(&self) -> bool {
        matches!(self, Self::Gpu(_) | Self::Observer(_))
    }
    pub(crate) fn bitmap(&self) -> Result<BitmapUpdate> {
        match self {
            Self::Bitmap(f) => Ok((*f).clone()),
            Self::Gpu(b) => b.with_read(|g| BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(b.width as u16).unwrap(),
                height: NonZeroU16::new(b.height as u16).unwrap(),
                stride: NonZeroUsize::new(g.stride).unwrap(),
                format: PixelFormat::BgrX32,
                data: bytes::Bytes::copy_from_slice(g.bytes()),
            }),
            Self::Observer(c) => {
                let (w, h) = c.size();
                Ok(BitmapUpdate {
                    x: 0,
                    y: 0,
                    width: NonZeroU16::new(w).unwrap(),
                    height: NonZeroU16::new(h).unwrap(),
                    stride: NonZeroUsize::new(usize::from(w) * 4).unwrap(),
                    format: PixelFormat::BgrX32,
                    data: c.read_bgra()?.into(),
                })
            }
        }
    }
}
type Frames = watch::Receiver<Option<Frame>>;
type Cursor = watch::Receiver<DisplayUpdate>;
fn frame_size(f: &Frame) -> DesktopSize {
    DesktopSize {
        width: f.dimensions().0,
        height: f.dimensions().1,
    }
}

fn align_guest_size(encoder: Encoder, width: u16, height: u16) -> DesktopSize {
    // At the u16 limit use the closest representable even dimension.
    let align = |value: u16| {
        if encoder != Encoder::ClearCodec {
            value.saturating_add(1) & !1
        } else {
            value
        }
    };
    DesktopSize {
        width: align(width),
        height: align(height),
    }
}

struct Display {
    frames: Frames,
    cursor: Cursor,
    session: Session,
    gfx: Graphics,
    size: Arc<Mutex<DesktopSize>>,
    initial: bool,
    managed: bool,
    encoder: Encoder,
}

struct DisplayControl {
    session: Session,
    encoder: Encoder,
}

impl DisplayControlHandler for DisplayControl {
    fn monitor_layout(&self, layout: DisplayControlMonitorLayout) {
        if let Some(primary) = layout.monitors().iter().find(|m| m.is_primary()) {
            let (w, h) = primary.dimensions();
            if let (Ok(w), Ok(h)) = (u16::try_from(w), u16::try_from(h)) {
                let size = align_guest_size(self.encoder, w, h);
                self.session.layout(vvv_desktop::DisplayLayout::from_rdp(
                    (size.width, size.height),
                    primary.device_scale_factor().and(primary.desktop_scale_factor()),
                ));
            }
        }
    }
}
type SentKey = (u64, Option<((u16, u16), Option<(u64, (i32, i32))>)>);

fn make_bitmap(w: u16, h: u16, stride: usize, data: bytes::Bytes) -> Result<BitmapUpdate> {
    Ok(BitmapUpdate {
        x: 0,
        y: 0,
        width: w.try_into()?,
        height: h.try_into()?,
        stride: stride.try_into()?,
        data,
        format: PixelFormat::BgrX32,
    })
}

struct Updates {
    session: Session,
    observer_canvas: Option<cuda_scanout::overlay::ObserverCanvas>,
    observer_bitmap: Option<(SentKey, BitmapUpdate)>,
    observer_fitted_key: Option<SentKey>,
    observing: bool,
    gfx: Graphics,
    gfx_ready: bool,
    retry_frame: bool,
    startup_resize_deadline: Option<tokio::time::Instant>,
    last_sent_key: Option<SentKey>,
    last_clearcodec_bitmap: Option<BitmapUpdate>,
    select_cursor: bool,
    frames: Frames,
    cursor: Cursor,
    size: Arc<Mutex<DesktopSize>>,
}

impl DisplayUpdates for Updates {
    async fn next_update(&mut self) -> rdp_server::Result<Option<DisplayUpdate>> {
        if std::mem::take(&mut self.select_cursor) {
            return Ok(Some(DisplayUpdate::CachedPointer(0)));
        }
        loop {
            tokio::select! {
                _ = async {
                    if let Some(deadline) = self.startup_resize_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.startup_resize_deadline = None;
                    self.frames.mark_changed();
                }
                changed = self.cursor.changed() => {
                    if changed.is_err() { return Ok(None); }
                    let shape = self.cursor.borrow_and_update().clone();
                    if self.session.viewer.get().is_some_and(Viewer::observing) {
                        return Ok(Some(DisplayUpdate::DefaultPointer));
                    }
                    self.select_cursor = matches!(shape, DisplayUpdate::ColorPointer(_));
                    return Ok(Some(shape))
                }
                _ = self.gfx.wake.notified() => {
                    let ready = self.gfx.ready();
                    if ready { self.startup_resize_deadline = None; }
                    if ready != self.gfx_ready {
                        self.last_sent_key = None;
                        self.last_clearcodec_bitmap = None;
                    }
                    if ready != self.gfx_ready || self.retry_frame {
                        self.frames.mark_changed();
                    }
                    self.gfx_ready = ready;
                }
                changed = self.frames.changed() => {
                    if changed.is_err() { return Ok(None); }
                    let latest = self.frames.borrow_and_update().clone();
                    if let Some(frame) = latest {
                        let observing = self.session.viewer.get().is_some_and(Viewer::observing);
                        if self.observing != observing {
                            self.observing = observing;
                            self.cursor.mark_changed();
                        }
                        let canvas = self.session.viewer.get().and_then(|v| v.canvas(frame.dimensions()));
                        let cursor = if canvas.is_some() {
                            self.session.seat.as_ref().filter(|_| observing)
                                .and_then(|s| s.observer_cursor.lock().unwrap().clone())
                        } else {
                            None
                        };
                        let key: SentKey = (
                            frame.seq(),
                            canvas.map(|c| (c, cursor.as_ref().map(|cur| cur.key()))),
                        );
                        if self.last_sent_key.as_ref() == Some(&key) {
                            self.retry_frame = false;
                            continue;
                        }
                        let mut fallback_bitmap: Option<BitmapUpdate> = None;
                        let submit = if let Some(canvas_size) = canvas {
                            match &frame {
                                Frame::Gpu(_, buf) if buf.is_gpu() => {
                                    self.observer_bitmap = None;
                                    if self.observer_canvas.as_ref().is_none_or(|c| c.size() != canvas_size) {
                                        self.observer_canvas = Some(
                                            cuda_scanout::overlay::ObserverCanvas::new(canvas_size.0, canvas_size.1)
                                                .map_err(rdp_server::Error::custom)?,
                                        );
                                        self.observer_fitted_key = None;
                                    }
                                    let oc = self.observer_canvas.as_mut().unwrap();
                                    if self.observer_fitted_key.as_ref() != Some(&key) {
                                        buf.with_gpu_source(|src, badge| oc.fit(src, badge, cursor.as_ref()))
                                            .unwrap()
                                            .map_err(rdp_server::Error::custom)?;
                                        self.observer_fitted_key = Some(key.clone());
                                    }
                                    SubmitFrame::Observer(oc)
                                }
                                other => {
                                    self.observer_canvas = None;
                                    self.observer_fitted_key = None;
                                    let cached = self.observer_bitmap.as_ref().filter(|(k, _)| k == &key).map(|(_, b)| b.clone());
                                    let bmp = if let Some(b) = cached {
                                        b
                                    } else {
                                        let fitted = match other {
                                            Frame::Bitmap(_, b) => {
                                                let pixels = cuda_scanout::overlay::fit_bitmap_with_cursor(
                                                    &b.data,
                                                    b.stride.get(),
                                                    b.width.get().into(),
                                                    b.height.get().into(),
                                                    canvas_size.0.into(),
                                                    canvas_size.1.into(),
                                                    cursor.as_ref(),
                                                );
                                                make_bitmap(canvas_size.0, canvas_size.1, usize::from(canvas_size.0) * 4, pixels.into())
                                            }
                                            Frame::Gpu(_, buf) => buf
                                                .fitted_cpu(canvas_size.0, canvas_size.1, cursor.as_ref())
                                                .and_then(|fitted| {
                                                    fitted.with_read(|g| {
                                                        make_bitmap(
                                                            canvas_size.0,
                                                            canvas_size.1,
                                                            g.stride,
                                                            bytes::Bytes::copy_from_slice(g.bytes()),
                                                        )
                                                    })?
                                                }),
                                        }
                                        .map_err(rdp_server::Error::custom)?;
                                        self.observer_bitmap = Some((key.clone(), fitted.clone()));
                                        fitted
                                    };
                                    SubmitFrame::Bitmap(fallback_bitmap.insert(bmp))
                                }
                            }
                        } else {
                            self.observer_canvas = None;
                            self.observer_fitted_key = None;
                            self.observer_bitmap = None;
                            match &frame {
                                Frame::Gpu(_, buf) if buf.is_gpu() => SubmitFrame::Gpu(buf),
                                Frame::Gpu(_, buf) => {
                                    let bmp = buf
                                        .with_read(|g| {
                                            make_bitmap(
                                                buf.width as u16,
                                                buf.height as u16,
                                                g.stride,
                                                bytes::Bytes::copy_from_slice(g.bytes()),
                                            )
                                        })
                                        .and_then(|r| r)
                                        .map_err(rdp_server::Error::custom)?;
                                    SubmitFrame::Bitmap(fallback_bitmap.insert(bmp))
                                }
                                Frame::Bitmap(_, b) => SubmitFrame::Bitmap(b),
                            }
                        };
                        match self.gfx.submit(&submit, self.last_clearcodec_bitmap.as_ref()).map_err(rdp_server::Error::custom)? {
                            (Submission::Bitmap, _) => {
                                // EGFX resets its own output and surface. Only legacy
                                // bitmap clients need a core RDP reactivation on resize.
                                let (w, h) = submit.dimensions();
                                let actual = DesktopSize { width: w, height: h };
                                let mut size = self.size.lock().unwrap();
                                if (size.width, size.height) != (actual.width, actual.height) {
                                    // A core reactivation during DRDYNVC startup can prevent
                                    // both graphics and display-control channels from opening.
                                    if self.startup_resize_deadline.is_some() { continue; }
                                    *size = actual;
                                    return Ok(Some(DisplayUpdate::Resize(actual)));
                                }
                                return Ok(Some(DisplayUpdate::Bitmap(submit.bitmap().map_err(rdp_server::Error::custom)?)));
                            }
                            (Submission::Sent, rendered_bitmap) => {
                                self.retry_frame = false;
                                self.last_sent_key = Some(key);
                                self.last_clearcodec_bitmap = rendered_bitmap;
                            }
                            (Submission::Busy, _) => self.retry_frame = true,
                        }
                    }
                }
            }
        }
    }
}

impl DisplayHandler for Display {
    type Updates = Updates;

    async fn size(&mut self) -> DesktopSize {
        *self.size.lock().unwrap()
    }
    async fn request_initial_size(&mut self, size: DesktopSize) -> DesktopSize {
        self.session.activate();
        if self.initial && self.managed {
            self.initial = false;
            let client_size = size;
            let size = align_guest_size(self.encoder, size.width, size.height);
            if !self
                .session
                .layout(vvv_desktop::DisplayLayout::from_rdp(
                    (size.width, size.height),
                    None,
                ))
            {
                // The acceptor honored the client's dimensions. Track that wire geometry
                // until EGFX resets the output or bitmap delivery reactivates at guest size.
                *self.size.lock().unwrap() = client_size;
                return client_size;
            }
            *self.size.lock().unwrap() = size;
            // Allow crosvm's hotplug/debounce to deliver the requested frame. On timeout
            // the update stream renegotiates the actual guest size before sending pixels.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                self.frames.wait_for(|frame| {
                    frame
                        .as_ref()
                        .is_some_and(|f| f.dimensions() == (size.width, size.height))
                }),
            )
            .await;
        }
        self.size().await
    }
    async fn updates(&mut self) -> rdp_server::Result<Self::Updates> {
        self.session.activate();
        let mut frames = self.frames.clone();
        let mut cursor = self.cursor.clone();
        frames.mark_changed();
        cursor.mark_changed();
        Ok(Updates {
            session: self.session.clone(),
            observer_canvas: None,
            observer_bitmap: None,
            observer_fitted_key: None,
            observing: false,
            gfx: self.gfx.clone(),
            gfx_ready: self.gfx.ready(),
            retry_frame: false,
            startup_resize_deadline: self
                .session
                .seat
                .as_ref()
                .filter(|_| !self.gfx.ready())
                .map(|_| tokio::time::Instant::now() + std::time::Duration::from_secs(5)),
            last_sent_key: None,
            last_clearcodec_bitmap: None,
            select_cursor: false,
            frames,
            cursor,
            size: self.size.clone(),
        })
    }
}

pub type EventHandler = Arc<dyn Fn(Event, i32, i32) + Send + Sync>;
pub struct Receiver {
    frames: watch::Sender<Option<Frame>>,
    next_seq: AtomicU64,
    cursor: watch::Sender<DisplayUpdate>,
    refresh_hz: Arc<AtomicU32>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    completion: watch::Receiver<Option<Result<(), String>>>,
}

async fn serve_peer<S>(
    stream: S,
    server_config: Arc<ServerConfig>,
    frame_rx: Frames,
    cursor_rx: Cursor,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    refresh_hz: Arc<AtomicU32>,
    seat: Option<Arc<ViewerSeat>>,
    peer_label: impl std::fmt::Display,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    eprintln!("IronRDP peer {peer_label} connected");
    let session = Session {
        seat,
        viewer: Default::default(),
        pointer: Default::default(),
        target: Arc::new(Mutex::new(Some(handler.clone()))),
    };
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
        .map(frame_size)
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
        _ = async {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if session.seat.is_none() || session.viewer.get().is_some() {
                std::future::pending::<()>().await;
            }
        } => (),
        res = serve_connection(stream, &server_config, session.clone(), display, |registry, ctx| {
            gfx.attach(ctx.channels);
            registry.add_dynamic_channel(gfx.dvc_bridge());
            registry.add_dynamic_channel(DisplayControlServer::new(Box::new(display_control)));
        }) => if let Err(error) = res { eprintln!("IronRDP peer {peer_label}: {error:#}"); },
    }
}

async fn serve(
    listener: std::net::TcpListener,
    tls: TlsAcceptor,
    frame_rx: Frames,
    cursor_rx: Cursor,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    refresh_hz: Arc<AtomicU32>,
    mut stopped: oneshot::Receiver<()>,
    seat: Option<Arc<ViewerSeat>>,
) -> Result<()> {
    let listener = TcpListener::from_std(listener)?;
    let mut peers = tokio::task::JoinSet::new();
    let mut server_config = ServerConfig::new(tls);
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
        if seat.is_none() {
            peers.abort_all();
            while peers.join_next().await.is_some() {}
        }
        let (frame_rx, cursor_rx, server_config, handler, seat, refresh_hz) = (
            frame_rx.clone(),
            cursor_rx.clone(),
            server_config.clone(),
            handler.clone(),
            seat.clone(),
            refresh_hz.clone(),
        );
        peers.spawn(async move {
            if let Err(error) = stream.set_nodelay(true) {
                eprintln!("IronRDP peer {peer}: {error}");
                return;
            }
            serve_peer(
                stream,
                server_config,
                frame_rx,
                cursor_rx,
                handler,
                managed,
                encoder,
                refresh_hz,
                seat,
                peer,
            )
            .await;
        });
    }
    peers.abort_all();
    while peers.join_next().await.is_some() {}
    Ok(())
}

pub fn start(
    port: u16,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
) -> Result<Receiver> {
    start_on(
        SocketAddr::from(([0, 0, 0, 0], port)),
        handler,
        managed,
        encoder,
        None,
    )
}

struct EphemeralP256Key {
    signing: p256::ecdsa::SigningKey,
    public_sec1: Box<[u8]>,
}

impl EphemeralP256Key {
    fn generate() -> Self {
        let signing = p256::ecdsa::SigningKey::random(&mut rand_core::OsRng);
        let public_sec1 = signing
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .into();
        Self {
            signing,
            public_sec1,
        }
    }
}

impl rcgen::PublicKeyData for EphemeralP256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public_sec1
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for EphemeralP256Key {
    fn sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
        use p256::ecdsa::signature::Signer as _;
        let sig: p256::ecdsa::DerSignature = self.signing.sign(msg);
        Ok(sig.as_bytes().to_vec())
    }
}

fn generate_self_signed_tls() -> Result<(rustls::pki_types::CertificateDer<'static>, TlsAcceptor)> {
    use p256::pkcs8::EncodePrivateKey as _;
    use rand_core::RngCore as _;

    let signing_key = EphemeralP256Key::generate();
    let pkcs8 = signing_key.signing.to_pkcs8_der()?;
    let mut serial = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    if serial[0] == 0 {
        serial[0] = 1;
    }
    let mut params = rcgen::CertificateParams::new(vec!["vvv-streamer".into()])?;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&signing_key)?;
    let cert_der = cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(pkcs8.as_bytes().to_vec());
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls_rustcrypto::provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert_der.clone()], key.into())?;
    Ok((cert_der, TlsAcceptor::from(Arc::new(tls))))
}

fn build_tls_acceptor() -> Result<TlsAcceptor> {
    generate_self_signed_tls().map(|(_, acceptor)| acceptor)
}

pub fn start_on(
    addr: SocketAddr,
    handler: EventHandler,
    managed: bool,
    encoder: Encoder,
    seat: Option<Arc<ViewerSeat>>,
) -> Result<Receiver> {
    let listener = std::net::TcpListener::bind(addr).context("bind RDP listener")?;
    listener.set_nonblocking(true)?;
    let tls = build_tls_acceptor()?;
    let (frames, frame_rx) = watch::channel::<Option<Frame>>(None);
    let (cursor, cursor_rx) = watch::channel(DisplayUpdate::DefaultPointer);
    let refresh_hz = Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ));
    let (stop, stopped) = oneshot::channel();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (done, completion) = watch::channel(None);
    let served_hz = refresh_hz.clone();
    let worker = thread::Builder::new()
        .name("ironrdp".into())
        .spawn(move || {
            let result = tokio::task::LocalSet::new().block_on(
                &rt,
                serve(
                    listener, tls, frame_rx, cursor_rx, handler, managed, encoder, served_hz,
                    stopped, seat,
                ),
            );
            let result = result.map_err(|error| {
                eprintln!("IronRDP listener: {error:#}");
                format!("{error:#}")
            });
            done.send_replace(Some(result));
        })?;
    Ok(Receiver {
        frames,
        next_seq: AtomicU64::new(1),
        cursor,
        refresh_hz,
        stop: Some(stop),
        worker: Some(worker),
        completion,
    })
}

impl Receiver {
    /// Updates the refresh-rate hint (clamped to [`MIN_REFRESH_HZ..=MAX_REFRESH_HZ`](vvv_desktop::MAX_REFRESH_HZ))
    /// used when configuring or reconfiguring the NVENC H.264 stream.
    pub fn set_refresh_hz(&self, hz: u32) {
        self.refresh_hz.store(
            hz.clamp(vvv_desktop::MIN_REFRESH_HZ, vvv_desktop::MAX_REFRESH_HZ),
            Ordering::Release,
        );
    }

    /// Observe listener termination, including a worker that unwinds before reporting.
    /// Individual peer disconnects do not end the listener.
    pub async fn finished(&self) -> Result<()> {
        let mut completion = self.completion.clone();
        let status = completion
            .wait_for(Option::is_some)
            .await
            .context("RDP worker exited without reporting completion")?;
        status.as_ref().unwrap().clone().map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn reports_worker_failure_even_to_a_late_observer() {
        let (done, completion) = watch::channel(None);
        let mut receiver = Receiver {
            frames: watch::channel(None).0,
            next_seq: AtomicU64::new(1),
            cursor: watch::channel(DisplayUpdate::DefaultPointer).0,
            refresh_hz: Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ)),
            stop: None,
            worker: None,
            completion,
        };
        done.send_replace(Some(Err("accept failed".into())));
        drop(done);
        assert_eq!(receiver.finished().await.unwrap_err().to_string(), "accept failed");

        let (done, completion) = watch::channel(None);
        receiver.completion = completion;
        drop(done);
        assert!(receiver.finished().await.unwrap_err().to_string().contains("without reporting"));
    }

    #[tokio::test]
    async fn self_signed_tls_acceptor_uses_rustcrypto() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (cert, acceptor) = generate_self_signed_tls().expect("build self-signed TLS acceptor");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("add self-signed cert");
        let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls_rustcrypto::provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_name = rustls::pki_types::ServerName::try_from("vvv-streamer").unwrap();
        let (server_res, client_res) = tokio::join!(
            async {
                let mut tls = acceptor.accept(server_io).await?;
                tls.write_all(b"ok").await?;
                tls.shutdown().await?;
                anyhow::Ok(())
            },
            async {
                let mut tls = connector.connect(server_name, client_io).await?;
                let mut buf = [0u8; 2];
                tls.read_exact(&mut buf).await?;
                assert_eq!(&buf, b"ok");
                anyhow::Ok(())
            }
        );
        server_res.unwrap();
        client_res.unwrap();
    }

    fn test_receiver() -> (Receiver, watch::Receiver<DisplayUpdate>) {
        let (frames, _) = watch::channel(None);
        let (cursor, cursor_rx) = watch::channel(DisplayUpdate::DefaultPointer);
        let (_, completion) = watch::channel(None);
        let rx = Receiver {
            frames,
            next_seq: AtomicU64::new(1),
            cursor,
            refresh_hz: Arc::new(AtomicU32::new(vvv_desktop::DEFAULT_REFRESH_HZ)),
            stop: None,
            worker: None,
            completion,
        };
        (rx, cursor_rx)
    }

    #[test]
    fn receiver_cursor_crops_scales_and_deduplicates_with_hidpi_hotspot() {
        let (receiver, mut cursor_rx) = test_receiver();

        // Empty or fully below-threshold alpha hides pointer.
        receiver.cursor(0, 0, 0, &[], 0, 0, 0, 0);
        assert!(matches!(&*cursor_rx.borrow_and_update(), DisplayUpdate::HidePointer));

        receiver.cursor(16, 16, 16 * 4, &[255; 16 * 16 * 4], 0, 0, 0, 0);
        let first = cursor_rx.borrow_and_update().clone();
        assert!(matches!(first, DisplayUpdate::ColorPointer(_)));

        let transparent = vec![0x3f; 16 * 16 * 4]; // alpha == 63 < 64
        receiver.cursor(16, 16, 16 * 4, &transparent, 0, 0, 0, 0);
        assert!(matches!(&*cursor_rx.borrow_and_update(), DisplayUpdate::HidePointer));

        // 64x64 plane with opaque 32x32 glyph at [16..48, 16..48], alpha=255.
        let mut plane = vec![0u8; 64 * 64 * 4];
        for y in 16..48 {
            for x in 16..48 {
                let off = (y * 64 + x) * 4;
                plane[off..off + 4].copy_from_slice(&[0x11, 0x22, 0x33, 255]);
            }
        }
        // HiDPI 2x origin = (100, 200) -> physical (200, 400); mouse = (224, 432) -> (24, 32)
        // which falls inside [16..48, 16..48], giving hotspot (24 - 16, 32 - 16) = (8, 16).
        receiver.cursor(64, 64, 64 * 4, &plane, 100, 200, 224, 432);
        let cp = match cursor_rx.borrow_and_update().clone() {
            DisplayUpdate::ColorPointer(cp) => cp,
            other => panic!("expected ColorPointer, got {other:?}"),
        };
        assert_eq!((cp.width, cp.height), (32, 32));
        assert_eq!((cp.hot_x, cp.hot_y), (8, 16));
        // Row-flipped BGR layout check: top row (y=0) maps to (31 - 0)*32 = 992, opaque AND bit cleared.
        assert_eq!(cp.xor_mask[31 * 32 * 3..31 * 32 * 3 + 3], [0x11, 0x22, 0x33]);
        assert_eq!(cp.and_mask[31 * 4], 0x00);

        // Identical cursor pixels must not mark the watch channel changed again.
        assert!(!cursor_rx.has_changed().unwrap());
        receiver.cursor(64, 64, 64 * 4, &plane, 100, 200, 224, 432);
        assert!(!cursor_rx.has_changed().unwrap());
    }

    #[test]
    fn session_input_and_viewer_seat_gating_and_takeover() {
        let events = Arc::new(Mutex::new(Vec::<(Event, i32, i32)>::new()));
        let ev_log = events.clone();
        let handler: EventHandler = Arc::new(move |e, a, b| {
            ev_log.lock().unwrap().push((e, a, b));
        });
        let seat = Arc::new(ViewerSeat::default());

        let mut session = Session {
            seat: Some(seat.clone()),
            viewer: Default::default(),
            pointer: Default::default(),
            target: Arc::new(Mutex::new(Some(handler.clone()))),
        };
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
                (Event::Key, 0x11c, 1),
                (Event::Unicode, i32::from(b'x'), 0),
                (Event::Move, 20, 20),
                (Event::Button, 272, 1),
            ]
        );
        events.lock().unwrap().clear();

        // Second session joins as observer: normal input/buttons outside hit rect are gated.
        let mut observer = Session {
            seat: Some(seat.clone()),
            viewer: Default::default(),
            pointer: Default::default(),
            target: Arc::new(Mutex::new(Some(handler))),
        };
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
        assert!(events.lock().unwrap().contains(&(Event::Reset, 0, 0)));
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
        assert!(events.lock().unwrap().contains(&(Event::Key, 0x1e, 1)));

        session.retire();
        observer.retire();
        assert!(seat.subscribe().borrow().status().is_none());
    }

    #[tokio::test]
    async fn serve_peer_duplex_tls_handshake_and_clean_eof_retires_viewer() {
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
        use ironrdp_pdu::rdp::finalization_messages::{ControlAction, ControlPdu, FontPdu, SynchronizePdu};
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

        let (cert, acceptor) = generate_self_signed_tls().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls_rustcrypto::provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

        let (server_io, mut client_io) = tokio::io::duplex(256 * 1024);
        let (_frame_tx, frame_rx) = watch::channel(None);
        let (_cursor_tx, cursor_rx) = watch::channel(DisplayUpdate::DefaultPointer);
        let events = Arc::new(Mutex::new(Vec::<(Event, i32, i32)>::new()));
        let ev_tx = events.clone();
        let handler: EventHandler = Arc::new(move |e, a, b| {
            ev_tx.lock().unwrap().push((e, a, b));
        });
        let seat = Arc::new(ViewerSeat::default());
        let server_cfg = Arc::new(ServerConfig::new(acceptor));
        let peer_handle = tokio::spawn(serve_peer(
            server_io,
            server_cfg,
            frame_rx,
            cursor_rx,
            handler,
            false,
            Encoder::ClearCodec,
            Arc::new(AtomicU32::new(60)),
            Some(seat.clone()),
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
                    username: String::new(),
                    password: String::new(),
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
                    optional_data: ExtendedClientOptionalInfo::default(),
                },
            },
        };
        tls.write_all(&send_data(user_id, io_ch, &info)).await.unwrap();
        for _ in 0..3 {
            let _ = read_tpkt(&mut tls, &mut rbuf).await;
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
                            extra_flags: GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED,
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

        // Send a FastPath key event and verify EventHandler receives Event::Key
        // (only possible once Display::updates activated ViewerSeat).
        let fp = FastPathInput::new(vec![FastPathInputEvent::KeyboardEvent(
            KeyboardFlags::empty(),
            0x1e,
        )])
        .unwrap();
        tls.write_all(&encode_vec(&fp).unwrap()).await.unwrap();

        // Wait briefly for server task to dispatch the FastPath key, then close EOF.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if events.lock().unwrap().contains(&(Event::Key, 0x1e, 1)) {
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
        assert!(events.lock().unwrap().contains(&(Event::Reset, 0, 0)));
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Receiver {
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
}
impl Receiver {
    pub fn refresh_views(&self) {
        self.frames.send_modify(|_| {});
    }
    pub fn cursor(
        &self,
        w: u32,
        h: u32,
        stride: u32,
        bytes: &[u8],
        origin_x: i32,
        origin_y: i32,
        mouse_x: i32,
        mouse_y: i32,
    ) {
        let tx = &self.cursor;
        if w == 0 || h == 0 || bytes.is_empty() {
            tx.send_replace(DisplayUpdate::HidePointer);
            return;
        }
        if w > 384
            || h > 384
            || stride < w * 4
            || bytes.len() < stride as usize * (h as usize - 1) + w as usize * 4
        {
            return;
        }
        let mut left = w;
        let mut top = h;
        let (mut right, mut bottom) = (0, 0);
        for y in 0..h {
            for x in 0..w {
                if bytes[y as usize * stride as usize + x as usize * 4 + 3] >= 64 {
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x);
                    bottom = bottom.max(y);
                }
            }
        }
        if left > right {
            tx.send_replace(DisplayUpdate::HidePointer);
            return;
        }
        // The color-pointer capability is always negotiated. Fit the visible glyph
        // into a standard pointer, discarding transparent padding on KDE's cursor plane.
        let width = right - left + 1;
        let height = bottom - top + 1;
        let extent = width.max(height).max(32);
        let cw = (width * 32).div_ceil(extent);
        let ch = (height * 32).div_ceil(extent);
        let mut xor_mask = vec![0; 32 * 32 * 3];
        let mut and_mask = vec![0xff; 32 * 4];
        for y in 0..ch {
            for x in 0..cw {
                let sx = left + x * width / cw;
                let sy = top + y * height / ch;
                let src = sy as usize * stride as usize + sx as usize * 4;
                if bytes[src + 3] < 64 {
                    continue;
                }
                let pos = ((31 - y) * 32 + x) as usize;
                xor_mask[pos * 3..pos * 3 + 3].copy_from_slice(&bytes[src..src + 3]);
                and_mask[pos / 8] &= !(0x80 >> (pos % 8));
            }
        }
        // KDE may report the cursor origin in logical pixels on a HiDPI output.
        let hotspot = [1_i64, 2]
            .into_iter()
            .map(|scale| {
                (
                    i64::from(mouse_x) - scale * i64::from(origin_x),
                    i64::from(mouse_y) - scale * i64::from(origin_y),
                )
            })
            .find(|&(x, y)| {
                (i64::from(left)..=i64::from(right)).contains(&x)
                    && (i64::from(top)..=i64::from(bottom)).contains(&y)
            });
        let (hx, hy) = hotspot.unwrap_or_else(|| {
            if left >= 16 && top >= 16 {
                (i64::from((left + right) / 2), i64::from((top + bottom) / 2))
            } else {
                (i64::from(left), i64::from(top))
            }
        });
        let shape = ColorPointer {
            cache_index: 0,
            width: 32,
            height: 32,
            hot_x: ((hx as u32 - left) * cw / width) as u16,
            hot_y: ((hy as u32 - top) * ch / height) as u16,
            and_mask,
            xor_mask,
        };
        tx.send_if_modified(|previous| {
            if matches!(previous,DisplayUpdate::ColorPointer(old)
            if old.xor_mask==shape.xor_mask && old.and_mask==shape.and_mask)
            {
                return false;
            }
            *previous = DisplayUpdate::ColorPointer(shape);
            true
        });
    }
}
