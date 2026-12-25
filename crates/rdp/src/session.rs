//! Per-connection RDP session state: input gating, display control, and frame/cursor delivery.
use crate::gfx::{Graphics, Submission};
use crate::h264::Encoder;
use anyhow::Result;
use bytes::Bytes;
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_displaycontrol::server::DisplayControlHandler;
use rdp_server::{
    BitmapUpdate, DesktopSize, DisplayHandler, DisplayUpdate, DisplayUpdates, InputHandler,
    KeyboardEvent, MouseButton, MouseEvent, PixelFormat,
};
use std::{
    num::{NonZeroU16, NonZeroUsize},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::watch;
use vvv_bridge_client::{Viewer, ViewerSeat};
use vvv_desktop::DisplayLayout;

/// Typed input and display events emitted by an RDP session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdpEvent {
    Reset,
    Key {
        code: u8,
        extended: bool,
        down: bool,
    },
    Unicode(u16),
    Move {
        x: i32,
        y: i32,
    },
    Relative {
        dx: i32,
        dy: i32,
    },
    Button {
        code: u16,
        down: bool,
    },
    /// Horizontal right and vertical up, in 1/120 detent units.
    Wheel120 {
        x: i32,
        y: i32,
    },
    Resize(DisplayLayout),
}

pub type EventHandler = Arc<dyn Fn(RdpEvent) + Send + Sync>;

/// Runs blocking work (guest resize handoff, NVENC/ClearCodec encode) without stalling Tokio workers.
fn blocking<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

#[derive(Clone)]
pub(crate) enum Frame {
    Bitmap(u64, BitmapUpdate),
    Gpu(u64, Arc<cuda_scanout::buffer::DmabufBuffer>),
}

impl Frame {
    pub(crate) fn seq(&self) -> u64 {
        match self {
            Self::Bitmap(seq, _) | Self::Gpu(seq, _) => *seq,
        }
    }

    pub(crate) fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Bitmap(_, f) => (f.width.get(), f.height.get()),
            Self::Gpu(_, f) => (f.width as u16, f.height as u16),
        }
    }

    pub(crate) fn desktop_size(&self) -> DesktopSize {
        let (width, height) = self.dimensions();
        DesktopSize { width, height }
    }
}

pub(crate) enum SubmitFrame<'a> {
    Lease(&'a cuda_scanout::buffer::DmabufBuffer),
    Gpu(&'a cuda_scanout::buffer::DmabufBuffer),
    Bitmap(&'a BitmapUpdate),
}

impl SubmitFrame<'_> {
    pub(crate) fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Gpu(b) | Self::Lease(b) => (b.width as u16, b.height as u16),
            Self::Bitmap(b) => (b.width.get(), b.height.get()),
        }
    }

    pub(crate) fn is_gpu(&self) -> bool {
        matches!(self, Self::Gpu(_))
    }

    pub(crate) fn bitmap(&self) -> Result<BitmapUpdate> {
        match self {
            Self::Bitmap(f) => Ok((*f).clone()),
            Self::Gpu(b) | Self::Lease(b) => b.with_read(|g| BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(b.width as u16).unwrap(),
                height: NonZeroU16::new(b.height as u16).unwrap(),
                stride: NonZeroUsize::new(g.stride).unwrap(),
                format: PixelFormat::BgrX32,
                data: Bytes::copy_from_slice(g.bytes()),
            }),
        }
    }
}

pub(crate) type Frames = watch::Receiver<Option<Frame>>;
pub(crate) type Cursor = watch::Receiver<DisplayUpdate>;

#[derive(Clone)]
pub(crate) struct Session {
    pub(crate) mux: Option<Arc<vvv_mux::Desktop>>,
    pub(crate) seat: Option<Arc<ViewerSeat>>,
    pub(crate) viewer: Arc<OnceLock<Viewer>>,
    pub(crate) pointer: Arc<Mutex<(i32, i32)>>,
    pub(crate) target: Arc<Mutex<Option<EventHandler>>>,
}

impl Session {
    pub(crate) fn new(seat: Option<Arc<ViewerSeat>>, handler: EventHandler) -> Self {
        Self {
            seat,
            mux: None,
            viewer: Default::default(),
            pointer: Default::default(),
            target: Arc::new(Mutex::new(Some(handler))),
        }
    }

    fn layout(&self, layout: DisplayLayout) -> bool {
        let handler = self.target.lock().unwrap().clone();
        let Some(handler) = handler else {
            return false;
        };
        tracing::info!(?layout, "RDP display layout");
        if self.seat.is_some() {
            return self
                .viewer
                .get()
                .is_some_and(|v| blocking(|| v.layout(layout)));
        }
        blocking(|| handler(RdpEvent::Resize(layout)));
        true
    }

    pub(crate) fn activate(&self) {
        if let Some(mux) = &self.mux
            && let Err(e) = mux.activate()
        {
            tracing::error!("starting mux desktop: {e:#}");
            return;
        }
        if let Some(seat) = &self.seat {
            let handler = self.target.lock().unwrap().clone();
            if let Some(handler) = handler {
                self.viewer.get_or_init(|| {
                    let release = handler.clone();
                    let touch = self.mux.as_ref().map(|d| d.touch.clone());
                    let resize = handler;
                    seat.join(
                        "RDP",
                        move || {
                            if let Some(touch) = &touch {
                                let _ = touch.release_all();
                            }
                            release(RdpEvent::Reset);
                        },
                        move |layout| resize(RdpEvent::Resize(layout)),
                    )
                });
            }
        }
    }

    fn mux_input(&self, desktop: &vvv_mux::Desktop, event: RdpEvent) -> bool {
        let controls = &desktop.controls;
        match event {
            RdpEvent::Key {
                code,
                extended,
                down,
            } => {
                let raw = i32::from(code) | (i32::from(extended) << 8);
                controls.key(crate::input::scancode(raw).unwrap_or(0), down)
            }
            RdpEvent::Unicode(ch) => {
                if controls.handles_input() {
                    if let Some((code, _)) = crate::input::ascii_key(ch) {
                        controls.key(code, true);
                        controls.key(code, false);
                    }
                    true
                } else {
                    controls.interrupt()
                }
            }
            RdpEvent::Move { x, y } if controls.handles_input() => {
                *self.pointer.lock().unwrap() = (x, y);
                controls.pointer(x, y, None, None)
            }
            RdpEvent::Relative { dx, dy } if controls.handles_input() => {
                let (w, h) = desktop.screen.size_or_configured();
                let mut pos = self.pointer.lock().unwrap();
                pos.0 = pos.0.saturating_add(dx).clamp(0, i32::from(w) - 1);
                pos.1 = pos.1.saturating_add(dy).clamp(0, i32::from(h) - 1);
                controls.pointer(pos.0, pos.1, None, None)
            }
            RdpEvent::Button {
                code: code @ (272 | 273),
                down,
            } => {
                let (x, y) = *self.pointer.lock().unwrap();
                controls.pointer(
                    x,
                    y,
                    (code == 272).then_some(down),
                    (code == 273).then_some(down),
                )
            }
            RdpEvent::Wheel120 { x, y } => controls.wheel(x, y),
            RdpEvent::Button { .. } => controls.interrupt(),
            RdpEvent::Reset => {
                controls.reset();
                false
            }
            _ => false,
        }
    }

    fn dispatch(&self, event: RdpEvent) -> bool {
        if let Some(mux) = &self.mux
            && self.mux_input(mux, event)
        {
            return true;
        }
        let handler = self.target.lock().unwrap().clone();
        let Some(handler) = handler else {
            return false;
        };
        if self.seat.is_none() {
            handler(event);
            return true;
        }
        let Some(viewer) = self.viewer.get() else {
            return false;
        };
        match event {
            RdpEvent::Move { x, y } => {
                *self.pointer.lock().unwrap() = (x, y);
                viewer.input(|| handler(event)).is_some()
            }
            RdpEvent::Relative { dx, dy } => {
                let mut pos = self.pointer.lock().unwrap();
                *pos = (
                    pos.0.saturating_add(dx).max(0),
                    pos.1.saturating_add(dy).max(0),
                );
                viewer.input(|| handler(event)).is_some()
            }
            RdpEvent::Button { code, down } => {
                let mask = 1u8 << code.saturating_sub(272).min(7);
                let pos = *self.pointer.lock().unwrap();
                blocking(|| {
                    viewer.pointer(mask, if down { mask } else { 0 }, pos, || handler(event))
                })
                .is_some()
            }
            _ => viewer.input(|| handler(event)).is_some(),
        }
    }

    fn button(&self, button: MouseButton, down: bool) {
        let code = match button {
            MouseButton::Left => 272,
            MouseButton::Right => 273,
            MouseButton::Middle => 274,
            MouseButton::X1 => 275,
            MouseButton::X2 => 276,
            _ => return,
        };
        self.dispatch(RdpEvent::Button { code, down });
    }

    pub(crate) fn retire(&self) {
        if let Some(handler) = self.target.lock().unwrap().take() {
            if let Some(viewer) = self.viewer.get() {
                viewer.leave();
            } else if self.seat.is_none() {
                handler(RdpEvent::Reset);
            }
        }
    }
}

impl InputHandler for Session {
    fn disconnect_requested(&self) -> bool {
        self.mux
            .as_ref()
            .is_some_and(|m| m.controls.disconnect_requested())
    }

    fn keyboard(&mut self, event: KeyboardEvent) {
        use KeyboardEvent::*;
        match event {
            Pressed { code, extended } => {
                self.dispatch(RdpEvent::Key {
                    code,
                    extended,
                    down: true,
                });
            }
            Released { code, extended } => {
                self.dispatch(RdpEvent::Key {
                    code,
                    extended,
                    down: false,
                });
            }
            UnicodePressed(ch) => {
                self.dispatch(RdpEvent::Unicode(ch));
            }
            UnicodeReleased(_) => (),
            Synchronize(_) => {
                self.dispatch(RdpEvent::Reset);
            }
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        use MouseEvent::*;
        match event {
            Move { x, y } => {
                self.dispatch(RdpEvent::Move {
                    x: x.into(),
                    y: y.into(),
                });
            }
            RelMove { x, y } => {
                self.dispatch(RdpEvent::Relative { dx: x, dy: y });
            }
            VerticalScroll { value } => {
                self.dispatch(RdpEvent::Wheel120 {
                    x: 0,
                    y: value.into(),
                });
            }
            HorizontalScroll { value } => {
                self.dispatch(RdpEvent::Wheel120 {
                    x: value.into(),
                    y: 0,
                });
            }
            Button {
                x,
                y,
                button,
                pressed,
            } => {
                self.dispatch(RdpEvent::Move {
                    x: x.into(),
                    y: y.into(),
                });
                self.button(button, pressed);
            }
            ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                self.dispatch(RdpEvent::Relative { dx: x, dy: y });
                self.button(button, pressed);
            }
            _ => (),
        }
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

pub(crate) struct DisplayControl {
    pub(crate) session: Session,
    pub(crate) encoder: Encoder,
}

impl DisplayControlHandler for DisplayControl {
    fn monitor_layout(&self, layout: DisplayControlMonitorLayout) {
        if let Some(primary) = layout.monitors().iter().find(|m| m.is_primary()) {
            let (w, h) = primary.dimensions();
            if let (Ok(w), Ok(h)) = (u16::try_from(w), u16::try_from(h)) {
                let size = align_guest_size(self.encoder, w, h);
                self.session.layout(DisplayLayout::from_rdp(
                    (size.width, size.height),
                    primary
                        .device_scale_factor()
                        .and(primary.desktop_scale_factor()),
                ));
            }
        }
    }
}

type SentKey = (u64, Option<((u16, u16), Option<(u64, (i32, i32))>)>);

fn make_bitmap(w: u16, h: u16, stride: usize, data: Bytes) -> Result<BitmapUpdate> {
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

pub(crate) struct Display {
    pub(crate) frames: Frames,
    pub(crate) cursor: Cursor,
    pub(crate) session: Session,
    pub(crate) gfx: Graphics,
    pub(crate) size: Arc<Mutex<DesktopSize>>,
    pub(crate) initial: bool,
    pub(crate) managed: bool,
    pub(crate) encoder: Encoder,
}

const EGFX_NEGOTIATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(crate) struct Updates {
    session: Session,
    observer_fit: cuda_scanout::overlay::ObserverFitCache,
    observer_bitmap: Option<(SentKey, BitmapUpdate)>,
    observing: bool,
    gfx: Graphics,
    gfx_ready: bool,
    retry_frame: bool,
    egfx_deadline: Option<tokio::time::Instant>,
    last_sent_key: Option<SentKey>,
    last_clearcodec_bitmap: Option<BitmapUpdate>,
    select_cursor: bool,
    frames: Frames,
    cursor: Cursor,
    display_suppressed: watch::Receiver<bool>,
}

impl DisplayUpdates for Updates {
    async fn next_update(&mut self) -> rdp_server::Result<Option<DisplayUpdate>> {
        if std::mem::take(&mut self.select_cursor) {
            return Ok(Some(DisplayUpdate::CachedPointer(0)));
        }
        loop {
            tokio::select! {
                _ = async {
                    if let Some(deadline) = self.egfx_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.egfx_deadline = None;
                    if !self.gfx.ready() {
                        return Err(rdp_server::Error::custom(anyhow::anyhow!(
                            "client did not negotiate EGFX within {EGFX_NEGOTIATION_TIMEOUT:?}"
                        )));
                    }
                }
                changed = self.display_suppressed.changed() => {
                    if changed.is_err() { return Ok(None); }
                    if !*self.display_suppressed.borrow_and_update() {
                        self.last_sent_key = None;
                        self.last_clearcodec_bitmap = None;
                        self.frames.mark_changed();
                    }
                }
                changed = self.cursor.changed() => {
                    if changed.is_err() { return Ok(None); }
                    let shape = self.cursor.borrow_and_update().clone();
                    if self.session.viewer.get().is_some_and(Viewer::observing) {
                        return Ok(Some(DisplayUpdate::DefaultPointer));
                    }
                    self.select_cursor = matches!(shape, DisplayUpdate::ColorPointer(_));
                    return Ok(Some(shape));
                }
                _ = self.gfx.wake.notified() => {
                    let ready = self.gfx.ready();
                    if ready { self.egfx_deadline = None; }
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
                    if *self.display_suppressed.borrow() || !self.gfx.ready() {
                        continue;
                    }
                    if let Some(frame) = latest {
                        let observing = self.session.viewer.get().is_some_and(Viewer::observing);
                        if self.observing != observing {
                            self.observing = observing;
                            self.cursor.mark_changed();
                        }
                        // The mux already publishes a separate, composed frame per viewer.
                        let canvas = self.session.viewer.get().filter(|_| self.session.mux.is_none())
                            .and_then(|v| v.canvas(frame.dimensions()));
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
                        if self.gfx.is_backpressured() {
                            self.retry_frame = true;
                            continue;
                        }
                        let outcome = blocking(|| -> rdp_server::Result<Option<DisplayUpdate>> {
                            let mut fitted_gpu: Option<Arc<cuda_scanout::buffer::DmabufBuffer>> = None;
                            let mut fallback_bitmap: Option<BitmapUpdate> = None;
                            let submit = if let Some(canvas_size) = canvas {
                                match &frame {
                                    Frame::Gpu(seq, buf) => {
                                        self.observer_bitmap = None;
                                        let fitted = self
                                            .observer_fit
                                            .fit_buffer(*seq, buf, canvas_size, cursor.as_ref())
                                            .map_err(rdp_server::Error::custom)?;
                                        if fitted.is_gpu() {
                                            SubmitFrame::Gpu(fitted_gpu.insert(fitted))
                                        } else {
                                            let bmp = fitted
                                                .with_read(|g| {
                                                    make_bitmap(
                                                        canvas_size.0,
                                                        canvas_size.1,
                                                        g.stride,
                                                        Bytes::copy_from_slice(g.bytes()),
                                                    )
                                                })
                                                .and_then(|r| r)
                                                .map_err(rdp_server::Error::custom)?;
                                            SubmitFrame::Bitmap(fallback_bitmap.insert(bmp))
                                        }
                                    }
                                    Frame::Bitmap(_, b) => {
                                        self.observer_fit.clear();
                                        let cached = self
                                            .observer_bitmap
                                            .as_ref()
                                            .filter(|(k, _)| k == &key)
                                            .map(|(_, bmp)| bmp.clone());
                                        let bmp = if let Some(bmp) = cached {
                                            bmp
                                        } else {
                                            let pixels = cuda_scanout::overlay::fit_bitmap_with_cursor(
                                                &b.data,
                                                b.stride.get(),
                                                b.width.get().into(),
                                                b.height.get().into(),
                                                canvas_size.0.into(),
                                                canvas_size.1.into(),
                                                cursor.as_ref(),
                                            );
                                            let fitted = make_bitmap(
                                                canvas_size.0,
                                                canvas_size.1,
                                                usize::from(canvas_size.0) * 4,
                                                pixels.into(),
                                            )
                                            .map_err(rdp_server::Error::custom)?;
                                            self.observer_bitmap = Some((key, fitted.clone()));
                                            fitted
                                        };
                                        SubmitFrame::Bitmap(fallback_bitmap.insert(bmp))
                                    }
                                }
                            } else {
                                self.observer_fit.clear();
                                self.observer_bitmap = None;
                                match &frame {
                                    Frame::Gpu(_, buf) if buf.is_gpu() => SubmitFrame::Gpu(buf),
                                    Frame::Gpu(_, buf) if buf.lease_format().is_some() => SubmitFrame::Lease(buf),
                                    Frame::Gpu(_, buf) => {
                                        let bmp = buf
                                            .with_read(|g| {
                                                make_bitmap(
                                                    buf.width as u16,
                                                    buf.height as u16,
                                                    g.stride,
                                                    Bytes::copy_from_slice(g.bytes()),
                                                )
                                            })
                                            .and_then(|r| r)
                                            .map_err(rdp_server::Error::custom)?;
                                        SubmitFrame::Bitmap(fallback_bitmap.insert(bmp))
                                    }
                                    Frame::Bitmap(_, b) => SubmitFrame::Bitmap(b),
                                }
                            };
                            match self
                                .gfx
                                .submit(&submit, self.last_clearcodec_bitmap.as_ref())
                                .map_err(rdp_server::Error::custom)?
                            {
                                (Submission::Bitmap, _) => {
                                    // Never fall back to legacy core RDP bitmaps; wait for EGFX.
                                    Ok(None)
                                }
                                (Submission::Sent, rendered_bitmap) => {
                                    self.retry_frame = false;
                                    self.last_sent_key = Some(key);
                                    self.last_clearcodec_bitmap = rendered_bitmap;
                                    Ok(None)
                                }
                                (Submission::Busy, _) => {
                                    self.retry_frame = true;
                                    Ok(None)
                                }
                            }
                        })?;
                        if let Some(update) = outcome {
                            return Ok(Some(update));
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
                .layout(DisplayLayout::from_rdp((size.width, size.height), None))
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

    async fn updates(
        &mut self,
        ctx: &rdp_server::SessionContext,
    ) -> rdp_server::Result<Self::Updates> {
        self.session.activate();
        let mut frames = self.frames.clone();
        let mut cursor = self.cursor.clone();
        let display_suppressed = ctx.display_suppressed.clone();
        frames.mark_changed();
        cursor.mark_changed();
        Ok(Updates {
            session: self.session.clone(),
            observer_fit: Default::default(),
            observer_bitmap: None,
            observing: false,
            gfx: self.gfx.clone(),
            gfx_ready: self.gfx.ready(),
            retry_frame: false,
            egfx_deadline: (!self.gfx.ready())
                .then(|| tokio::time::Instant::now() + EGFX_NEGOTIATION_TIMEOUT),
            last_sent_key: None,
            last_clearcodec_bitmap: None,
            select_cursor: false,
            frames,
            cursor,
            display_suppressed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn disconnects_instead_of_sending_legacy_bitmaps_without_egfx() {
        let bmp = make_bitmap(64, 64, 64 * 4, Bytes::from(vec![0u8; 64 * 64 * 4])).unwrap();
        let (_frame_tx, frames) = watch::channel(Some(Frame::Bitmap(1, bmp)));
        let (_cursor_tx, cursor) = watch::channel(DisplayUpdate::HidePointer);
        let (_sup_tx, display_suppressed) = watch::channel(false);

        let mut updates = Updates {
            session: Session::new(None, Arc::new(|_| {})),
            observer_fit: Default::default(),
            observer_bitmap: None,
            observing: false,
            gfx: Graphics::new(
                Encoder::ClearCodec,
                Arc::new(std::sync::atomic::AtomicU32::new(60)),
            ),
            gfx_ready: false,
            retry_frame: false,
            egfx_deadline: Some(tokio::time::Instant::now() + Duration::from_millis(50)),
            last_sent_key: None,
            last_clearcodec_bitmap: None,
            select_cursor: false,
            frames,
            cursor,
            display_suppressed,
        };
        updates.frames.mark_changed();

        let err = updates.next_update().await.unwrap_err();
        assert!(
            err.to_string().contains("did not negotiate EGFX"),
            "unexpected error: {err}"
        );
    }
}
