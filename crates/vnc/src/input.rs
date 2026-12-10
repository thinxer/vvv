use anyhow::Result;
use apple_screen_sharing::input::{
    Gesture, InputSink, ScrollEvent, TouchReport,
    evdev::{BTN_EXTRA, BTN_LEFT, BTN_SIDE, KEY_0, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT},
    pointer::{Axis, PointerEngine, PtrAction},
};
use std::sync::Arc;
use std::time::Instant;
use vvv_bridge_client::{ABS_X, ABS_Y, InputSender, Screen, VirtioInput, VirtioInputEvent};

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
const TOUCH_SCROLL_DIVISOR: f32 = 40.0;

#[derive(Default)]
struct GestureState {
    magnify_accum: f64,
    touch_down: bool,
    two_finger_centroid: Option<(f32, f32)>,
}

pub struct GuestInput {
    screen: Arc<Screen>,
    bridge: InputSender,
    keys: Arc<VirtioInput>,
    keyboard: KeyboardEngine,
    shift: ShiftBridge,
    pointer: PointerEngine,
    wheel: vvv_desktop::wheel::Wheel,
    tablet: Arc<VirtioInput>,
    gesture: GestureState,
}

impl GuestInput {
    pub fn new(
        screen: Arc<Screen>,
        bridge: InputSender,
        keys: Arc<VirtioInput>,
        tablet: Arc<VirtioInput>,
        w: u32,
        h: u32,
    ) -> Self {
        Self {
            screen,
            bridge,
            keys,
            tablet,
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
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
        let actions = self.keyboard.key(down, sym, code);
        self.shift.apply(actions, |c, d| self.keys.key(c, d))
    }

    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
        self.screen.set_pointer_local((x, y), &self.bridge);
        send_pointer_actions(
            &self.tablet,
            &mut self.wheel,
            self.pointer.pointer(x, y, buttons),
        )
    }

    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
        send_pointer_actions(&self.tablet, &mut self.wheel, self.pointer.scroll(event))
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.pointer.set_extent(w, h);
    }

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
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
                if phase == 1 || phase == 4 || phase == 8 {
                    self.gesture.magnify_accum = 0.0;
                }
                self.gesture.magnify_accum += magnification;
                while self.gesture.magnify_accum >= MAGNIFY_STEP {
                    self.gesture.magnify_accum -= MAGNIFY_STEP;
                    self.emit_zoom_step(true)?;
                }
                while self.gesture.magnify_accum <= -MAGNIFY_STEP {
                    self.gesture.magnify_accum += MAGNIFY_STEP;
                    self.emit_zoom_step(false)?;
                }
                if phase == 4 || phase == 8 {
                    self.gesture.magnify_accum = 0.0;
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
                self.gesture.magnify_accum = 0.0;
                Ok(())
            }
            Gesture::Rotate { .. } | Gesture::Lookup { .. } | Gesture::LegacyScroll => Ok(()),
        }
    }

    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
        let active: Vec<_> = report.touching().collect();
        match active.len() {
            0 => {
                self.gesture.two_finger_centroid = None;
                if self.gesture.touch_down {
                    self.gesture.touch_down = false;
                    self.tablet
                        .report_events(&[VirtioInputEvent::key(BTN_LEFT as u16, false)])?;
                }
                Ok(())
            }
            1 => {
                self.gesture.two_finger_centroid = None;
                let c = active[0];
                let abs_x = i32::from(c.x >> 1);
                let abs_y = i32::from(c.y >> 1);
                let mut events = vec![
                    VirtioInputEvent::abs(ABS_X, abs_x),
                    VirtioInputEvent::abs(ABS_Y, abs_y),
                ];
                if !self.gesture.touch_down {
                    self.gesture.touch_down = true;
                    events.push(VirtioInputEvent::key(BTN_LEFT as u16, true));
                }
                self.tablet.report_events(&events)
            }
            _ => {
                if self.gesture.touch_down {
                    self.gesture.touch_down = false;
                    self.tablet
                        .report_events(&[VirtioInputEvent::key(BTN_LEFT as u16, false)])?;
                }
                let cx = (f32::from(active[0].x) + f32::from(active[1].x)) * 0.5;
                let cy = (f32::from(active[0].y) + f32::from(active[1].y)) * 0.5;
                let prev = self.gesture.two_finger_centroid.replace((cx, cy));
                if let Some((px, py)) = prev {
                    let dx = ((cx - px) / TOUCH_SCROLL_DIVISOR).round() as i32;
                    let dy = ((cy - py) / TOUCH_SCROLL_DIVISOR).round() as i32;
                    self.emit_wheel(dx, dy)?;
                }
                Ok(())
            }
        }
    }

    fn release_all(&mut self) -> Result<()> {
        self.wheel = Default::default();
        self.gesture.magnify_accum = 0.0;
        self.gesture.two_finger_centroid = None;
        if self.gesture.touch_down {
            self.gesture.touch_down = false;
            let _ = self
                .tablet
                .report_events(&[VirtioInputEvent::key(BTN_LEFT as u16, false)]);
        }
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
