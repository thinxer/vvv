use crate::video::ScanoutBuffer;
use anyhow::{Context, Result, ensure};
use apple_screen_sharing::{
    capture::Frame as AppleFrame,
    display::apple::DisplayRequest,
    encode::Rect as AppleRect,
    input::{InputSink, ScrollEvent},
    rfb::{AppliedDisplay, Config, DisplayControl, SessionId},
    server::ExternalScreen,
};
use std::sync::{Arc, Mutex, Weak};
use vvv_bridge_client::{GuestDisplay, Screen, Viewer, ViewerSeat};
use vvv_desktop::DisplayLayout;

#[derive(Default)]
pub struct AppleDisplayState {
    owner: Mutex<Option<u64>>,
    viewer: Mutex<Weak<Viewer>>,
    preferred_layout: Mutex<Option<DisplayLayout>>,
}

pub fn apple_display(state: &AppleDisplayState, pixels: (u16, u16)) -> AppliedDisplay {
    let layout = *state.preferred_layout.lock().unwrap();
    let points = layout
        .filter(|l| l.backing == pixels)
        .map_or(pixels, |l| l.logical);
    AppliedDisplay {
        pixels,
        points,
        scale: if points.0 == 0 {
            1.0
        } else {
            f64::from(pixels.0) / f64::from(points.0)
        },
    }
}

pub fn configure_apple_seat(
    cfg: &mut Config,
    display: Arc<GuestDisplay>,
    state: Arc<AppleDisplayState>,
    seat: Arc<ViewerSeat>,
) {
    let apple_seat = seat.clone();
    let make_input = cfg.input.take().expect("guest input initialized");
    let apple_display = display.clone();
    cfg.viewer_slot = Some(Default::default());
    cfg.input = Some(Arc::new(move |w, h| {
        let sink = Arc::new(Mutex::new(make_input(w, h)?));
        let reset = sink.clone();
        let resize = apple_display.clone();
        let viewer = Arc::new(apple_seat.join(
            "Apple",
            move || {
                if let Err(e) = reset.lock().unwrap().release_all() {
                    tracing::warn!("releasing Apple input: {e:#}");
                }
            },
            move |layout| {
                if let Err(e) = resize.apply_layout(layout) {
                    tracing::warn!("Apple resize: {e:#}");
                }
            },
        ));
        *state.viewer.lock().unwrap() = Arc::downgrade(&viewer);
        Ok(Box::new(AppleInput { viewer, sink }))
    }));
}

struct AppleInput {
    viewer: Arc<Viewer>,
    sink: Arc<Mutex<Box<dyn InputSink>>>,
}

impl InputSink for AppleInput {
    fn key(&mut self, down: bool, sym: u32, code: Option<u16>) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().key(down, sym, code))
            .unwrap_or(Ok(()))
    }

    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
        let send = || {
            self.viewer
                .pointer(7, buttons & 7, (x, y), || {
                    self.sink.lock().unwrap().pointer(x, y, buttons)
                })
                .unwrap_or(Ok(()))
        };
        if buttons & 1 != 0 && cuda_scanout::overlay::Stamp::hit(x, y) {
            tokio::task::block_in_place(send)
        } else {
            send()
        }
    }

    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().scroll(event))
            .unwrap_or(Ok(()))
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.sink.lock().unwrap().set_extent(w, h);
    }

    fn release_all(&mut self) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().release_all())
            .unwrap_or(Ok(()))
    }
}

pub struct AppleDisplayControl {
    display: Arc<GuestDisplay>,
    state: Arc<AppleDisplayState>,
}

impl AppleDisplayControl {
    pub fn new(display: Arc<GuestDisplay>, state: Arc<AppleDisplayState>) -> Self {
        Self { display, state }
    }
}

impl DisplayControl for AppleDisplayControl {
    fn configure(&self, id: SessionId, req: &DisplayRequest) -> Result<Option<AppliedDisplay>> {
        let display = &self.display;
        let mut owner = self.state.owner.lock().unwrap();
        if owner.is_some_and(|s| s != id) {
            return Ok(None);
        }
        let mode = req
            .displays
            .first()
            .and_then(|d| d.preferred())
            .context("missing preferred mode")?;
        let (w, h) = (mode.pixel_width, mode.pixel_height);
        ensure!(
            vvv_desktop::is_valid_display_size(w, h),
            "unsupported display size {w}x{h}"
        );
        let (w, h) = (w.next_multiple_of(2), h.next_multiple_of(2));
        let pixels = (w as u16, h as u16);
        let points = match (
            u16::try_from(mode.point_width),
            u16::try_from(mode.point_height),
        ) {
            (Ok(x), Ok(y)) if x > 0 && y > 0 => (x, y),
            _ => pixels,
        };
        let layout = vvv_desktop::DisplayLayout {
            backing: pixels,
            logical: points,
            refresh_hz: vvv_desktop::clamp_refresh_hz(mode.refresh_hz, display.max_fps()),
        };
        if let Some(viewer) = self.state.viewer.lock().unwrap().upgrade() {
            viewer.layout(layout);
        } else {
            display.apply_layout(layout)?;
        }
        *self.state.preferred_layout.lock().unwrap() = Some(layout);
        *owner = Some(id);
        let size = display.screen.size_or_configured();
        let size = display
            .screen
            .views
            .get()
            .and_then(|r| r.borrow().canvas_for("Apple", size))
            .unwrap_or(size);
        Ok(Some(apple_display(&self.state, size)))
    }

    fn restore(&self, id: SessionId) -> Result<()> {
        let mut owner = self.state.owner.lock().unwrap();
        if *owner == Some(id) {
            *owner = None;
            *self.state.preferred_layout.lock().unwrap() = None;
        }
        Ok(())
    }
}

pub struct AppleView {
    screen: Arc<Screen>,
    state: Arc<AppleDisplayState>,
    cache: Mutex<cuda_scanout::overlay::ObserverFitCache>,
}

impl AppleView {
    pub fn new(screen: Arc<Screen>, state: Arc<AppleDisplayState>) -> Self {
        Self {
            screen,
            state,
            cache: Default::default(),
        }
    }

    fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        self.screen.views.get()?.borrow().canvas_for("Apple", guest)
    }
}

impl ExternalScreen<ScanoutBuffer> for AppleView {
    fn display(&self) -> AppliedDisplay {
        apple_display(&self.state, self.size())
    }

    fn size(&self) -> (u16, u16) {
        let guest = self.screen.size_or_configured();
        self.canvas(guest).unwrap_or(guest)
    }

    fn refresh_hz(&self) -> u32 {
        self.screen.refresh_hz()
    }

    fn frame_updates(&self) -> Option<apple_screen_sharing::source::FrameUpdates> {
        Some(self.screen.frame_updates())
    }

    fn last_input_elapsed(&self) -> Option<std::time::Duration> {
        self.screen.last_input_elapsed()
    }

    fn next_frame(
        &self,
        after: u64,
        timeout: std::time::Duration,
    ) -> Option<AppleFrame<ScanoutBuffer>> {
        let frame = self.screen.next_frame(after, timeout)?;
        let mut cache = self.cache.lock().unwrap();
        let (buffer, damage) = if let Some(canvas_size) =
            self.canvas((frame.buffer.width as u16, frame.buffer.height as u16))
        {
            let cursor = self
                .screen
                .views
                .get()
                .filter(|v| v.borrow().observing_protocol("Apple"))
                .and_then(|_| self.screen.seat.get())
                .and_then(|seat| seat.observer_cursor.lock().unwrap().clone());
            let fitted =
                match cache.fit_buffer(frame.seq, &frame.buffer, canvas_size, cursor.as_ref()) {
                    Ok(buffer) => buffer,
                    Err(e) => {
                        tracing::warn!("fitting Apple view: {e:#}");
                        return None;
                    }
                };
            (
                fitted,
                vec![AppleRect {
                    x: 0,
                    y: 0,
                    width: canvas_size.0.into(),
                    height: canvas_size.1.into(),
                }],
            )
        } else {
            cache.clear();
            let damage = frame
                .damage
                .into_iter()
                .map(|r| AppleRect {
                    x: r.x,
                    y: r.y,
                    width: r.width,
                    height: r.height,
                })
                .collect();
            (frame.buffer, damage)
        };
        Some(AppleFrame {
            seq: frame.seq,
            buffer: Arc::new(ScanoutBuffer(buffer)),
            damage,
            presented: frame.presented,
            requested_at: frame.requested_at,
            ready_at: frame.ready_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use cuda_scanout::buffer::DmabufBuffer;
    use std::time::Duration;
    use vvv_bridge_client::start_view_updates;
    use vvv_desktop::CursorImage;

    #[tokio::test]
    async fn idle_observer_cursor_moves_and_clears_on_handoff() -> Result<()> {
        let screen = Arc::new(Screen::default());
        let seat = Arc::new(ViewerSeat::default());
        start_view_updates(&screen, &seat)?;
        let size = (320, 200);
        screen.publish(
            DmabufBuffer::from_bgrx(size.0, size.1, vec![0; 320 * 200 * 4])?,
            apple_screen_sharing::capture::monotonic_now(),
        );
        let rdp = seat.join("RDP", || {}, |_| {});
        let apple = seat.join("Apple", || {}, |_| {});
        let view = AppleView::new(screen.clone(), Default::default());
        screen.cursor.lock().unwrap().replace(Arc::new(CursorImage {
            serial: 17,
            width: 1,
            height: 1,
            hotspot: (0, 0),
            pixels: vec![0xff123456],
        }));
        let mut after = 0;
        for (old, new) in [(100usize, 120usize), (120, 180)] {
            screen.set_pointer((new as i32, 100));
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    if let Some(f) = view.next_frame(after, Duration::ZERO) {
                        after = f.seq;
                        if f.buffer
                            .with_read(|g| {
                                let i = 100 * g.stride;
                                g.bytes()[i + new * 4..i + new * 4 + 3] == [0x56, 0x34, 0x12]
                                    && g.bytes()[i + old * 4..i + old * 4 + 3] == [0; 3]
                            })
                            .unwrap()
                        {
                            break;
                        }
                    }
                }
            })
            .await?;
        }
        apple.pointer(1, 1, (20, 20), || {});
        assert!(rdp.observing());
        let f = view.next_frame(0, Duration::ZERO).unwrap();
        f.buffer
            .with_read(|g| assert_eq!(&g.bytes()[100 * g.stride + 180 * 4..][..3], &[0; 3]))?;
        Ok(())
    }
}
