//! Convert the bridge's two indirect contacts to USB multitouch reports.
//! Darwin 27.3 binds the generic Virtio trackpad as a mouse. The USB
//! identity and feature handshake below select its multitouch driver.
//! See docs/vmapple-workarounds.md for the protocol references.
use std::time::Instant;
use vvv_bridge_proto::input::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, EV_ABS, VirtioInputEvent,
};

pub(super) const PACKET_SIZE: usize = 64;
const HEADER: usize = 12;
const CONTACT: usize = 9;
const SURFACE_REPORT: u8 = 0xdb;
const SURFACE_BYTES: usize = 74;

// The low six bits of the 0x31 header are flags. The upper 18 bits
// count milliseconds modulo 2^18. Shifting by only three makes Darwin
// see 8 ms of finger motion as 1 ms and cancel short swipes on lift.
fn timestamp(millis: u32) -> [u8; 3] {
    let [a, b, c, _] = ((millis << 6) | 4).to_le_bytes();
    [a, b, c]
}

// The first interrupt report starts the driver's feature exchange. Queue
// a neutral one at enumeration so the first swipe needn't wake the device.
pub(super) const IDLE: [u8; HEADER] = [2, 0, 0, 0, 0, 0, 0, 2, 0x31, 4, 0, 0];

pub(super) fn descriptor() -> Vec<u8> {
    #[rustfmt::skip]
    let mut bytes = vec![
        5, 1, 9, 2, 0xa1, 1, 0x85, 2, 9, 1, 0xa1, 0, // Mouse / Pointer, ID 2
        5, 9, 0x19, 1, 0x29, 3, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 3, 0x81, 2,
        0x75, 5, 0x95, 1, 0x81, 3, // Three buttons and five padding bits
        5, 1, 9, 0x30, 9, 0x31, 0x16, 1, 0x80, 0x26, 255, 127,
        0x75, 16, 0x95, 2, 0x81, 6, // Relative X/Y and wheel stay at rest
        9, 0x38, 0x15, 0x81, 0x25, 127, 0x75, 8, 0x95, 1, 0x81, 6,
        6, 0, 0xff, 9, 1, 0x15, 0, 0x26, 255, 0, 0x95, 57, 0x81, 2, 0xc0, 0xc0,
        6, 0, 0xff, 9, 1, 0xa1, 1, 0x75, 8, 0x15, 0, 0x26, 255, 0,
    ];
    for id in [
        1,
        2,
        0xd1,
        0xd3,
        0xd0,
        0xd9,
        SURFACE_REPORT,
        0xa1,
        0x7f,
        0xc8,
    ] {
        bytes.extend([0x85, id, 9, id, 0x95, 80, 0xb1, 2]);
    }
    bytes.push(0xc0);
    bytes
}

/// The guest selects the aggregate surface description with SET_REPORT 1,
/// reads its length, fetches it, then enables finger packets with SET_REPORT 2.
/// This device has one fixed sensor, so neither write changes its geometry.
pub(super) fn feature(id: u8) -> Option<Vec<u8>> {
    let mut out = vec![id];
    match id {
        0 => out.push(0),
        1 => out.extend([SURFACE_REPORT, 0, (SURFACE_BYTES - 1) as u8, 0]),
        2 => out.push(1),
        0xd1 => out.push(0x81), // sensor family
        0xd3 => out.extend([1, 22, 30, 3, 149, 0, 20, 30, 98, 5, 0, 0]), // electrode matrix
        0xd0 => out.extend([2, 1, 0, 20, 1, 0, 30, 0, 2, 20, 2, 1, 14, 2, 0]), // regions
        0xa1 => out.extend([0, 0, 5, 0, 252, 1]), // region parameters
        0xd9 => {
            // Surface in hundredths of a millimeter, then signed coordinate bounds.
            out.extend(16000u32.to_le_bytes());
            out.extend(11040u32.to_le_bytes());
            for bound in [-3678i16, -2478, 3934, 2587] {
                out.extend(bound.to_le_bytes());
            }
        }
        0x7f => out.extend([0; 4]),
        0xc8 => out.push(8),
        SURFACE_REPORT => {
            out.push(1);
            for tag in [0xd1, 0xd3, 0xd0, 0xa1, 0xd9, 0x7f] {
                let item = feature(tag)?;
                out.extend((item.len() as u16).to_le_bytes());
                out.extend(item);
            }
            debug_assert_eq!(out.len(), SURFACE_BYTES);
        }
        _ => return None,
    }
    Some(out)
}

#[derive(Default)]
struct Contact {
    x: i32,
    y: i32,
    down: bool,
    reported: bool,
}

#[derive(Default)]
pub(super) struct Pad {
    slots: [Contact; 2],
    selected: usize,
    origin: Option<Instant>,
}

impl Pad {
    pub(super) fn event(&mut self, ev: VirtioInputEvent) {
        if ev.kind != EV_ABS {
            return;
        }
        if ev.code == ABS_MT_SLOT {
            self.selected = ev.value as usize;
            return;
        }
        let Some(slot) = self.slots.get_mut(self.selected) else {
            return;
        };
        match ev.code {
            ABS_MT_TRACKING_ID => slot.down = ev.value >= 0,
            ABS_MT_POSITION_X => slot.x = ev.value.clamp(0, 3500) - 1750,
            ABS_MT_POSITION_Y => slot.y = 1250 - ev.value.clamp(0, 2500),
            _ => {}
        }
    }

    pub(super) fn sync(&mut self, mut send: impl FnMut(&[u8])) {
        let t = self
            .origin
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_millis() as u32;
        let mut report = [0; HEADER + 2 * CONTACT];
        report[..HEADER].copy_from_slice(&IDLE);
        report[9..HEADER].copy_from_slice(&timestamp(t));
        if self.slots.iter().any(|slot| slot.down) {
            report[7] = 3;
        }
        let mut len = HEADER;
        // Invert and scale the center's translation for Darwin's natural
        // scrolling. Keep the separation vector for magnification and rotation.
        let cx = (self.slots[0].x + self.slots[1].x) / 2;
        let cy = (self.slots[0].y + self.slots[1].y) / 2;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let state = match (slot.reported, slot.down) {
                (false, false) => continue,
                // VNC starts with fingers already on the pad. A proximity
                // frame here loses the only movement of a short flick.
                (_, true) => 4,     // contact
                (true, false) => 7, // stop
            };
            slot.reported = slot.down;
            let x = (slot.x - cx - 2 * cx).clamp(-3678, 3934);
            let y = (slot.y - cy - 2 * cy).clamp(-2478, 2587);
            // Signed 13-bit X and Y, finger type, then contact state.
            let location = (x as u32 & 0x1fff) | ((y as u32 & 0x1fff) << 13);
            let info = ((i as u32 + 2) << 26) | (state << 29);
            let finger = &mut report[len..len + CONTACT];
            finger[..4].copy_from_slice(&(location | info).to_le_bytes());
            if slot.down {
                finger[4..8].copy_from_slice(&[65, 52, 52, 20]); // major, minor, size, pressure
            }
            finger[8] = 0x81 + i as u8; // upright orientation and stable ID
            len += CONTACT;
        }
        send(&report[..len]);
        if report[7] == 2 && len > HEADER {
            // A lift includes the old contacts, then an empty frame.
            send(&report[..HEADER]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_clock_counts_milliseconds_and_wraps_without_changing_flags() {
        assert_eq!(timestamp(0), IDLE[9..]);
        assert_eq!(timestamp(1), [0x44, 0, 0]);
        assert_eq!(timestamp(8), [4, 2, 0]);
        assert_eq!(timestamp((1 << 18) - 1), [0xc4, 0xff, 0xff]);
        assert_eq!(timestamp(1 << 18), timestamp(0));
    }
}
