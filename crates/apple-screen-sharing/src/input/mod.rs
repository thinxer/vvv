// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
//! Input injection: client key/pointer/scroll messages -> virtual keyboard and pointer.

pub mod evdev;
pub mod keyboard;
pub mod keysym;
pub mod kvk;
pub mod pointer;

use anyhow::{Result, ensure};
use tracing::debug;

pub use keyboard::{KeyboardConfig, ModTarget};
pub use pointer::{ButtonOrder, PointerConfig};

/// Creates the input sink for a session, given the framebuffer size.
pub type InputFactory =
    std::sync::Arc<dyn Fn(u32, u32) -> Result<Box<dyn InputSink>> + Send + Sync>;

/// Shared protocol input sink. Coordinates are framebuffer pixels.
pub trait InputSink: Send {
    /// Has an input action requested a graceful end to this viewer's session?
    fn disconnect_requested(&self) -> bool {
        false
    }

    /// `mac_keycode` is `Some` only when the client set the use-keycode flag.
    fn key(&mut self, down: bool, keysym: u32, mac_keycode: Option<u16>) -> Result<()>;
    /// `buttons` as on the wire: bits 0-2 buttons, 3/4 wheel up/down, 5/6 wheel left/right.
    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()>;
    fn scroll(&mut self, ev: &ScrollEvent) -> Result<()>;
    /// Pointer coordinate space; call when the framebuffer is resized.
    fn set_extent(&mut self, width: u32, height: u32);
    /// EventMessage2 trackpad gestures (subtypes 1-9).
    fn gesture(&mut self, _ev: &Gesture) -> Result<()> {
        Ok(())
    }
    /// UniversalHID multitouch digitizer report (msg 38 / 0x26, report ID 9).
    fn touch(&mut self, _report: &TouchReport) -> Result<()> {
        Ok(())
    }
    /// Client msg 26. Unknown sources are ignored.
    fn set_input_source(&mut self, _id: &str) -> Result<()> {
        Ok(())
    }
    /// Lift every held key and button (disconnect, loss of control).
    fn release_all(&mut self) -> Result<()>;
}

/// EventMessage2 subtype 11 (CG scroll wheel event). `_y` = CG axis 1, `_x` = axis 2;
/// positive is up/left.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollEvent {
    pub lines_y: i16,
    pub lines_x: i16,
    pub fixed_y: i32,
    pub fixed_x: i32,
    pub point_y: i32,
    pub point_x: i32,
    pub scroll_phase: u32,
    pub momentum_phase: u32,
    pub scroll_count: i32,
    pub flags: u32,
    /// Pointer position in framebuffer pixels. The point_x and point_y deltas use points.
    pub x: u16,
    pub y: u16,
}

/// Single contact slot in a UniversalHID Digitizer Report (msg 38 / 0x26, report ID 9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchContact {
    pub id: u8,
    pub resting: bool,
    pub touching: bool,
    pub in_range: bool,
    /// Normalized X in `0..=65535`.
    pub x: u16,
    /// Normalized Y in `0..=65535`.
    pub y: u16,
}

/// Decoded UniversalHID 5-finger digitizer report (report ID 9, 28 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TouchReport {
    pub display: u32,
    pub count: u8,
    pub max_contacts: u8,
    pub slots: [TouchContact; 5],
}

impl TouchReport {
    pub const REPORT_ID: u8 = 9;
    pub const REPORT_LEN: usize = 28;

    pub fn parse(display: u32, report: &[u8]) -> Option<Self> {
        if report.len() < Self::REPORT_LEN || report[0] != Self::REPORT_ID {
            return None;
        }
        let mut slots = [TouchContact::default(); 5];
        for (i, slot) in slots.iter_mut().enumerate() {
            let o = 3 + i * 5;
            let flags = report[o];
            *slot = TouchContact {
                id: flags & 0x1f,
                resting: flags & 0x20 != 0,
                touching: flags & 0x40 != 0,
                in_range: flags & 0x80 != 0,
                x: u16::from_le_bytes([report[o + 1], report[o + 2]]),
                y: u16::from_le_bytes([report[o + 3], report[o + 4]]),
            };
        }
        Some(Self {
            display,
            count: report[1].min(5),
            max_contacts: report[2],
            slots,
        })
    }

    pub fn touching(&self) -> impl Iterator<Item = TouchContact> + '_ {
        self.slots
            .iter()
            .take(usize::from(self.count))
            .copied()
            .filter(|c| c.touching && !c.resting)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Begin {
        series: u32,
        x: u16,
        y: u16,
    },
    End {
        series: u32,
        x: u16,
        y: u16,
    },
    Magnify {
        magnification: f64,
        x: u16,
        y: u16,
        phase: u64,
        mask: u64,
    },
    SmartZoom {
        x: u16,
        y: u16,
    },
    Rotate {
        rotation: f64,
        x: u16,
        y: u16,
        phase: u64,
        mask: u64,
    },
    Swipe {
        motion: u32,
        swipe_mask: u32,
        progress: f32,
        x: u16,
        y: u16,
    },
    Lookup {
        x: u16,
        y: u16,
    },
    GestureScroll {
        dx: f32,
        dy: f32,
        dz: f32,
        natural: bool,
        phase: u32,
        mask: u32,
        x: u16,
        y: u16,
    },
    LegacyScroll,
}

#[derive(Debug, PartialEq)]
pub enum Event2 {
    Scroll(ScrollEvent),
    /// Subtype 12: `block` is still AES-ECB encrypted.
    KeyMouse {
        flags: u8,
        block: [u8; 16],
        timestamp: Option<u64>,
    },
    Gesture(Gesture),
    Other(u16),
}

impl Event2 {
    pub fn parse(hdr_flags: u8, body: &[u8]) -> Result<Self> {
        let ts = if hdr_flags & 1 != 0 { 8 } else { 0 };
        ensure!(
            body.len() >= 4,
            "EventMessage2 body too short ({})",
            body.len()
        );
        let version = u16::from_be_bytes([body[0], body[1]]);
        let kind = u16::from_be_bytes([body[2], body[3]]);
        let extra = match kind {
            1 | 2 => 8,
            3 | 5 => 12,
            4 | 7 => 4,
            6 => 44,
            8 => 28,
            9 => 32,
            11 => 50,
            12 => 18,
            _ => 0,
        };
        ensure!(
            body.len() >= 4 + extra + ts,
            "EventMessage2 subtype {kind}: body {} < {}",
            body.len(),
            4 + extra + ts
        );
        let i16_at = |o: usize| i16::from_be_bytes([body[o], body[o + 1]]);
        let i32_at = |o: usize| i32::from_be_bytes(body[o..o + 4].try_into().unwrap());
        let u16_at = |o: usize| u16::from_be_bytes([body[o], body[o + 1]]);
        let u32_at = |o: usize| u32::from_be_bytes(body[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_be_bytes(body[o..o + 8].try_into().unwrap());
        let f32_at = |o: usize| f32::from_be_bytes(body[o..o + 4].try_into().unwrap());
        let f64_at = |o: usize| f64::from_be_bytes(body[o..o + 8].try_into().unwrap());
        let phase_mask = || {
            if version >= 2 && body.len() >= 32 + ts {
                (u64_at(16), u64_at(24))
            } else {
                (0, 4)
            }
        };
        Ok(match kind {
            11 => Event2::Scroll(ScrollEvent {
                lines_x: i16_at(4),
                lines_y: i16_at(6),
                fixed_x: i32_at(10),
                fixed_y: i32_at(14),
                point_x: i32_at(22),
                point_y: i32_at(26),
                scroll_phase: i32_at(34) as u32,
                momentum_phase: i32_at(38) as u32,
                scroll_count: i32_at(42),
                flags: i32_at(46) as u32,
                x: u16_at(50),
                y: u16_at(52),
            }),
            12 => Event2::KeyMouse {
                flags: body[5],
                block: body[6..22].try_into().unwrap(),
                timestamp: (ts != 0).then(|| u64::from_be_bytes(body[22..30].try_into().unwrap())),
            },
            1 => Event2::Gesture(Gesture::Begin {
                series: u32_at(4),
                x: u16_at(8),
                y: u16_at(10),
            }),
            2 => Event2::Gesture(Gesture::End {
                series: u32_at(4),
                x: u16_at(8),
                y: u16_at(10),
            }),
            3 => {
                let (phase, mask) = phase_mask();
                Event2::Gesture(Gesture::Magnify {
                    magnification: f64_at(4),
                    x: u16_at(12),
                    y: u16_at(14),
                    phase,
                    mask,
                })
            }
            4 => Event2::Gesture(Gesture::SmartZoom {
                x: u16_at(4),
                y: u16_at(6),
            }),
            5 => {
                let (phase, mask) = phase_mask();
                Event2::Gesture(Gesture::Rotate {
                    rotation: f64_at(4),
                    x: u16_at(12),
                    y: u16_at(14),
                    phase,
                    mask,
                })
            }
            6 => Event2::Gesture(Gesture::Swipe {
                motion: u32_at(4),
                swipe_mask: u32_at(8),
                progress: f32_at(12),
                x: u16_at(44),
                y: u16_at(46),
            }),
            7 => Event2::Gesture(Gesture::Lookup {
                x: u16_at(4),
                y: u16_at(6),
            }),
            8 => Event2::Gesture(Gesture::GestureScroll {
                dx: f32_at(4),
                dy: f32_at(8),
                dz: f32_at(12),
                natural: u32_at(16) != 0,
                phase: u32_at(20),
                mask: u32_at(24),
                x: u16_at(28),
                y: u16_at(30),
            }),
            9 => Event2::Gesture(Gesture::LegacyScroll),
            k => Event2::Other(k),
        })
    }
}

/// Applies an already-parsed 16-byte key/mouse block (msgs 16 and 23/12). `flags` is the outer
/// flags byte; `keycode_needs_bit1` is true when the client's version is above 10.
pub fn apply_event_block<S: InputSink + ?Sized>(
    sink: &mut S,
    flags: u8,
    ev: &crate::rfb::messages::EventBlock,
    keycode_needs_bit1: bool,
) -> Result<()> {
    if let Some((down, keysym)) = ev.key {
        let use_kvk = ev.mouse.is_none() && flags & 1 != 0 && (!keycode_needs_bit1 || flags & 2 != 0);
        let kvk = use_kvk.then_some(ev.raw_kvk);
        sink.key(down, keysym, kvk)?;
    }
    if let Some((buttons, x, y)) = ev.mouse {
        sink.pointer(x as i32, y as i32, buttons)?;
    }
    Ok(())
}

/// Applies a decrypted 16-byte key/mouse block (msgs 16 and 23/12). `flags` is the outer
/// flags byte; `keycode_needs_bit1` is true when the client's version is above 10.
pub fn apply_block<S: InputSink + ?Sized>(
    sink: &mut S,
    flags: u8,
    b: &[u8; 16],
    keycode_needs_bit1: bool,
) -> Result<()> {
    let ev = crate::rfb::messages::EventBlock::parse(b)?;
    apply_event_block(sink, flags, &ev, keycode_needs_bit1)
}

/// Client msg 26 payload after the u16 size field: version, id length, id.
pub fn parse_input_source(payload: &[u8]) -> Option<String> {
    let len = u16::from_be_bytes(payload.get(2..4)?.try_into().ok()?) as usize;
    let id = payload.get(4..4 + len)?;
    Some(
        String::from_utf8_lossy(id)
            .trim_end_matches('\0')
            .to_string(),
    )
}

/// Drops everything; for platforms without a backend.
pub struct LoggingSink;

impl InputSink for LoggingSink {
    fn key(&mut self, down: bool, keysym: u32, mac_keycode: Option<u16>) -> Result<()> {
        debug!(
            down,
            keysym = format_args!("{keysym:#x}"),
            ?mac_keycode,
            "key"
        );
        Ok(())
    }
    fn pointer(&mut self, x: i32, y: i32, buttons: u8) -> Result<()> {
        debug!(x, y, buttons, "pointer");
        Ok(())
    }
    fn scroll(&mut self, ev: &ScrollEvent) -> Result<()> {
        debug!(?ev, "scroll");
        Ok(())
    }
    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        debug!(?ev, "gesture");
        Ok(())
    }
    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        debug!(?report, "touch");
        Ok(())
    }
    fn set_extent(&mut self, _: u32, _: u32) {}
    fn set_input_source(&mut self, id: &str) -> Result<()> {
        debug!(id, "input source");
        Ok(())
    }
    fn release_all(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Rec(Vec<String>);

    impl InputSink for Rec {
        fn key(&mut self, down: bool, keysym: u32, kvk: Option<u16>) -> Result<()> {
            self.0.push(format!("key {down} {keysym:#x} {kvk:?}"));
            Ok(())
        }
        fn pointer(&mut self, x: i32, y: i32, b: u8) -> Result<()> {
            self.0.push(format!("ptr {x} {y} {b}"));
            Ok(())
        }
        fn scroll(&mut self, _: &ScrollEvent) -> Result<()> {
            Ok(())
        }
        fn set_extent(&mut self, _: u32, _: u32) {}
        fn set_input_source(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
        fn release_all(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn block_key_with_keycode_flag() {
        let b = [0xff, 1, 0, 0, 0, 0x61, 0, 0, 0, 0, 0, 0, 0, 40, 0, 0x00];
        let mut r = Rec::default();
        apply_block(&mut r, 1, &b, false).unwrap();
        apply_block(&mut r, 1, &b, true).unwrap();
        apply_block(&mut r, 3, &b, true).unwrap();
        assert_eq!(
            r.0,
            [
                "key true 0x61 Some(0)",
                "key true 0x61 None",
                "key true 0x61 Some(0)"
            ]
        );
    }

    #[test]
    fn block_mouse_signed_coords() {
        let b = [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 1, 0xff, 0xff, 0x01, 0x00,
        ];
        let mut r = Rec::default();
        apply_block(&mut r, 0, &b, false).unwrap();
        assert_eq!(r.0, ["ptr -1 256 1"]);
        let bad = [7u8; 16];
        assert!(apply_block(&mut r, 0, &bad, false).is_err());
    }

    #[test]
    fn event2_scroll() {
        let mut body = vec![0u8; 54];
        body[3] = 11;
        body[6..8].copy_from_slice(&(-1i16).to_be_bytes());
        body[26..30].copy_from_slice(&(-10i32).to_be_bytes());
        body[34..38].copy_from_slice(&2u32.to_be_bytes());
        body[46..50].copy_from_slice(&2u32.to_be_bytes());
        body[50..52].copy_from_slice(&100u16.to_be_bytes());
        let Event2::Scroll(s) = Event2::parse(0, &body).unwrap() else {
            panic!()
        };
        assert_eq!(
            (s.lines_y, s.point_y, s.scroll_phase, s.flags, s.x),
            (-1, -10, 2, 2, 100)
        );
        assert!(Event2::parse(1, &body).is_err());
    }

    #[test]
    fn event2_keymouse_and_gestures() {
        let mut body = vec![0u8; 30];
        body[3] = 12;
        body[5] = 3;
        body[6] = 0xaa;
        body[29] = 9;
        assert_eq!(
            Event2::parse(1, &body).unwrap(),
            Event2::KeyMouse {
                flags: 3,
                block: {
                    let mut b = [0; 16];
                    b[0] = 0xaa;
                    b
                },
                timestamp: Some(9)
            }
        );
        let mut g = vec![0u8; 32];
        g[1] = 2; // version 2
        g[3] = 3; // Magnify
        g[4..12].copy_from_slice(&0.25f64.to_be_bytes());
        g[12..14].copy_from_slice(&320u16.to_be_bytes());
        g[14..16].copy_from_slice(&240u16.to_be_bytes());
        g[16..24].copy_from_slice(&2u64.to_be_bytes());
        g[24..32].copy_from_slice(&4u64.to_be_bytes());
        assert_eq!(
            Event2::parse(0, &g).unwrap(),
            Event2::Gesture(Gesture::Magnify {
                magnification: 0.25,
                x: 320,
                y: 240,
                phase: 2,
                mask: 4,
            })
        );

        let mut gs = vec![0u8; 32];
        gs[1] = 1;
        gs[3] = 8; // GestureScroll
        gs[4..8].copy_from_slice(&1.5f32.to_be_bytes());
        gs[8..12].copy_from_slice(&(-2.5f32).to_be_bytes());
        gs[16..20].copy_from_slice(&1u32.to_be_bytes());
        gs[20..24].copy_from_slice(&2u32.to_be_bytes());
        gs[28..30].copy_from_slice(&100u16.to_be_bytes());
        gs[30..32].copy_from_slice(&200u16.to_be_bytes());
        assert_eq!(
            Event2::parse(0, &gs).unwrap(),
            Event2::Gesture(Gesture::GestureScroll {
                dx: 1.5,
                dy: -2.5,
                dz: 0.0,
                natural: true,
                phase: 2,
                mask: 0,
                x: 100,
                y: 200,
            })
        );

        g[3] = 10;
        assert_eq!(Event2::parse(0, &g).unwrap(), Event2::Other(10));
    }

    #[test]
    fn touch_report_parse() {
        let mut raw = [0u8; 28];
        raw[0] = 9;
        raw[1] = 2;
        raw[2] = 5;
        // Slot 0: id=3, touching + in_range
        raw[3] = 3 | 0x40 | 0x80;
        raw[4..6].copy_from_slice(&32768u16.to_le_bytes());
        raw[6..8].copy_from_slice(&16384u16.to_le_bytes());
        // Slot 1: id=4, resting + touching + in_range (excluded from touching())
        raw[8] = 4 | 0x20 | 0x40 | 0x80;
        raw[9..11].copy_from_slice(&1000u16.to_le_bytes());
        raw[11..13].copy_from_slice(&2000u16.to_le_bytes());

        let rep = TouchReport::parse(1, &raw).unwrap();
        assert_eq!(rep.display, 1);
        assert_eq!(rep.count, 2);
        assert_eq!(rep.max_contacts, 5);
        assert_eq!(
            rep.touching().collect::<Vec<_>>(),
            vec![TouchContact {
                id: 3,
                resting: false,
                touching: true,
                in_range: true,
                x: 32768,
                y: 16384,
            }]
        );
        raw[0] = 7;
        assert!(TouchReport::parse(1, &raw).is_none());
        assert!(TouchReport::parse(1, &[9; 10]).is_none());
    }

    #[test]
    fn input_source_payload() {
        let id = b"com.apple.keylayout.US";
        let mut p = vec![0, 1, 0, id.len() as u8];
        p.extend_from_slice(id);
        p.push(0);
        assert_eq!(
            parse_input_source(&p).as_deref(),
            Some("com.apple.keylayout.US")
        );
        assert_eq!(parse_input_source(&[0, 1, 0, 9, b'x']), None);
    }
}
