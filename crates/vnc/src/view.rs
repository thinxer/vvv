use crate::gestures::ViewerGestures;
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
use std::time::{Duration, Instant};
#[cfg(test)]
use vvv_bridge_client::ViewerSeat;
use vvv_bridge_client::{GestureRoute, InputDevice, Screen, TouchDevice, Viewer, VirtioInput};
use vvv_desktop::DisplayLayout;
use vvv_mux::{Controls, Guest, TrackpadMotion, TrackpadPhase};

const RESUME_WINDOW: Duration = Duration::from_secs(30);

#[derive(Default)]
struct SessionEntry {
    viewer: Weak<Viewer>,
    preferred_layout: Option<DisplayLayout>,
    mux: Option<(String, Arc<Controls>)>,
}

#[derive(Default)]
pub struct AppleDisplayState {
    sessions: Mutex<HashMap<SessionId, SessionEntry>>,
    recent: Mutex<HashMap<String, (Instant, Guest)>>,
}

impl AppleDisplayState {
    fn set_viewer(
        &self,
        id: SessionId,
        viewer: Weak<Viewer>,
        mux: Option<(String, Arc<Controls>)>,
    ) {
        let mut sessions = self.sessions.lock().unwrap();
        let entry = sessions.entry(id).or_default();
        entry.viewer = viewer;
        entry.mux = mux;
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

    fn take_guest(&self, username: &str, now: Instant) -> Option<Guest> {
        let mut recent = self.recent.lock().unwrap();
        recent.retain(|_, (expires, _)| *expires > now);
        recent.remove(username).map(|(_, guest)| guest)
    }

    fn remember_guest(&self, username: String, guest: Option<Guest>, now: Instant) {
        let mut recent = self.recent.lock().unwrap();
        if let Some(guest) = guest {
            recent.insert(username, (now + RESUME_WINDOW, guest));
        } else {
            recent.remove(&username);
        }
    }

    pub fn remove(&self, id: SessionId) {
        let entry = self.sessions.lock().unwrap().remove(&id);
        if let Some((username, controls)) = entry.and_then(|e| e.mux) {
            self.remember_guest(username, controls.current_guest(), Instant::now());
        }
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

pub(super) fn configure_apple_seat(
    cfg: &mut Config,
    state: Arc<AppleDisplayState>,
    targets: crate::Targets,
) {
    cfg.session_input = Some(Arc::new(move |session, username, w, h| {
        let target = targets(session);
        let device = |kind| Arc::new(VirtioInput::new(target.bridge.clone(), kind));
        let input = crate::input::GuestInput::new(
            target.screen.clone(),
            target.bridge.clone(),
            device(InputDevice::Keyboard),
            device(InputDevice::Tablet),
            target.mux.as_ref().map_or_else(
                || Arc::new(TouchDevice::new(target.bridge.clone())),
                |m| m.touch.clone(),
            ),
            w,
            h,
        );
        let sink: Arc<Mutex<Box<dyn InputSink>>> = Arc::new(Mutex::new(Box::new(input)));
        let reset = sink.clone();
        let resize = target.display;
        let controls = target.mux.as_ref().map(|m| m.controls.clone());
        let picker = controls.clone();
        let viewer = Arc::new(target.seat.join(
            "Apple",
            move || {
                if let Err(e) = reset.lock().unwrap().release_all() {
                    tracing::warn!("releasing Apple input: {e:#}");
                }
            },
            move |layout| {
                let result = match &picker {
                    Some(m) => match m.layout(layout) {
                        Some(l) => resize.replay_layout(l),
                        None => return,
                    },
                    None => resize.apply_layout(layout),
                };
                if let Err(e) = result {
                    tracing::warn!("Apple resize: {e:#}");
                }
            },
        ));
        if let Some(mux) = target.mux {
            // A new socket starts with a fresh seat. Only the next authenticated
            // login for this user may take the previous guest selection.
            if let Some(guest) = state.take_guest(username, Instant::now()) {
                mux.controls.resume(guest);
            }
            mux.activate()?;
        }
        state.set_viewer(
            session,
            Arc::downgrade(&viewer),
            controls.clone().map(|c| (username.to_owned(), c)),
        );
        Ok(Box::new(AppleInput {
            gestures: ViewerGestures::default(),
            screen: target.screen,
            viewer,
            controls,
            sink,
            extent: (w, h),
        }))
    }));
}

struct AppleInput {
    gestures: ViewerGestures,
    screen: Arc<Screen>,
    controls: Option<Arc<vvv_mux::Controls>>,
    viewer: Arc<Viewer>,
    sink: Arc<Mutex<Box<dyn InputSink>>>,
    extent: (u32, u32),
}

fn trackpad_phase(phase: u64) -> TrackpadPhase {
    match phase {
        1 => TrackpadPhase::Begin,
        4 => TrackpadPhase::End,
        8 => TrackpadPhase::Cancel,
        // Older magnify reports use Begin/End around phase-less updates.
        _ => TrackpadPhase::Update,
    }
}

type TrackpadEvent = ((u16, u16), TrackpadPhase, TrackpadMotion);

fn trackpad_gesture(event: &Gesture) -> Option<TrackpadEvent> {
    use TrackpadPhase::*;
    match *event {
        Gesture::Begin { x, y, .. } => Some(((x, y), Begin, TrackpadMotion::Boundary)),
        Gesture::End { x, y, .. } => Some(((x, y), End, TrackpadMotion::Boundary)),
        // Screen Sharing sends the pointer in framebuffer pixels even at 2x.
        // ViewerGestures has already accumulated incremental magnification.
        Gesture::Magnify {
            magnification,
            x,
            y,
            phase,
            ..
        } => Some((
            (x, y),
            trackpad_phase(phase),
            TrackpadMotion::Magnify(magnification),
        )),
        Gesture::GestureScroll {
            dx,
            dy,
            natural,
            phase,
            x,
            y,
            ..
        } => {
            // With natural scrolling the raw pan and point deltas have
            // the same signs. The picker uses picture displacement.
            let sign = if natural { 1.0 } else { -1.0 };
            Some((
                (x, y),
                trackpad_phase(phase.into()),
                TrackpadMotion::Scroll {
                    dx: f64::from(dx) * sign,
                    dy: f64::from(dy) * sign,
                },
            ))
        }
        Gesture::Swipe {
            motion,
            swipe_mask: 4,
            progress,
            x,
            y,
        } if motion != 2 && progress.is_finite() && progress.abs() >= 0.5 => Some((
            (x, y),
            End,
            TrackpadMotion::Swipe {
                next: progress < 0.0,
            },
        )),
        _ => None,
    }
}

fn trackpad_scroll(event: &ScrollEvent) -> Option<TrackpadEvent> {
    // Ordinary wheel detents have no finger phases.
    let phase = if event.momentum_phase != 0 {
        TrackpadPhase::Momentum
    } else if event.scroll_phase != 0 {
        trackpad_phase(event.scroll_phase.into())
    } else {
        return None;
    };
    Some((
        // Like magnify, the origin is already in framebuffer pixels at 2x.
        (event.x, event.y),
        phase,
        TrackpadMotion::Scroll {
            dx: f64::from(event.point_x),
            dy: f64::from(event.point_y),
        },
    ))
}

impl AppleInput {
    fn mux_trackpad(&self, event: Option<TrackpadEvent>) -> bool {
        self.controls.as_ref().is_some_and(|m| match event {
            Some((point, phase, motion)) => m.trackpad(point, phase, motion),
            None => m.interrupt(),
        })
    }
}

impl InputSink for AppleInput {
    fn disconnect_requested(&self) -> bool {
        self.controls
            .as_ref()
            .is_some_and(|m| m.disconnect_requested())
    }

    fn key(&mut self, down: bool, sym: u32, code: Option<u16>) -> Result<()> {
        if let Some(m) = &self.controls {
            use apple_screen_sharing::input::{
                evdev::{KEY_LEFTCTRL, KEY_RIGHTCTRL},
                keysym, kvk,
            };
            let modifier = code
                .and_then(kvk::modifier)
                .or_else(|| keysym::modifier(sym));
            let key = match modifier {
                Some(k) if k.key == keysym::ModKey::Control => {
                    if k.right {
                        KEY_RIGHTCTRL
                    } else {
                        KEY_LEFTCTRL
                    }
                }
                _ => code
                    .and_then(kvk::to_evdev)
                    .or_else(|| keysym::fixed(sym))
                    .or_else(|| keysym::us(sym).map(|k| k.0))
                    .unwrap_or(0),
            };
            if m.key(key as u16, down) {
                return Ok(());
            }
        }
        self.viewer
            .input(|| self.sink.lock().unwrap().key(down, sym, code))
            .unwrap_or(Ok(()))
    }

    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
        if let Some(m) = &self.controls {
            if buttons & !3 != 0 {
                m.interrupt();
            }
            // Screen Sharing uses Mac order (left, right, middle).
            if m.pointer(x, y, Some(buttons & 1 != 0), Some(buttons & 2 != 0)) {
                return Ok(());
            }
        }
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
        let trackpad = self.screen.gesture_route() == GestureRoute::Contacts;
        if !self.gestures.scroll(event, trackpad) || self.mux_trackpad(trackpad_scroll(event)) {
            return Ok(());
        }
        self.viewer
            .input(|| self.sink.lock().unwrap().scroll(event))
            .unwrap_or(Ok(()))
    }

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        let route = self.screen.gesture_route();
        let direct = route == GestureRoute::Mac;
        // This device uses the complete point stream, including momentum.
        // Suppress the paired raw pan before it can claim the scroll begin.
        if direct && matches!(ev, Gesture::GestureScroll { .. }) {
            return Ok(());
        }
        let trackpad = route == GestureRoute::Contacts;
        let Some(event) = self.gestures.gesture(*ev, trackpad) else {
            return Ok(());
        };
        if self.mux_trackpad(trackpad_gesture(&event)) {
            return Ok(());
        }
        // The picker needs cumulative zoom. The virtual Mac accepts each
        // incremental change from the viewer, including the value on lift.
        let guest = if direct { ev } else { &event };
        self.viewer
            .input(|| self.sink.lock().unwrap().gesture(guest))
            .unwrap_or(Ok(()))
    }

    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        if let Some(m) = &self.controls {
            tracing::trace!(target: "vvv_mux::touch", contacts = report.touching().count(), "Apple touch");
            if m.touch(
                crate::input::contacts(report),
                vvv_mux::TouchUpdate::Snapshot,
            ) {
                return Ok(());
            }
        }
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
        self.gestures = ViewerGestures::default();
        if let Some(m) = &self.controls {
            m.reset()
        }
        self.viewer
            .input(|| self.sink.lock().unwrap().release_all())
            .unwrap_or(Ok(()))
    }
}

pub struct AppleDisplayControl {
    targets: crate::Targets,
    state: Arc<AppleDisplayState>,
}

impl AppleDisplayControl {
    pub(super) fn new(targets: crate::Targets, state: Arc<AppleDisplayState>) -> Self {
        Self { targets, state }
    }
}

impl DisplayControl for AppleDisplayControl {
    fn set_hdr(&self, id: SessionId, enabled: bool) {
        if let Some(viewer) = self.state.viewer(id) {
            viewer.set_hdr(enabled);
            if let Some(mux) = (self.targets)(id).mux {
                mux.controls.set_hdr(enabled);
            }
        }
    }

    fn configure(&self, id: SessionId, req: &DisplayRequest) -> Result<Option<AppliedDisplay>> {
        let target = (self.targets)(id);
        let display = target.display;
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
        if target.mux.is_some() {
            return Ok(Some(apple_display(&self.state, id, pixels)));
        }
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
    pub mux: Option<Arc<vvv_mux::Desktop>>,
    session: SessionId,
    screen: Arc<Screen>,
    state: Arc<AppleDisplayState>,
    cache: Mutex<cuda_scanout::overlay::ObserverFitCache>,
}

impl AppleView {
    pub fn new(session: SessionId, screen: Arc<Screen>, state: Arc<AppleDisplayState>) -> Self {
        Self {
            session,
            mux: None,
            screen,
            state,
            cache: Default::default(),
        }
    }

    fn viewer(&self) -> Option<Arc<Viewer>> {
        self.state.viewer(self.session)
    }

    fn canvas(&self, guest: (u16, u16)) -> Option<(u16, u16)> {
        if self.mux.is_some() {
            return None;
        }
        self.viewer()?.canvas(guest)
    }
}

impl ExternalScreen<ScanoutBuffer> for AppleView {
    fn audio_source(&self) -> Option<Arc<dyn apple_screen_sharing::audio::AudioSource>> {
        Some(Arc::new(crate::video::DesktopAudioSource(
            self.screen.audio.clone(),
        )))
    }

    fn display(&self) -> AppliedDisplay {
        apple_display(&self.state, self.session, self.size())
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
    use vvv_bridge_client::start_view_updates;
    use vvv_desktop::CursorImage;

    #[test]
    fn trackpad_maps_apple_phases_and_only_completed_horizontal_swipes() {
        use TrackpadPhase::*;

        for (phase, expected) in [(0, Update), (1, Begin), (2, Update), (4, End), (8, Cancel)] {
            let pinch = Gesture::Magnify {
                magnification: -0.25,
                x: 100,
                y: 200,
                phase,
                mask: 4,
            };
            assert_eq!(
                trackpad_gesture(&pinch),
                Some(((100, 200), expected, TrackpadMotion::Magnify(-0.25)))
            );
        }
        let swipe = |motion, swipe_mask, progress| {
            trackpad_gesture(&Gesture::Swipe {
                motion,
                swipe_mask,
                progress,
                x: 100,
                y: 200,
            })
        };
        assert_eq!(swipe(2, 4, 0.9), None);
        assert_eq!(swipe(0, 2, 0.9), None);
        assert_eq!(swipe(0, 4, 0.2), None);
        for (progress, next) in [(-0.8, true), (0.8, false)] {
            assert_eq!(
                swipe(0, 4, progress),
                Some(((100, 200), End, TrackpadMotion::Swipe { next }))
            );
        }
    }

    #[test]
    fn trackpad_scroll_distinguishes_fingers_momentum_and_wheel_detents() {
        let mut scroll = ScrollEvent {
            x: 12,
            y: 34,
            point_x: -40,
            point_y: 3,
            ..Default::default()
        };
        assert_eq!(trackpad_scroll(&scroll), None);
        scroll.scroll_phase = 2;
        let motion = TrackpadMotion::Scroll { dx: -40.0, dy: 3.0 };
        assert_eq!(
            trackpad_scroll(&scroll),
            Some(((12, 34), TrackpadPhase::Update, motion))
        );
        for (natural, dx, dy) in [(true, -40.0, 3.0), (false, 40.0, -3.0)] {
            let pan = Gesture::GestureScroll {
                dx,
                dy,
                dz: 0.0,
                natural,
                phase: 2,
                mask: 0,
                x: 12,
                y: 34,
            };
            assert_eq!(
                trackpad_gesture(&pan),
                Some(((12, 34), TrackpadPhase::Update, motion))
            );
        }
        scroll.momentum_phase = 1;
        assert_eq!(
            trackpad_scroll(&scroll),
            Some(((12, 34), TrackpadPhase::Momentum, motion))
        );
    }

    #[test]
    fn mux_resume_is_per_user_once_and_expires_at_thirty_seconds() {
        let state = AppleDisplayState::default();
        let now = Instant::now();
        let guest = Guest {
            name: "demo".into(),
            socket: "streamer.sock".into(),
            shm: true,
            max_fps: 60,
            vmapple: Some(false),
            supervisor_pid: 7,
        };
        state.remember_guest("alice".into(), Some(guest.clone()), now);
        assert_eq!(state.take_guest("bob", now), None);
        let before = now + Duration::from_millis(29_999);
        assert_eq!(state.take_guest("alice", before), Some(guest.clone()));
        assert_eq!(state.take_guest("alice", before), None);

        state.remember_guest("alice".into(), Some(guest.clone()), now);
        assert_eq!(
            state.take_guest("alice", now + Duration::from_secs(30)),
            None
        );

        // Closing a viewer on the grid clears a previous selection for this login.
        state.remember_guest("alice".into(), Some(guest), now);
        state.set_viewer(1, Weak::new(), Some(("alice".into(), Arc::default())));
        state.remove(1);
        assert_eq!(state.take_guest("alice", now), None);
    }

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
        state.set_viewer(1, Arc::downgrade(&apple), None);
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
        state.set_viewer(1, Arc::downgrade(&v1), None);
        state.set_viewer(2, Arc::downgrade(&v2), None);

        assert!(!v1.observing());
        assert!(v2.observing());

        let layout1 = DisplayLayout::from_rdp((1280, 720), None);
        let layout2 = DisplayLayout::from_rdp((800, 600), None);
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

        // Observer clicks Take Control: v2 becomes primary, v1 becomes observer.
        v2.pointer(1, 1, (20, 20), || {});
        assert!(v1.observing());
        assert!(!v2.observing());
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
            scrolls: Vec<ScrollEvent>,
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
            fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
                self.0.lock().unwrap().scrolls.push(*event);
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
            gestures: ViewerGestures::default(),
            screen: Arc::default(),
            controls: None,
            viewer: v1.clone(),
            sink: sink1,
            extent: (1000, 1000),
        };
        let mut input2 = AppleInput {
            gestures: ViewerGestures::default(),
            screen: Arc::default(),
            controls: None,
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

        // A paired raw pan arriving first must not consume the point begin.
        input2.screen.set_gesture_route(GestureRoute::Mac);
        input2.gesture(&Gesture::GestureScroll {
            dx: 0.0,
            dy: 3.0,
            dz: 0.0,
            natural: true,
            phase: 1,
            mask: 0,
            x: 12,
            y: 34,
        })?;
        let scroll = ScrollEvent {
            scroll_phase: 1,
            point_y: 1,
            ..Default::default()
        };
        input2.scroll(&scroll)?;
        assert_eq!(rec2.lock().unwrap().scrolls, vec![scroll]);
        assert_eq!(rec2.lock().unwrap().gestures, vec![zoom]);
        Ok(())
    }
}
