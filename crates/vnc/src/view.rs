use crate::video::ScanoutBuffer;
use anyhow::{Context, Result, ensure};
use apple_screen_sharing::{
    capture::Frame as AppleFrame,
    display::apple::DisplayRequest,
    encode::Rect as AppleRect,
    input::{Gesture, InputSink, ScrollEvent, TouchReport},
    rfb::{AppliedDisplay, Config, DisplayControl, SessionId},
    server::ExternalScreen,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use vvv_bridge_client::{GuestDisplay, Screen, Viewer, ViewerSeat};
use vvv_desktop::DisplayLayout;

#[derive(Default)]
struct SessionEntry {
    viewer: Weak<Viewer>,
    preferred_layout: Option<DisplayLayout>,
}

#[derive(Default)]
pub struct AppleDisplayState {
    sessions: Mutex<HashMap<SessionId, SessionEntry>>,
}

impl AppleDisplayState {
    pub fn set_viewer(&self, id: SessionId, viewer: Weak<Viewer>) {
        self.sessions.lock().unwrap().entry(id).or_default().viewer = viewer;
    }

    pub fn viewer(&self, id: SessionId) -> Option<Arc<Viewer>> {
        self.sessions
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|e| e.viewer.upgrade())
    }

    pub fn set_preferred_layout(&self, id: SessionId, layout: DisplayLayout) {
        self.sessions
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .preferred_layout = Some(layout);
    }

    pub fn preferred_layout(&self, id: SessionId) -> Option<DisplayLayout> {
        self.sessions
            .lock()
            .unwrap()
            .get(&id)
            .and_then(|e| e.preferred_layout)
    }

    pub fn remove(&self, id: SessionId) {
        self.sessions.lock().unwrap().remove(&id);
    }
}

pub fn apple_display(
    state: &AppleDisplayState,
    session: SessionId,
    pixels: (u16, u16),
) -> AppliedDisplay {
    let layout = state.preferred_layout(session);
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
    cfg.viewer_slot = None;
    cfg.session_input = Some(Arc::new(move |session, w, h| {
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
        state.set_viewer(session, Arc::downgrade(&viewer));
        Ok(Box::new(AppleInput {
            viewer,
            sink,
            extent: (w, h),
        }))
    }));
}

struct AppleInput {
    viewer: Arc<Viewer>,
    sink: Arc<Mutex<Box<dyn InputSink>>>,
    extent: (u32, u32),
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

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        self.viewer
            .input(|| self.sink.lock().unwrap().gesture(ev))
            .unwrap_or(Ok(()))
    }

    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        let first = report.touching().next();
        let down = if first.is_some() { 8 } else { 0 };
        let (x, y) = match first {
            Some(c) => {
                let scale = |v: u16, ext: u32| {
                    ((u64::from(v) * u64::from(ext.saturating_sub(1))) / 65535) as i32
                };
                (scale(c.x, self.extent.0), scale(c.y, self.extent.1))
            }
            None => (0, 0),
        };
        let send = || {
            self.viewer
                .pointer(8, down, (x, y), || self.sink.lock().unwrap().touch(report))
                .unwrap_or(Ok(()))
        };
        if down != 0 && cuda_scanout::overlay::Stamp::hit(x, y) {
            tokio::task::block_in_place(send)
        } else {
            send()
        }
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.extent = (w, h);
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
        if let Some(viewer) = self.state.viewer(id) {
            viewer.layout(layout);
        } else {
            display.apply_layout(layout)?;
        }
        self.state.set_preferred_layout(id, layout);
        let guest = display.screen.size_or_configured();
        let size = self
            .state
            .viewer(id)
            .and_then(|v| v.canvas(guest))
            .unwrap_or(guest);
        Ok(Some(apple_display(&self.state, id, size)))
    }

    fn restore(&self, id: SessionId) -> Result<()> {
        self.state.remove(id);
        Ok(())
    }
}

pub struct AppleView {
    session: SessionId,
    screen: Arc<Screen>,
    state: Arc<AppleDisplayState>,
    cache: Mutex<cuda_scanout::overlay::ObserverFitCache>,
}

impl AppleView {
    pub fn new(session: SessionId, screen: Arc<Screen>, state: Arc<AppleDisplayState>) -> Self {
        Self {
            session,
            screen,
            state,
            cache: Default::default(),
        }
    }

    fn viewer(&self) -> Option<Arc<Viewer>> {
        self.state.viewer(self.session)
    }

    fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        self.viewer()?.canvas(guest)
    }
}

impl ExternalScreen<ScanoutBuffer> for AppleView {
    fn display(&self) -> AppliedDisplay {
        apple_display(&self.state, self.session, self.size())
    }

    fn size(&self) -> (u16, u16) {
        let guest = self.screen.size_or_configured();
        self.canvas(guest).unwrap_or(guest)
    }

    fn refresh_hz(&self) -> u32 {
        let hz = self.screen.refresh_hz();
        self.state
            .preferred_layout(self.session)
            .map_or(hz, |layout| hz.min(layout.refresh_hz))
    }

    fn frame_updates(&self) -> Option<apple_screen_sharing::source::FrameUpdates> {
        Some(self.screen.frame_updates())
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
                .viewer()
                .filter(|v| v.observing())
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
        let apple = Arc::new(seat.join("Apple", || {}, |_| {}));
        let state = Arc::new(AppleDisplayState::default());
        state.set_viewer(1, Arc::downgrade(&apple));
        let view = AppleView::new(1, screen.clone(), state);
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

    #[tokio::test]
    async fn multiple_apple_clients_have_independent_views_and_handoff() -> Result<()> {
        let screen = Arc::new(Screen::default());
        let seat = Arc::new(ViewerSeat::default());
        start_view_updates(&screen, &seat)?;
        let state = Arc::new(AppleDisplayState::default());

        let v1 = Arc::new(seat.join("Apple", || {}, |_| {}));
        let v2 = Arc::new(seat.join("Apple", || {}, |_| {}));
        state.set_viewer(1, Arc::downgrade(&v1));
        state.set_viewer(2, Arc::downgrade(&v2));

        assert!(!v1.observing());
        assert!(v2.observing());

        screen.set_refresh_hz(120);
        let layout1 = DisplayLayout::from_rdp((1280, 720), None).with_refresh_hz(120);
        let layout2 = DisplayLayout::from_rdp((800, 600), None).with_refresh_hz(60);
        assert!(v1.layout(layout1));
        assert!(!v2.layout(layout2));
        state.set_preferred_layout(1, layout1);
        state.set_preferred_layout(2, layout2);

        screen.publish(
            DmabufBuffer::from_bgrx(1280, 720, vec![0; 1280 * 720 * 4])?,
            apple_screen_sharing::capture::monotonic_now(),
        );

        let view1 = AppleView::new(1, screen.clone(), state.clone());
        let view2 = AppleView::new(2, screen.clone(), state.clone());

        // Primary gets native guest size; observer gets its own preferred canvas size.
        assert_eq!(view1.size(), (1280, 720));
        assert_eq!(view2.size(), (800, 600));
        assert_eq!(view1.refresh_hz(), 120);
        assert_eq!(view2.refresh_hz(), 60);

        // Observer clicks Take Control: v2 becomes primary, v1 becomes observer.
        v2.pointer(1, 1, (20, 20), || {});
        assert!(v1.observing());
        assert!(!v2.observing());
        screen.set_refresh_hz(60);
        assert_eq!(view1.refresh_hz(), 60);
        assert_eq!(view2.refresh_hz(), 60);
        assert_eq!(view1.size(), (1280, 720));
        assert_eq!(view2.size(), (1280, 720));

        // Dropping v2 promotes v1 back to primary.
        drop(v2);
        state.remove(2);
        assert!(!v1.observing());
        assert_eq!(view1.size(), (1280, 720));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apple_input_forwards_touch_and_gesture_and_supports_touch_takeover() -> Result<()> {
        use apple_screen_sharing::input::TouchContact;

        #[derive(Default)]
        struct RecordingState {
            touches: Vec<TouchReport>,
            gestures: Vec<Gesture>,
            releases: usize,
        }

        struct RecordingSink(Arc<Mutex<RecordingState>>);

        impl InputSink for RecordingSink {
            fn key(&mut self, _: bool, _: u32, _: Option<u16>) -> Result<()> {
                Ok(())
            }
            fn pointer(&mut self, _: i32, _: i32, _: u8) -> Result<()> {
                Ok(())
            }
            fn scroll(&mut self, _: &ScrollEvent) -> Result<()> {
                Ok(())
            }
            fn gesture(&mut self, ev: &Gesture) -> Result<()> {
                self.0.lock().unwrap().gestures.push(*ev);
                Ok(())
            }
            fn touch(&mut self, report: &TouchReport) -> Result<()> {
                self.0.lock().unwrap().touches.push(*report);
                Ok(())
            }
            fn set_extent(&mut self, _: u32, _: u32) {}
            fn release_all(&mut self) -> Result<()> {
                self.0.lock().unwrap().releases += 1;
                Ok(())
            }
        }

        fn single_touch(x: u16, y: u16) -> TouchReport {
            let mut slots = [TouchContact::default(); 5];
            slots[0] = TouchContact {
                id: 0,
                resting: false,
                touching: true,
                in_range: true,
                x,
                y,
            };
            TouchReport {
                display: 0,
                count: 1,
                max_contacts: 5,
                slots,
            }
        }

        let seat = Arc::new(ViewerSeat::default());
        let rec1 = Arc::new(Mutex::new(RecordingState::default()));
        let rec2 = Arc::new(Mutex::new(RecordingState::default()));
        let sink1: Arc<Mutex<Box<dyn InputSink>>> =
            Arc::new(Mutex::new(Box::new(RecordingSink(rec1.clone()))));
        let sink2: Arc<Mutex<Box<dyn InputSink>>> =
            Arc::new(Mutex::new(Box::new(RecordingSink(rec2.clone()))));

        let reset1 = sink1.clone();
        let v1 = Arc::new(seat.join(
            "Apple",
            move || {
                reset1.lock().unwrap().release_all().unwrap();
            },
            |_| {},
        ));
        let reset2 = sink2.clone();
        let v2 = Arc::new(seat.join(
            "Apple",
            move || {
                reset2.lock().unwrap().release_all().unwrap();
            },
            |_| {},
        ));

        let mut input1 = AppleInput {
            viewer: v1.clone(),
            sink: sink1,
            extent: (1000, 1000),
        };
        let mut input2 = AppleInput {
            viewer: v2.clone(),
            sink: sink2,
            extent: (1000, 1000),
        };

        // Primary session forwards both touch and gesture events.
        let center_touch = single_touch(32768, 32768);
        let zoom = Gesture::SmartZoom { x: 100, y: 100 };
        input1.touch(&center_touch)?;
        input1.gesture(&zoom)?;
        assert_eq!(rec1.lock().unwrap().touches.len(), 1);
        assert_eq!(rec1.lock().unwrap().gestures, vec![zoom]);

        let lift = TouchReport {
            display: 0,
            count: 0,
            max_contacts: 5,
            slots: [TouchContact::default(); 5],
        };

        // Observer touches outside the Take Control stamp and gestures are ignored.
        input2.touch(&center_touch)?;
        input2.touch(&lift)?;
        input2.gesture(&zoom)?;
        assert!(v2.observing());
        assert!(rec2.lock().unwrap().touches.is_empty());
        assert!(rec2.lock().unwrap().gestures.is_empty());

        // Observer tapping inside the Take Control stamp (scaled to ~(20, 20)) promotes v2.
        let stamp_touch = single_touch(1315, 1315);
        input2.touch(&stamp_touch)?;
        assert!(!v2.observing());
        assert!(v1.observing());
        assert_eq!(rec1.lock().unwrap().releases, 1);
        // The takeover tap itself is consumed by the badge, not leaked into the guest.
        assert!(rec2.lock().unwrap().touches.is_empty());

        // The lift of the takeover tap is also suppressed; subsequent touches and gestures forward.
        input2.touch(&lift)?;
        assert!(rec2.lock().unwrap().touches.is_empty());
        input2.touch(&center_touch)?;
        input2.gesture(&zoom)?;
        assert_eq!(rec2.lock().unwrap().touches, vec![center_touch]);
        assert_eq!(rec2.lock().unwrap().gestures, vec![zoom]);
        Ok(())
    }
}
