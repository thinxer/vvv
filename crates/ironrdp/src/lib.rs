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
        eprintln!("IronRDP peer {peer} connected");
        let session = Session {
            seat,
            viewer: Default::default(),
            pointer: Default::default(),
            target: Arc::new(Mutex::new(Some(handler.clone()))),
        };
        struct Retire(Session);
        impl Drop for Retire { fn drop(&mut self) { self.0.retire(); } }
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
            }) => if let Err(error) = res { eprintln!("IronRDP peer {peer}: {error:#}"); },
        }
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
