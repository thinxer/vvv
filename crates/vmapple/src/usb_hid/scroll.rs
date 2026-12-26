//! Translate a high-resolution wheel frame into a single relative USB mouse report.
use vvv_bridge_proto::input::{EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, VirtioInputEvent};

pub(super) const REPORT_SIZE: usize = 6;

// macOS derives HIDScrollResolution from the logical and physical ranges.
// ±12800 counts over ±2 inches gives 6400 counts/inch. At eight counts per
// viewer point this kept steady slow scrolls near one point per AppKit event
// on Darwin 27.2. The guest still applies its own acceleration.
const LIMIT: i16 = 12800;
#[rustfmt::skip]
pub(super) const DESCRIPTOR: &[u8] = &[
    0x05, 1, 0x09, 2, 0xa1, 1, 0x09, 1, 0xa1, 0, // Mouse / Pointer
    0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7f,
    0x75, 8, 0x95, 2, 0x81, 6, // relative X, Y, always zero
    0x09, 0x38, // Generic Desktop Wheel
    0x16, (-LIMIT).to_le_bytes()[0], (-LIMIT).to_le_bytes()[1],
    0x26, LIMIT.to_le_bytes()[0], LIMIT.to_le_bytes()[1],
    0x35, 0xfe, 0x45, 2, 0x65, 0x13, // physical range in inches
    0x75, 16, 0x95, 1, 0x81, 6,
    0x05, 12, 0x0a, 0x38, 2, 0x81, 6, // Consumer AC Pan
    0xc0, 0xc0,
];

#[derive(Default)]
pub(super) struct Scroll {
    vertical: i32,
    horizontal: i32,
}

impl Scroll {
    pub(super) fn event(&mut self, event: VirtioInputEvent) {
        let axis = match (event.kind, event.code) {
            (EV_REL, REL_WHEEL_HI_RES) => &mut self.vertical,
            (EV_REL, REL_HWHEEL_HI_RES) => &mut self.horizontal,
            // The legacy detents in the same report describe the same motion.
            _ => return,
        };
        *axis = axis.saturating_add(event.value);
    }

    pub(super) fn sync(&mut self, mut send: impl FnMut(&[u8])) {
        let Self {
            vertical,
            horizontal,
        } = std::mem::take(self);
        if vertical == 0 && horizontal == 0 {
            return;
        }
        // Match the virtio tablet's direction with macOS natural scrolling.
        let encode = |v: i32| {
            let limit = i32::from(LIMIT);
            (-v.clamp(-limit, limit) as i16).to_le_bytes()
        };
        let [v0, v1] = encode(vertical);
        let [h0, h1] = encode(horizontal);
        send(&[0, 0, v0, v1, h0, h1]);
    }
}
