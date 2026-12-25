use anyhow::Result;
use apple_screen_sharing::input::{
    Gesture, InputSink, ScrollEvent, TouchReport,
    evdev::{BTN_EXTRA, BTN_SIDE, KEY_0, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT},
    pointer::{Axis, PointerEngine, PtrAction},
};
use std::sync::Arc;
use vvv_bridge_client::{
    ABS_X, ABS_Y, InputSender, Screen, TouchContact, TouchDevice, VirtioInput, VirtioInputEvent,
};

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

fn send_pointer_actions(
    tablet: &VirtioInput,
    wheel: &mut vvv_desktop::wheel::Wheel,
    actions: Vec<PtrAction>,
) -> Result<()> {
    let mut events = Vec::new();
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
            PtrAction::AxisDiscrete { axis, value, .. } | PtrAction::Axis { axis, value } => {
                let units = (value * 8.0).round();
                let mut emit = |kind, code, val| {
                    events.push(VirtioInputEvent::new(kind, code, val));
                };
                match axis {
                    Axis::Vertical => wheel.report(0, -units as i32, &mut emit),
                    Axis::Horizontal => wheel.report(units as i32, 0, &mut emit),
                }
            }
        }
    }
    if events.is_empty() {
        return Ok(());
    }
    tablet.report_events(&events)
}

const MAGNIFY_STEP: f64 = 0.08;

#[derive(Default)]
struct GestureState {
    zoom_steps: i8,
}

impl GestureState {
    fn magnify(&mut self, amount: f64, phase: u64) -> i16 {
        if phase == 1 {
            self.zoom_steps = 0;
        }
        // Screen Sharing reports the total change since touchdown. A zero
        // on lift ends the pinch without undoing the guest's zoom.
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
    wheel: vvv_desktop::wheel::Wheel,
    tablet: Arc<VirtioInput>,
    touch: Arc<TouchDevice>,
    gesture: GestureState,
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
        }
    }

    fn emit_wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let mut events = Vec::new();
        self.wheel.report(dx, dy, |kind, code, val| {
            events.push(VirtioInputEvent::new(kind, code, val));
        });
        if events.is_empty() {
            return Ok(());
        }
        self.tablet.report_events(&events)
    }

    fn emit_zoom_step(&mut self, zoom_in: bool) -> Result<()> {
        self.keys.key(KEY_LEFTCTRL, true)?;
        let res = self.emit_wheel(0, if zoom_in { 120 } else { -120 });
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
        )
    }

    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        send_pointer_actions(&self.tablet, &mut self.wheel, self.pointer.scroll(event))
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.pointer_extent = (w, h);
        self.pointer.set_extent(w, h);
    }

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        match *ev {
            Gesture::GestureScroll {
                dx, dy, natural, ..
            } => {
                let sign = if natural { 1.0 } else { -1.0 };
                let x_units = (dx * 8.0 * sign).round() as i32;
                let y_units = (dy * 8.0 * sign).round() as i32;
                self.emit_wheel(x_units, y_units)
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
        self.gesture = GestureState::default();
        let _ = self.touch.release_all();
        let actions = self.keyboard.release_all();
        self.shift.apply(actions, |c, d| self.keys.key(c, d))?;
        send_pointer_actions(&self.tablet, &mut self.wheel, self.pointer.release_all())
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
    fn guest_zoom_is_independent_of_pinch_sample_rate() {
        // One Screen Sharing spread, replayed with and without intermediate reports.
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
    fn one_point_trackpad_motion_reaches_the_tablet_without_a_detent() -> Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let tablet = VirtioInput::new(sender, InputDevice::Tablet);
        let mut pointer = PointerEngine::new(Default::default(), 800, 600);
        let actions = pointer.scroll(&ScrollEvent {
            flags: 2,
            point_x: 1,
            point_y: 1,
            ..Default::default()
        });
        send_pointer_actions(&tablet, &mut Default::default(), actions)?;
        let (tag, flags, report, fd) =
            vvv_bridge_proto::protocol::read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, vvv_bridge_proto::protocol::TAG_INPUT);
        assert_eq!(flags, InputDevice::Tablet as u8);
        assert!(fd.is_none());
        assert_eq!(report.len(), 24);
        assert_eq!(&report[..8], &[2, 0, 11, 0, 8, 0, 0, 0]);
        assert_eq!(&report[8..16], &[2, 0, 12, 0, 248, 255, 255, 255]);
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }

}
