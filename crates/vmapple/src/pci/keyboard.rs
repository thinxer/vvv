//! USB boot keyboard, interrupt IN endpoint 1 and class requests.
use std::collections::VecDeque;
const REPORT: &[u8] = &[
    0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8,
    0x81, 2, 0x95, 1, 0x75, 8, 0x81, 1, 0x95, 5, 0x75, 1, 0x05, 8, 0x19, 1, 0x29, 5, 0x91, 2, 0x95,
    1, 0x75, 3, 0x91, 1, 0x95, 6, 0x75, 8, 0x15, 0, 0x26, 0xff, 0, 0x05, 7, 0x19, 0, 0x29, 0xff,
    0x81, 0, 0xc0,
];
const CONFIG: &[u8] = &[
    9,
    2,
    34,
    0,
    1,
    1,
    0,
    0x80,
    25,
    9,
    4,
    0,
    0,
    1,
    3,
    1,
    1,
    0,
    9,
    0x21,
    0x11,
    1,
    0,
    1,
    0x22,
    REPORT.len() as u8,
    0,
    7,
    5,
    0x81,
    3,
    8,
    0,
    8,
];

#[derive(Default)]
pub struct Keyboard {
    pub reports: VecDeque<[u8; 8]>,
    held: Vec<u8>,
    last: [u8; 8],
    idle: u8,
    protocol: u8,
}

impl Keyboard {
    pub fn control(&mut self, setup: [u8; 8]) -> Option<Vec<u8>> {
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let bytes: &[u8] = match (setup[0], setup[1]) {
            (0x80 | 0x81, 6) => match value {
                0x100 => &[
                    18, 1, 0, 2, 0, 0, 0, 8, 0xf4, 0x1a, 0x01, 0x10, 1, 0, 1, 2, 0, 1,
                ],
                0x200 => CONFIG,
                0x300 => &[4, 3, 9, 4],
                0x301 | 0x302 => {
                    let text = if value == 0x301 {
                        "vvv"
                    } else {
                        "vvv USB Keyboard"
                    };
                    let mut descriptor = vec![2 + text.len() as u8 * 2, 3];
                    for c in text.encode_utf16() {
                        descriptor.extend(c.to_le_bytes());
                    }
                    return Some(descriptor);
                }
                0x2100 => &CONFIG[18..27],
                0x2200 => REPORT,
                _ => return None,
            },
            (0x80..=0x82, 0) => &[0, 0],
            (0x80, 8) => &[1],
            (0x81, 10) => &[0],
            (0x00..=0x02, 1 | 3 | 5 | 9 | 11) | (0x21, 9) => &[],
            (0x21, 10) => {
                self.idle = setup[3];
                &[]
            }
            (0x21, 11) => {
                self.protocol = setup[2];
                &[]
            }
            (0xa1, 1) => &self.last,
            (0xa1, 2) => std::slice::from_ref(&self.idle),
            (0xa1, 3) => std::slice::from_ref(&self.protocol),
            _ => return None,
        };
        Some(bytes.to_vec())
    }

    // Only synthesize a complete Command-= or Command-minus chord when
    // the physical keyboard is idle. Never release a user's held modifier.
    pub fn zoom(&mut self, zoom_in: bool) {
        if self.held.is_empty() && self.last == [0; 8] && self.reports.len() <= 252 {
            let command = [8, 0, 0, 0, 0, 0, 0, 0];
            let mut key = command;
            key[2] = if zoom_in { 46 } else { 45 };
            self.reports.extend([command, key, command, [0; 8]]);
        }
    }

    pub fn event(&mut self, event: [u8; 8]) {
        match u16::from_le_bytes([event[0], event[1]]) {
            1 => {
                let code = u16::from_le_bytes([event[2], event[3]]);
                let key = usage(code);
                if key == 0 {
                    return;
                }
                self.held.retain(|&k| k != key);
                if event[4] != 0 {
                    self.held.push(key)
                }
            }
            0 => {
                let mut report = [0; 8];
                let mut next = 2;
                for &key in &self.held {
                    if (224..232).contains(&key) {
                        report[0] |= 1 << (key - 224);
                    } else if next < 8 {
                        report[next] = key;
                        next += 1;
                    } else {
                        report[2..].fill(1);
                    }
                }
                if report != self.last {
                    self.last = report;
                    if self.reports.len() >= 256 {
                        self.reports.clear();
                    }
                    self.reports.push_back(report);
                }
            }
            _ => (),
        }
    }
}

fn usage(code: u16) -> u8 {
    // Linux evdev key codes to USB HID usage page 7.
    const KEYS: &[u8] = &[
        0, 41, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 45, 46, 42, 43, 20, 26, 8, 21, 23, 28, 24,
        12, 18, 19, 47, 48, 40, 224, 4, 22, 7, 9, 10, 11, 13, 14, 15, 51, 52, 53, 225, 49, 29, 27,
        6, 25, 5, 17, 16, 54, 55, 56, 229, 85, 226, 44, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67,
        83, 71, 95, 96, 97, 86, 92, 93, 94, 87, 89, 90, 91, 98, 99, 0, 148, 100, 68, 69, 135, 146,
        147, 138, 136, 139, 0, 88, 228, 84, 70, 230, 0, 74, 82, 75, 80, 79, 77, 81, 78, 73, 76, 0,
        127, 129, 128, 102, 103, 0, 72, 0, 133, 144, 145, 137, 227, 231, 101,
    ];
    match code {
        183..=194 => 104 + (code - 183) as u8,
        _ => KEYS.get(code as usize).copied().unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zoom_preserves_held_keys_and_releases_command() {
        let mut k = Keyboard::default();
        k.event([1, 0, 42, 0, 1, 0, 0, 0]);
        k.zoom(true);
        assert!(k.reports.is_empty());
        k.event([1, 0, 42, 0, 0, 0, 0, 0]);
        k.zoom(false);
        assert_eq!(k.reports[1], [8, 0, 45, 0, 0, 0, 0, 0]);
        assert_eq!(k.reports[3], [0; 8]);
    }

    #[test]
    fn chord_and_release() {
        let mut k = Keyboard::default();
        for (code, down) in [(125, 1), (33, 1), (33, 0), (125, 0)] {
            k.event([1, 0, code, 0, down, 0, 0, 0]);
            k.event([0; 8]);
        }
        assert_eq!(k.reports[1], [8, 0, 9, 0, 0, 0, 0, 0]);
        assert_eq!(k.reports[3], [0; 8]);
    }
}
