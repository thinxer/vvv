use anyhow::Result;
use apple_screen_sharing::input::{
    InputSink, ScrollEvent,
    evdev::{KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT, SLOT_CODES},
    pointer::{Axis, PointerEngine, PtrAction},
};
use std::sync::Arc;
use std::time::Instant;
use vvv_bridge_client::{Screen, VirtioInput};
use vvv_bridge_proto::{
    InputSender, VirtioInputEvent,
    input::{ABS_X, ABS_Y},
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
                    if SLOT_CODES.contains(&code) {
                        continue;
                    }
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
                KbAction::Keymap(_) => {}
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
            _ => (),
        }
    }
    if events.is_empty() {
        return Ok(());
    }
    tablet.report_events(&events)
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
        }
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

    fn set_input_source(&mut self, _: &str) -> Result<()> {
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        self.wheel = Default::default();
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
    use vvv_bridge_proto::InputDevice;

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
    fn dynamic_xkb_slot_codes_are_filtered_out() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, 0x00e9, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert!(sent.is_empty(), "expected slot code filtered, got {sent:?}");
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
