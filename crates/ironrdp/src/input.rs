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
    wheel: vvv_desktop::wheel::Wheel,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    pub position: (i32, i32),
    pub size: (u32, u32),
}

impl Input {
    pub fn from_devices(keyboard: Box<dyn InputDevice>, tablet: Box<dyn InputDevice>) -> Self {
        Self {
            keyboard,
            tablet,
            wheel: Default::default(),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            position: (0, 0),
            size: (1408, 1008),
        }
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

    pub fn event(&mut self, event: RdpEvent) {
        match event {
            RdpEvent::Reset => {
                self.wheel = Default::default();
                for k in std::mem::take(&mut self.keys) {
                    self.keyboard.key(k, false);
                }
                for k in std::mem::take(&mut self.buttons) {
                    self.tablet.key(k, false);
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
            RdpEvent::Move { x, y } => self.motion(x, y),
            RdpEvent::Relative { dx, dy } => self.motion(
                self.position.0.saturating_add(dx).max(0),
                self.position.1.saturating_add(dy).max(0),
            ),
            RdpEvent::Button { code, down } => {
                if transition(&mut self.buttons, code, down) {
                    self.tablet.key(code, down);
                }
            }
            RdpEvent::Wheel120 { x, y } => {
                let mut events = Vec::with_capacity(4);
                self.wheel
                    .report(x, y, |kind, code, value| events.push((kind, code, value)));
                if !events.is_empty() {
                    self.tablet.send(&events);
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
fn scancode(code: i32) -> Option<u16> {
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

fn ascii_key(ch: u16) -> Option<(u16, bool)> {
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
}
