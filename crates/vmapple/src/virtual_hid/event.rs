//! AppleVirtualPlatformHIDBridge messages as observed on macOS 27.3.
//! Values after the two-byte service/opcode prefix are little endian.
use super::keys;
use std::collections::VecDeque;
use vvv_bridge_proto::{
    input::{
        EV_KEY, EV_REL, EV_SYN, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, SYN_REPORT, VirtioInputEvent,
    },
    mac_gesture::MacGesture,
};

const TRACKPAD: u8 = 0;
const KEYBOARD: u8 = 1;
const MOUSE: u8 = 2;
const FIXED: i32 = 1 << 16;
const UNITS_PER_POINT: i32 = 8;

fn attach(index: u8, vendor: u16, product: u16, usage: u32, properties: &str) -> Vec<u8> {
    let mut out = vec![index, 1];
    out.extend(vendor.to_le_bytes());
    out.extend(product.to_le_bytes());
    out.extend(1u32.to_le_bytes()); // Generic Desktop
    out.extend(usage.to_le_bytes());
    out.extend(b"<dict>");
    out.extend(properties.as_bytes());
    out.extend(b"<key>DeviceUsagePairs</key><array>");
    for &id in if usage == 2 {
        &[2, 1][..]
    } else {
        std::slice::from_ref(&usage)
    } {
        out.extend(format!("<dict><key>DeviceUsagePage</key><integer>1</integer><key>DeviceUsage</key><integer>{id}</integer></dict>").bytes());
    }
    out.extend(b"</array></dict>\0");
    out
}

pub(super) fn services() -> VecDeque<Vec<u8>> {
    VecDeque::from([
        attach(
            TRACKPAD,
            0x05ac,
            0x8106,
            2,
            "<key>Manufacturer</key><string>Apple Inc.</string>
<key>Product</key><string>Virtual Trackpad</string>
<key>HIDScrollResolution</key><integer>26214400</integer>
<key>HIDSupportsScrollAcceleration</key><false/>",
        ),
        attach(
            KEYBOARD,
            0x1af4,
            0x501,
            6,
            "<key>Product</key><string>VVV Keyboard</string>
<key>HIDDefaultBehavior</key><true/>",
        ),
        attach(
            MOUSE,
            0x1af4,
            0x502,
            2,
            "<key>Product</key><string>VVV Mouse</string>
<key>HIDScrollResolution</key><integer>589824</integer>",
        ),
    ])
}

// IOHIDSystemQueueElement with timestamp and sender zero, options, no
// attributes, then a count of all records including nested button events.
fn dispatch(index: u8, options: u32, count: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(30 + count as usize * 32);
    out.extend([index, 2]);
    out.extend([0; 16]);
    out.extend(options.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(count.to_le_bytes());
    out
}

fn record(out: &mut Vec<u8>, kind: u32, options: u32, depth: u32, values: &[i32]) {
    for n in [16 + values.len() as u32 * 4, kind, options, depth] {
        out.extend(n.to_le_bytes());
    }
    for n in values {
        out.extend(n.to_le_bytes());
    }
}

pub(super) fn keyboard(event: VirtioInputEvent) -> Option<Vec<u8>> {
    // The guest handles autorepeat. Do not forward Linux EV_KEY repeats.
    if event.kind != EV_KEY || !matches!(event.value, 0 | 1) {
        return None;
    }
    let key = keys::usage(event.code);
    if key == 0 {
        return None;
    }
    let usage = 7 | (i32::from(key) << 16); // Keyboard/Keypad page, usage
    let mut msg = dispatch(KEYBOARD, 1, 1);
    record(&mut msg, 3, 1, 0, &[usage, event.value, 0, 1]);
    Some(msg)
}

fn precise_scroll(phase: u8, x: i64, y: i64) -> Vec<u8> {
    let mut msg = dispatch(TRACKPAD, 0, 2);
    // Both records use 16.16 units. Derive the accelerated child from
    // the unclipped parent, truncating tenths to preserve single points.
    let units = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let flags = u32::from(phase) << 24;
    record(&mut msg, 6, flags, 0, &[units(x), units(y), 0]);
    record(
        &mut msg,
        6,
        flags | (1 << 16),
        1,
        &[units(x / 10), units(y / 10), 0],
    );
    msg
}

pub(super) fn gesture(event: MacGesture) -> Vec<u8> {
    match event {
        MacGesture::Scroll {
            phase,
            momentum,
            x,
            y,
        } => {
            // HID uses a bitfield. Core Graphics momentum is an enum.
            let phase = phase
                | match momentum {
                    1 => 0x20,
                    2 => 0x10,
                    3 => 0x40,
                    _ => 0,
                };
            let units = |v: i32| -i64::from(v) * i64::from(FIXED);
            precise_scroll(phase, units(x), units(y))
        }
        MacGesture::Magnify { phase, delta } => transform(7, phase, delta),
        MacGesture::Rotate { phase, degrees } => transform(5, phase, degrees.to_radians()),
    }
}

fn transform(kind: u32, phase: u8, value: f64) -> Vec<u8> {
    let mut msg = dispatch(TRACKPAD, 0, 1);
    let z = (value * f64::from(FIXED)).round() as i32;
    record(&mut msg, kind, u32::from(phase) << 24, 0, &[0, 0, z]);
    msg
}

#[derive(Default)]
pub(super) struct Mouse {
    buttons: i32,
    sent: i32,
    motion: [i32; 2],
    detents: [i32; 2],
    fine: [i32; 2],
    continuous: bool,
}

impl Mouse {
    pub(super) fn push(&mut self, e: VirtioInputEvent, out: &mut VecDeque<Vec<u8>>) {
        if e == VirtioInputEvent::SCROLL_GESTURE {
            self.continuous = true;
            return;
        }
        let axis = match (e.kind, e.code) {
            (EV_KEY, 0x110..=0x114) => {
                let bit = 1 << (e.code - 0x110);
                if e.value == 0 {
                    self.buttons &= !bit
                } else {
                    self.buttons |= bit
                }
                return;
            }
            (EV_REL, 0 | 1) => &mut self.motion[e.code as usize],
            (EV_REL, 6) => &mut self.detents[0],
            (EV_REL, 8) => &mut self.detents[1],
            (EV_REL, REL_WHEEL_HI_RES) => &mut self.fine[1],
            (EV_REL, REL_HWHEEL_HI_RES) => &mut self.fine[0],
            (EV_SYN, SYN_REPORT) => return self.sync(out),
            _ => return,
        };
        *axis = axis.saturating_add(e.value);
    }

    fn sync(&mut self, out: &mut VecDeque<Vec<u8>>) {
        let [x, y] = std::mem::take(&mut self.motion);
        let changed = self.sent ^ self.buttons;
        if x != 0 || y != 0 || changed != 0 {
            let mut msg = dispatch(MOUSE, 0, 1 + changed.count_ones());
            record(
                &mut msg,
                17,
                0,
                0,
                &[
                    x.saturating_mul(FIXED),
                    y.saturating_mul(FIXED),
                    0,
                    self.buttons,
                ],
            );
            // A relative pointer report contains one child per changed
            // button. Each carries the new mask, pressure, number and state.
            for i in 0..5 {
                if changed & (1 << i) != 0 {
                    let down = (self.buttons >> i) & 1;
                    record(
                        &mut msg,
                        2,
                        1,
                        1,
                        &[self.buttons, down * FIXED, 0x101 + i, down],
                    );
                }
            }
            self.sent = self.buttons;
            out.push_back(msg);
        }
        // Each SYN describes one scroll at two resolutions. Select the
        // service by the continuous marker, even for exactly 120 units.
        let [dx, dy] = std::mem::take(&mut self.detents);
        let [fx, fy] = std::mem::take(&mut self.fine);
        if std::mem::take(&mut self.continuous) {
            if fx != 0 || fy != 0 {
                let units = |v: i32| i64::from(v) * i64::from(FIXED / UNITS_PER_POINT);
                out.push_back(precise_scroll(0, units(fx), -units(fy)));
            }
        } else if dx != 0 || dy != 0 {
            let mut msg = dispatch(MOUSE, 0, 1);
            record(
                &mut msg,
                6,
                0,
                0,
                &[dx.saturating_mul(FIXED), dy.saturating_mul(-FIXED), 0],
            );
            out.push_back(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precise_motion_and_distinct_momentum_boundaries() {
        for (phase, momentum, expected) in [
            (128, 0, 128),
            (1, 0, 1),
            (2, 0, 2),
            (4, 0, 4),
            (8, 0, 8),
            (0, 1, 32),
            (0, 2, 16),
            (0, 3, 64),
        ] {
            let msg = gesture(MacGesture::Scroll {
                phase,
                momentum,
                x: 1,
                y: -1,
            });
            assert_eq!(msg.len(), 86);
            assert_eq!(&msg[..2], &[0, 2]);
            assert_eq!(msg[26], 2);
            assert_eq!(msg[41], expected);
            assert_eq!(msg[69], expected);
            assert_eq!(msg[68], 1);
            assert_eq!(msg[70], 1);
            assert_eq!(msg[74..78], (-6553i32).to_le_bytes());
            assert_eq!(msg[78..82], 6553i32.to_le_bytes());
        }
    }
    #[test]
    fn incremental_transforms_use_z_and_radians() {
        for (ev, kind, z) in [
            (
                MacGesture::Magnify {
                    phase: 4,
                    delta: -0.125,
                },
                7,
                -8192i32,
            ),
            (
                MacGesture::Rotate {
                    phase: 4,
                    degrees: 90.0,
                },
                5,
                102944,
            ),
        ] {
            let msg = gesture(ev);
            assert_eq!(msg.len(), 58);
            assert_eq!(msg[34], kind);
            assert_eq!(msg[41], 4);
            assert_eq!(msg[54..], z.to_le_bytes());
        }
    }

    fn word(msg: &[u8], offset: usize) -> i32 {
        i32::from_le_bytes(msg[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn services_have_distinct_indices_usages_and_scroll_resolutions() {
        let packets = services();
        assert_eq!(packets.len(), 3);
        for (i, usage, property) in [
            (0, 2, "26214400"),
            (1, 6, "HIDDefaultBehavior"),
            (2, 2, "589824"),
        ] {
            let msg = &packets[i];
            assert_eq!(msg[..2], [i as u8, 1]);
            assert_eq!(word(msg, 6), 1);
            assert_eq!(word(msg, 10), usage);
            assert_eq!(msg.last(), Some(&0));
            let xml = std::str::from_utf8(&msg[14..msg.len() - 1]).unwrap();
            assert!(xml.contains(property));
            assert!(xml.ends_with("</array></dict>"));
        }
    }

    #[test]
    fn command_zoom_has_individual_presses_and_releases() {
        for (key, usage, down) in [
            (125, 227, true),
            (13, 46, true),
            (13, 46, false),
            (125, 227, false),
        ] {
            let msg = keyboard(VirtioInputEvent::key(key, down)).unwrap();
            assert_eq!(msg.len(), 62);
            assert_eq!(msg[..2], [1, 2]);
            assert_eq!(word(&msg, 18), 1);
            assert_eq!(word(&msg, 26), 1);
            assert_eq!(word(&msg, 34), 3);
            assert_eq!(word(&msg, 46), 7 | usage << 16);
            assert_eq!(word(&msg, 50), i32::from(down));
        }
        assert!(keyboard(VirtioInputEvent::SYN).is_none());
        assert!(keyboard(VirtioInputEvent::key(0xffff, true)).is_none());
        assert!(keyboard(VirtioInputEvent::new(EV_KEY, 30, 2)).is_none());
    }

    #[test]
    fn held_buttons_survive_motion_without_replaying_deltas() {
        let mut mouse = Mouse::default();
        let mut out = VecDeque::new();
        for code in 0x110..=0x114 {
            mouse.push(VirtioInputEvent::key(code, true), &mut out);
        }
        mouse.push(VirtioInputEvent::SYN, &mut out);
        let down = out.pop_front().unwrap();
        assert_eq!(down[..2], [2, 2]);
        assert_eq!(word(&down, 26), 6);
        assert_eq!(word(&down, 58), 31);
        for n in 0..5 {
            assert_eq!(word(&down, 62 + n * 32 + 24), 0x101 + n as i32);
            assert_eq!(word(&down, 62 + n * 32 + 28), 1);
        }
        for _ in 0..2 {
            for (axis, v) in [(0, 3), (1, -4), (0, 2)] {
                mouse.push(VirtioInputEvent::new(EV_REL, axis, v), &mut out);
            }
            mouse.push(VirtioInputEvent::SYN, &mut out);
            let moved = out.pop_front().unwrap();
            assert_eq!(moved.len(), 62);
            assert_eq!(word(&moved, 46), 5 * FIXED);
            assert_eq!(word(&moved, 50), -4 * FIXED);
            assert_eq!(word(&moved, 58), 31);
        }
        mouse.push(VirtioInputEvent::SYN, &mut out);
        assert!(out.is_empty());
        mouse.push(VirtioInputEvent::key(0x110, false), &mut out);
        mouse.push(VirtioInputEvent::SYN, &mut out);
        let up = out.pop_front().unwrap();
        assert_eq!(word(&up, 46), 0);
        assert_eq!(word(&up, 50), 0);
        assert_eq!(word(&up, 58), 30);
        assert_eq!(word(&up, 90), 0);
    }

    #[test]
    fn one_detent_and_fifteen_points_use_different_services() {
        let mut mouse = Mouse::default();
        let mut out = VecDeque::new();
        for precise in [true, false] {
            if precise {
                mouse.push(VirtioInputEvent::SCROLL_GESTURE, &mut out);
            }
            for (code, value) in [(12, -120), (6, -1), (11, 120), (8, 1)] {
                mouse.push(VirtioInputEvent::new(EV_REL, code, value), &mut out);
            }
            mouse.push(VirtioInputEvent::SYN, &mut out);
            assert_eq!(out.len(), 1);
            let msg = out.pop_front().unwrap();
            assert_eq!(msg[0], if precise { 0 } else { 2 });
            assert_eq!(word(&msg, 26), if precise { 2 } else { 1 });
            assert_eq!(word(&msg, 38), 0);
            let amount = if precise { -15 * FIXED } else { -FIXED };
            assert_eq!(word(&msg, 46), amount);
            assert_eq!(word(&msg, 50), amount);
        }
        mouse.push(VirtioInputEvent::SCROLL_GESTURE, &mut out);
        mouse.push(VirtioInputEvent::new(EV_REL, 11, 1), &mut out);
        mouse.push(VirtioInputEvent::SYN, &mut out);
        assert_eq!(word(&out[0], 50), -8192);
    }
}
