use anyhow::Result;
use apple_screen_sharing::input::{
    Gesture, InputSink, ScrollEvent, TouchReport,
    evdev::{BTN_EXTRA, BTN_SIDE, KEY_0, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT},
    pointer::{Axis, PointerEngine, PtrAction},
};
use std::sync::Arc;
use vvv_bridge_client::{
    ABS_X, ABS_Y, ActiveMacGestures, GestureRoute, InputSender, MacGesture, Screen, ScrollPhase,
    TouchContact, TouchDevice, TrackpadTransform, VirtioInput, VirtioInputEvent,
};
use vvv_desktop::wheel::Wheel;

#[derive(Default)]
struct ShiftBridge {
    phys_left: bool,
    phys_right: bool,
    sent_left: bool,
    sent_right: bool,
}

impl ShiftBridge {
    fn apply(
        &mut self,
        actions: Vec<KbAction>,
        mut emit: impl FnMut(u32, bool) -> Result<()>,
    ) -> Result<()> {
        for action in actions {
            match action {
                KbAction::Key { code, down } => {
                    match code {
                        KEY_LEFTSHIFT => {
                            self.phys_left = down;
                            if self.sent_left != down {
                                self.sent_left = down;
                                emit(KEY_LEFTSHIFT, down)?;
                            }
                        }
                        KEY_RIGHTSHIFT => {
                            self.phys_right = down;
                            if self.sent_right != down {
                                self.sent_right = down;
                                emit(KEY_RIGHTSHIFT, down)?;
                            }
                        }
                        _ => emit(code, down)?,
                    }
                }
                KbAction::Modifiers { depressed, .. } => {
                    let want_shift = depressed & MOD_SHIFT != 0;
                    let sent_shift = self.sent_left || self.sent_right;
                    if want_shift && !sent_shift {
                        if self.phys_right && !self.phys_left {
                            self.sent_right = true;
                            emit(KEY_RIGHTSHIFT, true)?;
                        } else {
                            self.sent_left = true;
                            emit(KEY_LEFTSHIFT, true)?;
                        }
                    } else if !want_shift && sent_shift {
                        if self.sent_left {
                            self.sent_left = false;
                            emit(KEY_LEFTSHIFT, false)?;
                        }
                        if self.sent_right {
                            self.sent_right = false;
                            emit(KEY_RIGHTSHIFT, false)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// 15 points per detent, with 120 high-resolution units per detent.
const UNITS_PER_POINT: f64 = 8.0;

fn append_wheel(events: &mut Vec<VirtioInputEvent>, wheel: &mut Wheel, [x, y]: [i32; 2]) {
    wheel.report(x, y, |kind, code, value| {
        events.push(VirtioInputEvent::new(kind, code, value));
    });
}

fn send_pointer_actions(
    tablet: &VirtioInput,
    wheel: &mut Wheel,
    actions: Vec<PtrAction>,
    phase: Option<ScrollPhase>,
) -> Result<()> {
    let mut events = Vec::new();
    let mut scroll = [0; 2];
    for action in actions {
        match action {
            PtrAction::Motion {
                x,
                y,
                width,
                height,
            } => {
                let abs = |pos: u32, extent: u32| {
                    (pos as i64 * 32767 / i64::from(extent.saturating_sub(1).max(1))) as i32
                };
                events.push(VirtioInputEvent::abs(ABS_X, abs(x, width)));
                events.push(VirtioInputEvent::abs(ABS_Y, abs(y, height)));
            }
            PtrAction::Button { code, pressed } => {
                events.push(VirtioInputEvent::key(code as u16, pressed));
            }
            PtrAction::AxisDiscrete { axis, steps, .. } => {
                // Physical detents must not cancel a trackpad remainder.
                let units = match axis {
                    Axis::Vertical => [0, -steps * 120],
                    Axis::Horizontal => [steps * 120, 0],
                };
                append_wheel(&mut events, &mut Wheel::default(), units);
            }
            PtrAction::Axis { axis, value } => match axis {
                Axis::Vertical => scroll[1] = (-value * UNITS_PER_POINT).round() as i32,
                Axis::Horizontal => scroll[0] = (value * UNITS_PER_POINT).round() as i32,
            },
        }
    }
    if !events.is_empty() {
        tablet.report_events(&events)?;
    }
    send_scroll(tablet, wheel, scroll, phase)
}

fn finger_phase(phase: u32) -> Option<ScrollPhase> {
    match phase {
        // Core Graphics may send MayBegin on contact before any movement.
        1 | 128 => Some(ScrollPhase::Begin),
        2 => Some(ScrollPhase::Update),
        4 => Some(ScrollPhase::End),
        8 => Some(ScrollPhase::Cancel),
        _ => None,
    }
}

fn send_scroll(
    tablet: &VirtioInput,
    wheel: &mut Wheel,
    units: [i32; 2],
    phase: Option<ScrollPhase>,
) -> Result<()> {
    if units == [0, 0] && phase.is_none() {
        return Ok(());
    }
    let mut events = Vec::with_capacity(6);
    events.push(VirtioInputEvent::SCROLL_GESTURE);
    if let Some(phase) = phase {
        events.push(phase.marker());
    }
    append_wheel(&mut events, wheel, units);
    tablet.report_events(&events)
}

const MAGNIFY_STEP: f64 = 0.08;

#[derive(Default)]
struct GestureState {
    zoom_steps: i8,
    // Absolute values for the shared contact pair, updated on separate axes.
    magnification: Option<f64>,
    rotation: Option<f64>,
    active_axes: u8,
    scroll_remainder: [f64; 2],
}

impl GestureState {
    fn scroll(&mut self, dx: f32, dy: f32, natural: bool, phase: u32) -> [i32; 2] {
        if phase == 1 || phase == 8 {
            self.scroll_remainder = [0.0; 2];
        }
        if phase == 8 {
            return [0; 2];
        }
        // Subtype 8 sends fractional motion. Carry the rounding error on
        // each axis so splitting motion into more samples preserves travel.
        let scale = if natural {
            UNITS_PER_POINT
        } else {
            -UNITS_PER_POINT
        };
        let mut convert = |axis: usize, delta: f32| {
            if !delta.is_finite() || delta == 0.0 {
                return 0;
            }
            let total = f64::from(delta) * scale + self.scroll_remainder[axis];
            let units = total.round_ties_even();
            self.scroll_remainder[axis] = total - units;
            units as i32
        };
        // As with point scrolls, CG positive X means left while evdev
        // positive horizontal wheel motion means right.
        let units = [convert(0, -dx), convert(1, dy)];
        if phase == 4 {
            self.scroll_remainder = [0.0; 2];
        }
        units
    }

    fn magnify(&mut self, amount: f64, phase: u64) -> i16 {
        if phase == 1 {
            self.zoom_steps = 0;
        }
        // The amount is relative to touchdown. A zero on lift ends the
        // pinch without undoing the guest's zoom.
        let mut delta = 0;
        if amount.is_finite() && phase != 8 && !(phase == 4 && amount == 0.0) {
            // Bound the number of wheel events even for extreme input.
            let steps = (amount / MAGNIFY_STEP) as i8;
            delta = i16::from(steps) - i16::from(self.zoom_steps);
            self.zoom_steps = steps;
        }
        if matches!(phase, 4 | 8) {
            self.zoom_steps = 0;
        }
        delta
    }
}

pub(super) fn contacts(report: &TouchReport) -> impl Iterator<Item = TouchContact> + '_ {
    report.touching().map(|c| TouchContact { id: c.id, x: c.x, y: c.y })
}

pub struct GuestInput {
    screen: Arc<Screen>,
    bridge: InputSender,
    keys: Arc<VirtioInput>,
    keyboard: KeyboardEngine,
    shift: ShiftBridge,
    pointer: PointerEngine,
    pointer_extent: (u32, u32),
    held_buttons: u8,
    suppressed_buttons: u8,
    wheel: Wheel,
    tablet: Arc<VirtioInput>,
    touch: Arc<TouchDevice>,
    gesture: GestureState,
    mac_gestures: ActiveMacGestures,
}

impl GuestInput {
    pub fn new(
        screen: Arc<Screen>,
        bridge: InputSender,
        keys: Arc<VirtioInput>,
        tablet: Arc<VirtioInput>,
        touch: Arc<TouchDevice>,
        w: u32,
        h: u32,
    ) -> Self {
        Self {
            screen,
            bridge,
            keys,
            tablet,
            touch,
            keyboard: KeyboardEngine::new(Default::default()),
            shift: ShiftBridge::default(),
            pointer: PointerEngine::new(
                apple_screen_sharing::input::PointerConfig {
                    momentum: true,
                    ..Default::default()
                },
                w,
                h,
            ),
            wheel: Default::default(),
            pointer_extent: (w, h),
            held_buttons: 0,
            suppressed_buttons: 0,
            gesture: GestureState::default(),
            mac_gestures: ActiveMacGestures::default(),
        }
    }

    fn send_mac_gesture(&mut self, event: MacGesture) -> Result<()> {
        if event.is_valid() {
            self.bridge.send(
                vvv_bridge_client::InputDevice::MacGesture,
                &event.to_le_bytes(),
            )?;
            self.mac_gestures.observe(event);
        }
        Ok(())
    }

    fn send_transform(&self, transform: TrackpadTransform) -> Result<()> {
        self.bridge.send(
            vvv_bridge_client::InputDevice::Trackpad,
            &transform.to_le_bytes(),
        )?;
        Ok(())
    }

    fn end_transform(&mut self) -> Result<()> {
        if self.gesture.active_axes != 0 {
            self.gesture.active_axes = 0;
            self.gesture.magnification = None;
            self.gesture.rotation = None;
            self.send_transform(TrackpadTransform::END)?;
        }
        Ok(())
    }

    fn transform(&mut self, rotating: bool, amount: f64, phase: u64) -> Result<()> {
        let axis = if rotating { 2 } else { 1 };
        if self.gesture.active_axes & axis == 0 || matches!(phase, 4 | 8) {
            tracing::debug!(target: "vvv_vnc::trackpad", rotating, phase, "trackpad transform boundary");
        }
        if phase == 8 {
            return self.end_transform();
        }
        if phase == 1 && self.gesture.active_axes & axis != 0 {
            self.end_transform()?;
        }
        // Magnification is cumulative here. Rotation is incremental in
        // degrees. A zero on lift only marks the gesture boundary.
        let ending = phase == 4;
        if amount.is_finite() && !(ending && amount == 0.0) {
            let state = &mut self.gesture;
            let value = if rotating {
                &mut state.rotation
            } else {
                &mut state.magnification
            };
            let amount = if rotating {
                (value.unwrap_or_default() + amount % 360.0) % 360.0
            } else {
                amount
            };
            if *value != Some(amount) {
                *value = Some(amount);
                state.active_axes |= axis;
                let transform = TrackpadTransform {
                    scale: (1.0 + state.magnification.unwrap_or_default()).clamp(0.1, 4.0) as f32,
                    rotation_degrees: state.rotation.unwrap_or_default() as f32,
                };
                self.send_transform(transform)?;
            }
        }
        if ending {
            if self.gesture.active_axes & !axis == 0 {
                return self.end_transform();
            }
            self.gesture.active_axes &= !axis;
        }
        Ok(())
    }

    fn emit_zoom_step(&mut self, zoom_in: bool) -> Result<()> {
        self.keys.key(KEY_LEFTCTRL, true)?;
        let mut events = Vec::new();
        let units = [0, if zoom_in { 120 } else { -120 }];
        append_wheel(&mut events, &mut Wheel::default(), units);
        let res = self.tablet.report_events(&events);
        let up = self.keys.key(KEY_LEFTCTRL, false);
        res.and(up)
    }
}

impl InputSink for GuestInput {
    fn key(&mut self, down: bool, sym: u32, code: Option<u16>) -> Result<()> {
        let actions = self.keyboard.key(down, sym, code);
        self.shift.apply(actions, |c, d| self.keys.key(c, d))
    }

    fn pointer(&mut self, mut x: i32, mut y: i32, mut buttons: u8) -> Result<()> {
        if self.screen.has_viewer_canvas() {
            let Some(view) = self.screen.viewport() else {
                return Ok(());
            };
            let extent = (u32::from(view.guest.0), u32::from(view.guest.1));
            if self.pointer_extent != extent {
                self.set_extent(extent.0, extent.1);
            }
            self.suppressed_buttons &= buttons;
            let outside = !view.contains((x, y));
            if outside {
                self.suppressed_buttons |= buttons & !self.held_buttons;
                if self.held_buttons == 0 {
                    return Ok(());
                }
            }
            buttons &= !self.suppressed_buttons;
            self.held_buttons = buttons & 7;
            (x, y) = view.to_guest((x, y));
        }
        self.screen.set_pointer_local((x, y), &self.bridge);
        send_pointer_actions(
            &self.tablet,
            &mut self.wheel,
            self.pointer.pointer(x, y, buttons),
            None,
        )
    }

    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        if event.scroll_phase != 0 || event.momentum_phase != 0 {
            match self.screen.gesture_route() {
                GestureRoute::Pending => return Ok(()),
                GestureRoute::Mac => {
                    return self.send_mac_gesture(MacGesture::Scroll {
                        phase: event.scroll_phase.try_into().unwrap_or(u8::MAX),
                        momentum: event.momentum_phase.try_into().unwrap_or(u8::MAX),
                        x: event.point_x,
                        y: event.point_y,
                    });
                }
                GestureRoute::Wheel | GestureRoute::Contacts => {}
            }
        }
        let phase = match event.momentum_phase {
            0 => finger_phase(event.scroll_phase),
            3 => Some(ScrollPhase::MomentumEnd),
            _ => Some(ScrollPhase::Momentum),
        };
        send_pointer_actions(
            &self.tablet,
            &mut self.wheel,
            self.pointer.scroll(event),
            phase,
        )
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.pointer_extent = (w, h);
        self.pointer.set_extent(w, h);
    }

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        let route = self.screen.gesture_route();
        if route == GestureRoute::Pending {
            return Ok(());
        }
        if route == GestureRoute::Mac {
            // The picker has already handled its gestures. Only send events
            // represented by the guest HID service, never shortcut emulation.
            return match *ev {
                Gesture::Magnify {
                    magnification,
                    phase,
                    ..
                } => self.send_mac_gesture(MacGesture::Magnify {
                    phase: phase.try_into().unwrap_or(u8::MAX),
                    delta: magnification,
                }),
                Gesture::Rotate {
                    rotation, phase, ..
                } => self.send_mac_gesture(MacGesture::Rotate {
                    phase: phase.try_into().unwrap_or(u8::MAX),
                    degrees: rotation,
                }),
                _ => Ok(()),
            };
        }
        if route == GestureRoute::Contacts || self.gesture.active_axes != 0 {
            match *ev {
                Gesture::Magnify {
                    magnification,
                    phase,
                    ..
                } => {
                    return self.transform(false, magnification, phase);
                }
                Gesture::Rotate {
                    rotation, phase, ..
                } => {
                    return self.transform(true, rotation, phase);
                }
                _ => {}
            }
        }
        match *ev {
            Gesture::GestureScroll {
                dx,
                dy,
                natural,
                phase,
                ..
            } => {
                let units = self.gesture.scroll(dx, dy, natural, phase);
                send_scroll(&self.tablet, &mut self.wheel, units, finger_phase(phase))
            }
            Gesture::Magnify {
                magnification,
                phase,
                ..
            } => {
                let delta = self.gesture.magnify(magnification, phase);
                for _ in 0..delta.unsigned_abs() {
                    self.emit_zoom_step(delta > 0)?;
                }
                Ok(())
            }
            Gesture::SmartZoom { .. } => {
                self.keys.key(KEY_LEFTCTRL, true)?;
                let r1 = self.keys.key(KEY_0, true);
                let r2 = self.keys.key(KEY_0, false);
                let r3 = self.keys.key(KEY_LEFTCTRL, false);
                r1.and(r2).and(r3)
            }
            Gesture::Swipe {
                motion,
                swipe_mask,
                progress,
                ..
            } => {
                // Emit browser back/forward on completed swipe gesture.
                if motion != 2 && swipe_mask == 4 && progress.abs() >= 0.5 {
                    let btn = if progress > 0.0 { BTN_SIDE } else { BTN_EXTRA } as u16;
                    self.tablet.report_events(&[
                        VirtioInputEvent::key(btn, true),
                        VirtioInputEvent::key(btn, false),
                    ])?;
                }
                Ok(())
            }
            Gesture::Begin { .. } | Gesture::End { .. } => {
                self.end_transform()?;
                self.gesture = GestureState::default();
                Ok(())
            }
            Gesture::Rotate { .. } | Gesture::Lookup { .. } | Gesture::LegacyScroll => Ok(()),
        }
    }

    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        self.touch.report(&self.screen, contacts(report))
    }

    fn release_all(&mut self) -> Result<()> {
        self.held_buttons = 0;
        self.suppressed_buttons = 0;
        self.wheel = Default::default();
        for end in std::mem::take(&mut self.mac_gestures).release() {
            let _ = self.send_mac_gesture(end);
        }
        let _ = self.end_transform();
        self.gesture = GestureState::default();
        let _ = self.touch.release_all();
        let actions = self.keyboard.release_all();
        self.shift.apply(actions, |c, d| self.keys.key(c, d))?;
        send_pointer_actions(
            &self.tablet,
            &mut self.wheel,
            self.pointer.release_all(),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::input::evdev::{KEY_2, KEY_A};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use vvv_bridge_client::InputDevice;

    #[test]
    fn fractional_scroll_preserves_travel_and_resets_between_gestures() {
        let mut gesture = GestureState::default();
        let mut total = [0; 2];
        for i in 0..32 {
            let [x, y] = gesture.scroll(0.03125, -0.09375, true, if i == 0 { 1 } else { 2 });
            total[0] += x;
            total[1] += y;
        }
        assert_eq!(total, [-8, -24]);
        assert_eq!(gesture.scroll(1.0, -3.0, false, 4), [8, 24]);
        for boundary in [1, 4, 8] {
            assert_eq!(gesture.scroll(0.0625, 0.0, true, 1), [0, 0]);
            assert_eq!(gesture.scroll(0.0, 0.0, true, boundary), [0, 0]);
            assert_eq!(gesture.scroll(0.03125, f32::NAN, true, 2), [0, 0]);
            assert_eq!(gesture.scroll(0.03125, 1.0, true, 2), [0, 8]);
            assert_eq!(gesture.scroll(-0.0625, 0.0, true, 2), [0, 0]);
            assert_eq!(gesture.scroll(1.0, 1.0, true, 8), [0, 0]);
        }
    }

    fn virtual_mac() -> Result<(GuestInput, UnixStream)> {
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let device = |kind| Arc::new(VirtioInput::new(sender.clone(), kind));
        let screen = Arc::new(Screen::default());
        let guest = GuestInput::new(
            screen.clone(),
            sender.clone(),
            device(InputDevice::Keyboard),
            device(InputDevice::Tablet),
            Arc::new(TouchDevice::new(sender)),
            800,
            600,
        );
        screen.set_gesture_route(GestureRoute::Mac);
        Ok((guest, rx))
    }

    fn read_mac_gesture(rx: &UnixStream) -> Result<MacGesture> {
        use vvv_bridge_proto::protocol::{TAG_INPUT, read_frame};
        let (tag, flags, bytes, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, TAG_INPUT);
        assert_eq!(InputDevice::from_flags(flags)?, InputDevice::MacGesture);
        Ok(MacGesture::decode(&bytes).unwrap())
    }

    #[test]
    fn gestures_before_the_first_display_config_are_dropped() -> Result<()> {
        let (mut guest, rx) = virtual_mac()?;
        guest.screen.set_gesture_route(GestureRoute::Pending);
        guest.gesture(&Gesture::Magnify {
            magnification: 0.25,
            x: 0,
            y: 0,
            phase: 1,
            mask: 0,
        })?;
        let scroll = ScrollEvent {
            scroll_phase: 1,
            point_y: 3,
            ..Default::default()
        };
        guest.scroll(&scroll)?;
        guest.screen.set_gesture_route(GestureRoute::Mac);
        guest.scroll(&scroll)?;
        assert_eq!(
            read_mac_gesture(&rx)?,
            MacGesture::Scroll {
                phase: 1,
                momentum: 0,
                x: 0,
                y: 3
            }
        );
        Ok(())
    }

    #[test]
    fn virtual_mac_does_not_translate_unsupported_gestures_to_keys_or_buttons() -> Result<()> {
        let (mut guest, rx) = virtual_mac()?;
        guest.gesture(&Gesture::SmartZoom { x: 0, y: 0 })?;
        guest.gesture(&Gesture::Swipe {
            motion: 1,
            swipe_mask: 4,
            progress: 1.0,
            x: 0,
            y: 0,
        })?;
        // The first frame on the bridge should be the native pinch.
        guest.gesture(&Gesture::Magnify {
            magnification: 0.2,
            x: 0,
            y: 0,
            phase: 1,
            mask: 0,
        })?;
        assert_eq!(
            read_mac_gesture(&rx)?,
            MacGesture::Magnify {
                phase: 1,
                delta: 0.2
            }
        );
        Ok(())
    }

    #[test]
    fn virtual_mac_stops_coasting_on_viewer_handoff() -> Result<()> {
        let (mut guest, rx) = virtual_mac()?;
        guest.scroll(&ScrollEvent {
            momentum_phase: 1,
            point_x: 2,
            ..Default::default()
        })?;
        guest.release_all()?;
        for (momentum, x) in [(1, 2), (3, 0)] {
            assert_eq!(
                read_mac_gesture(&rx)?,
                MacGesture::Scroll {
                    phase: 0,
                    momentum,
                    x,
                    y: 0
                }
            );
        }
        Ok(())
    }

    #[test]
    fn virtual_mac_preserves_point_motion_lift_and_incremental_transforms() -> Result<()> {
        let (mut guest, rx) = virtual_mac()?;
        for (phase, momentum, y) in [
            (128, 0, 0),
            (1, 0, 1),
            (2, 0, 2),
            (4, 0, 0),
            (0, 1, 2),
            (0, 2, 1),
            (0, 3, 0),
            // An empty begin is still a viewer-supplied phase boundary.
            (1, 0, -3),
            (4, 0, 0),
            (0, 1, 0),
            (0, 2, -24),
            (0, 3, 0),
        ] {
            guest.scroll(&ScrollEvent {
                point_y: y,
                scroll_phase: phase,
                momentum_phase: momentum,
                flags: 6,
                ..Default::default()
            })?;
            assert_eq!(
                read_mac_gesture(&rx)?,
                MacGesture::Scroll {
                    phase: phase as u8,
                    momentum: momentum as u8,
                    x: 0,
                    y
                }
            );
        }
        for mask in [0, 4] {
            for (phase, delta) in [(1, 0.25), (2, 0.25), (4, -0.125)] {
                guest.gesture(&Gesture::Magnify {
                    magnification: delta,
                    x: 0,
                    y: 0,
                    phase,
                    mask,
                })?;
                assert_eq!(
                    read_mac_gesture(&rx)?,
                    MacGesture::Magnify {
                        phase: phase as u8,
                        delta
                    }
                );
            }
        }
        Ok(())
    }

    #[test]
    fn native_pinch_and_rotate_share_contacts_and_leave_the_cursor_alone() -> Result<()> {
        use vvv_bridge_proto::protocol::{TAG_INPUT, read_frame};
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let device = |kind| Arc::new(VirtioInput::new(sender.clone(), kind));
        let screen = Arc::new(Screen::default());
        let mut guest = GuestInput::new(
            screen.clone(),
            sender.clone(),
            device(InputDevice::Keyboard),
            device(InputDevice::Tablet),
            Arc::new(TouchDevice::new(sender)),
            800,
            600,
        );
        let read = || -> Result<_> {
            let (tag, flags, bytes, _) = read_frame(rx.as_fd())?.unwrap();
            assert_eq!(tag, TAG_INPUT);
            Ok((InputDevice::from_flags(flags)?, bytes))
        };
        let pinch = |magnification, phase| Gesture::Magnify {
            magnification,
            phase,
            mask: 4,
            x: 301,
            y: 202,
        };
        let rotate = |rotation, phase| Gesture::Rotate {
            rotation,
            phase,
            mask: 4,
            x: 301,
            y: 202,
        };
        // An older bridge still gets the shortcut and ignores rotation.
        screen.set_gesture_route(GestureRoute::Wheel);
        guest.gesture(&rotate(25.0, 1))?;
        guest.gesture(&pinch(0.1, 1))?;
        for expected in [
            InputDevice::Keyboard,
            InputDevice::Tablet,
            InputDevice::Keyboard,
        ] {
            assert_eq!(read()?.0, expected);
        }
        guest.gesture(&pinch(0.0, 4))?;
        screen.set_gesture_route(GestureRoute::Contacts);
        for gesture in [
            pinch(0.25, 1),
            rotate(30.0, 1),
            pinch(0.5, 2),
            pinch(0.0, 4),
            rotate(30.0, 2),
            rotate(-1.25, 2),
            rotate(-1.25, 2),
            rotate(0.0, 4),
            pinch(f64::NAN, 1),
            pinch(-0.5, 0),
            Gesture::End {
                series: 0,
                x: 0,
                y: 0,
            },
            rotate(20.0, 1),
            rotate(0.0, 8),
        ] {
            guest.gesture(&gesture)?;
        }
        for (scale, rotation_degrees) in [
            (1.25, 0.0),
            (1.25, 30.0),
            (1.5, 30.0),
            (1.5, 60.0),
            (1.5, 58.75),
            (1.5, 57.5),
            (0.0, 0.0),
            (0.5, 0.0),
            (0.0, 0.0),
            (1.0, 20.0),
            (0.0, 0.0),
        ] {
            let (device, bytes) = read()?;
            assert_eq!(device, InputDevice::Trackpad);
            assert_eq!(
                TrackpadTransform::decode(&bytes),
                Some(TrackpadTransform {
                    scale,
                    rotation_degrees
                })
            );
        }
        assert!(screen.pointer_position.lock().unwrap().is_none());
        Ok(())
    }

    #[test]
    fn guest_zoom_is_independent_of_pinch_sample_rate() {
        // One cumulative spread, replayed with and without intermediate reports.
        let samples = [
            0.062, 0.100, 0.138, 0.24997, 0.31996, 0.388, 0.504, 0.564, 0.624, 0.67993, 0.734,
            0.778, 0.822,
        ];
        let mut gesture = GestureState::default();
        for trace in [samples.as_slice(), &[0.062, 0.822], &[0.822, 0.822]] {
            let mut total = 0;
            for (i, &amount) in trace.iter().enumerate() {
                let delta = gesture.magnify(amount, if i == 0 { 1 } else { 2 });
                assert!(delta >= 0);
                total += delta;
            }
            assert_eq!(total, 10);
            assert_eq!(gesture.magnify(0.0, 4), 0);
        }
    }

    #[test]
    fn guest_zoom_handles_reversals_and_pinch_boundaries() {
        let mut gesture = GestureState::default();
        assert_eq!(gesture.magnify(-0.18, 1), -2);
        assert_eq!(gesture.magnify(f64::INFINITY, 2), 0);
        assert_eq!(gesture.magnify(-0.25, 2), -1);
        assert_eq!(gesture.magnify(-0.10, 2), 2);
        assert_eq!(gesture.magnify(-0.50, 8), 0);
        assert_eq!(gesture.magnify(0.18, 0), 2);
        assert_eq!(gesture.magnify(0.18, 1), 2);
        assert_eq!(gesture.magnify(0.25, 4), 1);
        assert_eq!(gesture.magnify(0.18, 0), 2);
    }

    #[test]
    fn shifted_keysym_synthesizes_left_shift() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, u32::from('@'), None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            sent,
            vec![
                (KEY_LEFTSHIFT, true),
                (KEY_2, true),
                (KEY_LEFTSHIFT, false),
            ]
        );
    }

    #[test]
    fn unshifted_keysym_with_right_shift_held_temporarily_releases_and_restores() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, 0xffe2, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        sent.clear();
        shift
            .apply(kb.key(true, u32::from('a'), None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            sent,
            vec![
                (KEY_RIGHTSHIFT, false),
                (KEY_A, true),
                (KEY_RIGHTSHIFT, true),
            ]
        );
    }

    #[test]
    fn unmapped_non_ascii_keysyms_are_ignored() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, 0x00e9, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert!(sent.is_empty(), "expected unmapped keysym ignored, got {sent:?}");
    }

    #[test]
    fn trackpad_and_momentum_keep_one_point_motion_and_leave_detents_discrete() -> Result<()> {
        use vvv_bridge_proto::{
            input::{REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, encode_report},
            protocol::{TAG_INPUT, read_frame},
        };
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let device = |kind| Arc::new(VirtioInput::new(sender.clone(), kind));
        let mut guest = GuestInput::new(
            Arc::new(Screen::default()),
            sender.clone(),
            device(InputDevice::Keyboard),
            device(InputDevice::Tablet),
            Arc::new(TouchDevice::new(sender)),
            800,
            600,
        );
        let read_tablet = || -> Result<Vec<u8>> {
            let (tag, flags, report, fd) = read_frame(rx.as_fd())?.unwrap();
            assert_eq!(tag, TAG_INPUT);
            assert_eq!(flags, InputDevice::Tablet as u8);
            assert!(fd.is_none());
            Ok(report)
        };

        guest.screen.set_gesture_route(GestureRoute::Wheel);
        // The event's scroll target must never move the viewer cursor.
        guest.pointer(125, 185, 0)?;
        read_tablet()?;
        // The client can clear the continuous flag after finger lift.
        for (flags, scroll_phase, momentum_phase, phase) in [
            (2, 0, 0, None),
            (2, 1, 0, Some(ScrollPhase::Begin)),
            (0, 2, 0, Some(ScrollPhase::Update)),
            (0, 0, 1, Some(ScrollPhase::Momentum)),
            (0, 0, 2, Some(ScrollPhase::Momentum)),
        ] {
            guest.scroll(&ScrollEvent {
                flags,
                scroll_phase,
                momentum_phase,
                point_x: 1,
                point_y: 1,
                x: 410,
                y: 320,
                ..Default::default()
            })?;
            let mut expected = vec![VirtioInputEvent::SCROLL_GESTURE];
            expected.extend(phase.map(ScrollPhase::marker));
            expected.push(VirtioInputEvent::rel(REL_HWHEEL_HI_RES, -8));
            expected.push(VirtioInputEvent::rel(REL_WHEEL_HI_RES, 8));
            assert_eq!(read_tablet()?, encode_report(&expected));
        }

        for (scroll_phase, momentum_phase, phase) in [
            (4, 0, ScrollPhase::End),
            (8, 0, ScrollPhase::Cancel),
            (0, 3, ScrollPhase::MomentumEnd),
            (128, 0, ScrollPhase::Begin),
            (1, 0, ScrollPhase::Begin),
        ] {
            guest.scroll(&ScrollEvent {
                scroll_phase,
                momentum_phase,
                ..Default::default()
            })?;
            assert_eq!(
                read_tablet()?,
                encode_report(&[VirtioInputEvent::SCROLL_GESTURE, phase.marker()])
            );
        }
        assert_eq!(
            *guest.screen.pointer_position.lock().unwrap(),
            Some((125, 185))
        );
        guest.scroll(&ScrollEvent {
            lines_y: -1,
            ..Default::default()
        })?;
        assert_eq!(
            read_tablet()?,
            encode_report(&[
                VirtioInputEvent::rel(REL_WHEEL_HI_RES, -120),
                VirtioInputEvent::rel(8, -1),
            ])
        );
        Ok(())
    }
}
