use super::{Screen, virtio_input::VirtioInput};
use anyhow::Result;
use apple_screen_sharing::input::{
    InputSink, ScrollEvent,
    evdev::{KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT, SLOT_CODES},
    pointer::PointerEngine,
};
use std::sync::Arc;
use std::time::Instant;

/// Tracks physical vs injected Shift state so `KeyboardEngine`'s temporary Shift toggles
/// (e.g. typing shifted keysyms like `@` without a preceding Shift key event) synthesize
/// real evdev Shift transitions on a virtio keyboard.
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

pub struct GuestInput {
    screen: Arc<Screen>,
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
        keys: Arc<VirtioInput>,
        tablet: Arc<VirtioInput>,
        w: u32,
        h: u32,
    ) -> Self {
        Self {
            screen,
            keys,
            tablet,
            keyboard: KeyboardEngine::new(Default::default()),
            shift: ShiftBridge::default(),
            pointer: PointerEngine::new(
                apple_screen_sharing::input::PointerConfig {
                    // The virtio wheel cannot signal finger lifts to start guest inertia.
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
        self.screen.set_pointer((x, y));
        self.tablet
            .pointer(&mut self.wheel, self.pointer.pointer(x, y, buttons))
    }
    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        *self.screen.last_input.lock().unwrap() = Some(Instant::now());
        self.tablet
            .pointer(&mut self.wheel, self.pointer.scroll(event))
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
        self.tablet
            .pointer(&mut self.wheel, self.pointer.release_all())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::input::evdev::{KEY_2, KEY_A};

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
        // Hold Right Shift (keysym Shift_R = 0xffe2)
        shift
            .apply(kb.key(true, 0xffe2, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        sent.clear();
        // Send lowercase 'a' while Right Shift is held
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
        // Unicode keysym outside US ASCII (e.g. 'é' = 0x00e9) allocates a dynamic XKB slot
        shift
            .apply(kb.key(true, 0x00e9, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert!(sent.is_empty(), "expected slot code filtered, got {sent:?}");
    }
}
