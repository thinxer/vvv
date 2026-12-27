//! Translates typed RDP input events into Linux virtio input event reports.
use crate::RdpEvent;
use std::collections::BTreeSet;

pub trait InputDevice: Send {
    fn send(&mut self, events: &[(u16, u16, i32)]);
    fn key(&mut self, code: u16, down: bool) {
        self.send(&[(1, code, i32::from(down))]);
    }
}

pub struct Input {
    keyboard: Box<dyn InputDevice>,
    tablet: Box<dyn InputDevice>,
    mouse: Option<Box<dyn InputDevice>>,
    wheel: vvv_desktop::wheel::Wheel,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    relative_buttons: BTreeSet<u16>,
    last_relative: bool,
    outside: bool,
    pub position: (i32, i32),
    pub size: (u32, u32),
}

impl Input {
    pub fn from_devices(keyboard: Box<dyn InputDevice>, tablet: Box<dyn InputDevice>) -> Self {
        Self {
            keyboard,
            tablet,
            mouse: None,
            wheel: Default::default(),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            relative_buttons: BTreeSet::new(),
            last_relative: false,
            outside: false,
            position: (0, 0),
            size: (1408, 1008),
        }
    }

    pub fn with_mouse(mut self, mouse: Box<dyn InputDevice>) -> Self {
        self.mouse = Some(mouse);
        self
    }

    fn motion(&mut self, x: i32, y: i32) {
        let axis = |pos: i32, extent: u32| {
            let max = extent.saturating_sub(1).max(1) as i32;
            (i64::from(pos.clamp(0, max)) * 32767 / i64::from(max)) as i32
        };
        self.position = (x, y);
        self.tablet
            .send(&[(3, 0, axis(x, self.size.0)), (3, 1, axis(y, self.size.1))]);
    }

    /// Called only after viewer-space takeover hit testing and seat arbitration.
    pub(crate) fn viewport_event(
        &mut self,
        view: vvv_bridge_client::Viewport,
        event: RdpEvent,
    ) -> bool {
        self.size = (view.guest.0.into(), view.guest.1.into());
        let mapped = match event {
            RdpEvent::Move { x, y } => {
                self.outside = !view.contains((x, y));
                if self.outside && self.buttons.is_empty() {
                    return false;
                }
                let (x, y) = view.to_guest((x, y));
                RdpEvent::Move { x, y }
            }
            RdpEvent::Button { down: true, .. } | RdpEvent::Wheel120 { .. } if self.outside => {
                return false;
            }
            RdpEvent::Relative { .. } => {
                self.outside = false;
                event
            }
            _ => event,
        };
        self.event(mapped);
        true
    }

    pub fn event(&mut self, event: RdpEvent) {
        match event {
            RdpEvent::Reset => {
                self.outside = false;
                self.wheel = Default::default();
                self.last_relative = false;
                for k in std::mem::take(&mut self.keys) {
                    self.keyboard.key(k, false);
                }
                for k in std::mem::take(&mut self.buttons) {
                    self.tablet.key(k, false);
                }
                if let Some(mouse) = &mut self.mouse {
                    for k in std::mem::take(&mut self.relative_buttons) {
                        mouse.key(k, false);
                    }
                } else {
                    self.relative_buttons.clear();
                }
            }
            RdpEvent::Key {
                code,
                extended,
                down,
            } => {
                let raw = i32::from(code) | (i32::from(extended) << 8);
                if let Some(key) = scancode(raw)
                    && transition(&mut self.keys, key, down)
                {
                    self.keyboard.key(key, down);
                }
            }
            RdpEvent::Unicode(ch) => {
                if let Some((key, shift)) = ascii_key(ch) {
                    if self.keys.contains(&key) {
                        return;
                    }
                    let shift = shift && !self.keys.contains(&42) && !self.keys.contains(&54);
                    if shift {
                        self.keyboard.key(42, true);
                    }
                    self.keyboard.key(key, true);
                    self.keyboard.key(key, false);
                    if shift {
                        self.keyboard.key(42, false);
                    }
                }
            }
            RdpEvent::Move { x, y } => {
                self.last_relative = false;
                self.motion(x, y);
            }
            RdpEvent::Relative { dx, dy } => {
                if let Some(mouse) = &mut self.mouse {
                    self.last_relative = true;
                    let max_x = self.size.0.saturating_sub(1).max(1) as i32;
                    let max_y = self.size.1.saturating_sub(1).max(1) as i32;
                    self.position = (
                        self.position.0.saturating_add(dx).clamp(0, max_x),
                        self.position.1.saturating_add(dy).clamp(0, max_y),
                    );
                    let mut evs = Vec::with_capacity(2);
                    if dx != 0 {
                        evs.push((2, 0, dx));
                    }
                    if dy != 0 {
                        evs.push((2, 1, dy));
                    }
                    if !evs.is_empty() {
                        mouse.send(&evs);
                    }
                } else {
                    self.motion(
                        self.position.0.saturating_add(dx).max(0),
                        self.position.1.saturating_add(dy).max(0),
                    );
                }
            }
            RdpEvent::Button { code, down } => {
                let use_mouse = self.mouse.is_some()
                    && if down {
                        self.last_relative
                    } else if self.relative_buttons.contains(&code) {
                        true
                    } else if self.buttons.contains(&code) {
                        false
                    } else {
                        self.last_relative
                    };
                if use_mouse {
                    if transition(&mut self.relative_buttons, code, down)
                        && let Some(mouse) = &mut self.mouse
                    {
                        mouse.key(code, down);
                    }
                } else if transition(&mut self.buttons, code, down) {
                    self.tablet.key(code, down);
                }
            }
            RdpEvent::Wheel120 { x, y } => {
                // RDP has no finger phases. Keep using the tablet wire format
                // for precision scrolls so older bridges can recognize them.
                let precise = x % 120 != 0 || y % 120 != 0;
                let mut events = Vec::with_capacity(5);
                if precise {
                    let hint = vvv_bridge_client::VirtioInputEvent::SCROLL_GESTURE;
                    events.push((hint.kind, hint.code, hint.value));
                }
                // A whole wheel click must still produce its legacy step
                // after a fine scroll in the opposite direction.
                let wheel = if precise {
                    &mut self.wheel
                } else {
                    &mut vvv_desktop::wheel::Wheel::default()
                };
                wheel.report(x, y, |kind, code, value| events.push((kind, code, value)));
                if !events.is_empty() {
                    if !precise
                        && self.last_relative
                        && let Some(mouse) = &mut self.mouse
                    {
                        mouse.send(&events);
                    } else {
                        self.tablet.send(&events);
                    }
                }
            }
            RdpEvent::Resize(_) => {}
        }
    }
}

fn transition(held: &mut BTreeSet<u16>, key: u16, down: bool) -> bool {
    if down {
        held.insert(key)
    } else {
        held.remove(&key)
    }
}

// XT set 1 matches evdev for the base keys. E0-prefixed keys are remapped.
pub(crate) fn scancode(code: i32) -> Option<u16> {
    Some(match code {
        1..=0x58 => code as u16,
        0x11c => 96,
        0x11d => 97,
        0x135 => 98,
        0x137 => 99,
        0x138 => 100,
        0x147 => 102,
        0x148 => 103,
        0x149 => 104,
        0x14b => 105,
        0x14d => 106,
        0x14f => 107,
        0x150 => 108,
        0x151 => 109,
        0x152 => 110,
        0x153 => 111,
        0x15b => 125,
        0x15c => 126,
        0x15d => 127,
        _ => return None,
    })
}

pub(crate) fn ascii_key(ch: u16) -> Option<(u16, bool)> {
    let ch = u8::try_from(ch).ok()?;
    for (base, plain, shifted) in [
        (2, &b"1234567890-="[..], &b"!@#$%^&*()_+"[..]),
        (16, &b"qwertyuiop[]"[..], &b"QWERTYUIOP{}"[..]),
        (30, &b"asdfghjkl;'\x60"[..], &b"ASDFGHJKL:\"~"[..]),
        (44, &b"zxcvbnm,./"[..], &b"ZXCVBNM<>?"[..]),
        (43, &b"\\"[..], &b"|"[..]),
    ] {
        for (row, shift) in [(plain, false), (shifted, true)] {
            if let Some(i) = row.iter().position(|&key| key == ch) {
                return Some((base + i as u16, shift));
            }
        }
    }
    Some((
        match ch {
            b' ' => 57,
            b'\r' | b'\n' => 28,
            b'\t' => 15,
            8 => 14,
            _ => return None,
        },
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct SharedDev(Arc<Mutex<Vec<Vec<(u16, u16, i32)>>>>);
    impl InputDevice for SharedDev {
        fn send(&mut self, events: &[(u16, u16, i32)]) {
            self.0.lock().unwrap().push(events.to_vec());
        }
    }

    #[test]
    fn letterbox_blocks_clicks_but_releases_a_drag_at_the_edge() {
        let tablet = Arc::new(Mutex::new(Vec::new()));
        let mut input = Input::from_devices(
            Box::new(SharedDev(Default::default())),
            Box::new(SharedDev(tablet.clone())),
        );
        let view = vvv_bridge_client::Viewport::new((1920, 1080), (1024, 768));
        let button = |down| RdpEvent::Button { code: 272, down };
        assert!(!input.viewport_event(view, RdpEvent::Move { x: 100, y: 2 }));
        assert!(!input.viewport_event(view, button(true)));
        input.viewport_event(view, button(false));
        assert!(tablet.lock().unwrap().is_empty());
        assert!(input.viewport_event(view, RdpEvent::Move { x: 0, y: 96 }));
        assert_eq!(input.position, (0, 0));
        assert!(input.viewport_event(view, button(true)));
        assert!(input.viewport_event(view, RdpEvent::Move { x: 1023, y: 740 }));
        assert_eq!(input.position, (1919, 1079));
        assert!(input.viewport_event(view, button(false)));
        assert_eq!(tablet.lock().unwrap().last().unwrap(), &[(1, 272, 0)]);
    }

    #[test]
    fn reset_releases_only_held_keys_and_buttons() {
        let k_events = Arc::new(Mutex::new(Vec::new()));
        let t_events = Arc::new(Mutex::new(Vec::new()));
        let mut input = Input::from_devices(
            Box::new(SharedDev(k_events.clone())),
            Box::new(SharedDev(t_events.clone())),
        );
        input.event(RdpEvent::Key {
            code: 0x1d,
            extended: true,
            down: true,
        });
        // Duplicate press is deduplicated.
        input.event(RdpEvent::Key {
            code: 0x1d,
            extended: true,
            down: true,
        });
        input.event(RdpEvent::Button {
            code: 272,
            down: true,
        });
        input.event(RdpEvent::Reset);
        assert_eq!(
            k_events.lock().unwrap().as_slice(),
            &[vec![(1, 97, 1)], vec![(1, 97, 0)]]
        );
        assert_eq!(
            t_events.lock().unwrap().as_slice(),
            &[vec![(1, 272, 1)], vec![(1, 272, 0)]]
        );
    }

    #[test]
    fn sans_io_input_covers_unicode_motion_wheel_and_extended_scancodes() {
        let k_events = Arc::new(Mutex::new(Vec::new()));
        let t_events = Arc::new(Mutex::new(Vec::new()));
        let mut input = Input::from_devices(
            Box::new(SharedDev(k_events.clone())),
            Box::new(SharedDev(t_events.clone())),
        );
        input.size = (1000, 500);

        // Unicode uppercase 'A' synthesizes Shift (42) down, 'a' (30) down/up, Shift up.
        input.event(RdpEvent::Unicode(u16::from(b'A')));
        // If Shift is already held, Shift is not pressed/released around 'B'.
        input.event(RdpEvent::Key {
            code: 42,
            extended: false,
            down: true,
        });
        input.event(RdpEvent::Unicode(u16::from(b'B')));
        // Extended scancode Left Super (0x15b -> 125).
        input.event(RdpEvent::Key {
            code: 0x5b,
            extended: true,
            down: true,
        });
        input.event(RdpEvent::Key {
            code: 0x5b,
            extended: true,
            down: false,
        });

        assert_eq!(
            k_events.lock().unwrap().as_slice(),
            &[
                vec![(1, 42, 1)],
                vec![(1, 30, 1)],
                vec![(1, 30, 0)],
                vec![(1, 42, 0)],
                vec![(1, 42, 1)],
                vec![(1, 48, 1)],
                vec![(1, 48, 0)],
                vec![(1, 125, 1)],
                vec![(1, 125, 0)],
            ]
        );

        // Motion clamps negative/oversized positions and maps to [0, 32767].
        input.event(RdpEvent::Move { x: 2000, y: -10 });
        input.event(RdpEvent::Relative { dx: -500, dy: 249 });
        assert_eq!(input.position, (1500, 239));
        // Wheel120 emits scroll reports on tablet.
        input.event(RdpEvent::Wheel120 { x: -120, y: 120 });

        let t_ev = t_events.lock().unwrap();
        assert_eq!(t_ev[0], [(3, 0, 32767), (3, 1, 0)]);
        assert_eq!(t_ev[1][0], (3, 0, 32767));
        assert!(t_ev.len() >= 3);
    }

    #[test]
    fn fine_scroll_after_relative_motion_uses_the_high_resolution_tablet() {
        let tablet = Arc::new(Mutex::new(Vec::new()));
        let mouse = Arc::new(Mutex::new(Vec::new()));
        let mut input = Input::from_devices(
            Box::new(SharedDev(Default::default())),
            Box::new(SharedDev(tablet.clone())),
        )
        .with_mouse(Box::new(SharedDev(mouse.clone())));
        input.event(RdpEvent::Relative { dx: 5, dy: 0 });
        input.event(RdpEvent::Wheel120 { x: -8, y: 8 });
        assert_eq!(mouse.lock().unwrap().len(), 1);
        assert_eq!(
            tablet.lock().unwrap().as_slice(),
            &[vec![(4, 2, 1), (2, 12, -8), (2, 11, 8)]]
        );
        input.event(RdpEvent::Wheel120 { x: 0, y: -120 });
        assert_eq!(mouse.lock().unwrap()[1], [(2, 11, -120), (2, 8, -1)]);

        // The whole click left the previous eight fine units intact.
        input.event(RdpEvent::Wheel120 { x: 0, y: 112 });
        assert_eq!(
            tablet.lock().unwrap()[1],
            [(4, 2, 1), (2, 11, 112), (2, 8, 1)]
        );
    }

    #[test]
    fn relative_mouse_routing_and_release_across_mode_switches() {
        let k_events = Arc::new(Mutex::new(Vec::new()));
        let t_events = Arc::new(Mutex::new(Vec::new()));
        let m_events = Arc::new(Mutex::new(Vec::new()));
        let mut input = Input::from_devices(
            Box::new(SharedDev(k_events)),
            Box::new(SharedDev(t_events.clone())),
        )
        .with_mouse(Box::new(SharedDev(m_events.clone())));
        input.size = (1000, 500);

        input.event(RdpEvent::Relative { dx: 15, dy: -8 });
        input.event(RdpEvent::Button {
            code: 272,
            down: true,
        });
        input.event(RdpEvent::Wheel120 { x: 0, y: 120 });
        // Moving back to absolute while left button is held on relative mouse still releases on mouse.
        input.event(RdpEvent::Move { x: 200, y: 100 });
        input.event(RdpEvent::Button {
            code: 272,
            down: false,
        });
        // Press on tablet then switch to relative and press right click -> Reset releases only held buttons cleanly.
        input.event(RdpEvent::Button {
            code: 274,
            down: true,
        });
        input.event(RdpEvent::Relative { dx: -5, dy: 4 });
        input.event(RdpEvent::Button {
            code: 273,
            down: true,
        });
        input.event(RdpEvent::Reset);

        assert_eq!(
            m_events.lock().unwrap().as_slice(),
            &[
                vec![(2, 0, 15), (2, 1, -8)],
                vec![(1, 272, 1)],
                vec![(2, 11, 120), (2, 8, 1)],
                vec![(1, 272, 0)],
                vec![(2, 0, -5), (2, 1, 4)],
                vec![(1, 273, 1)],
                vec![(1, 273, 0)],
            ]
        );
        assert_eq!(
            t_events.lock().unwrap().as_slice(),
            &[
                vec![(3, 0, 6559), (3, 1, 6566)],
                vec![(1, 274, 1)],
                vec![(1, 274, 0)],
            ]
        );
    }
}
