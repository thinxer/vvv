//! Relative pointer, button and wheel input for the VMApple USB mouse.
use vvv_bridge_proto::input::{
    EV_KEY, EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, VirtioInputEvent,
};

pub(super) const REPORT_SIZE: usize = 7;
pub(super) const PRECISION_SIZE: usize = 6;
const LIMIT: i32 = 12800;

#[rustfmt::skip]
pub(super) const DESCRIPTOR: &[u8] = &[
    0x05, 1, 0x09, 2, 0xa1, 1, 0x09, 1, 0xa1, 0, // Mouse / Pointer
    // five buttons, relative X/Y, click wheel and pan
    0x05, 9, 0x19, 1, 0x29, 5, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 5, 0x81, 2,
    0x75, 3, 0x95, 1, 0x81, 1,
    0x05, 1, 0x09, 0x30, 0x09, 0x31, 0x16, 1, 0x80, 0x26, 0xff, 0x7f,
    0x75, 16, 0x95, 2, 0x81, 6,
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 8, 0x95, 1, 0x81, 6,
    0x05, 12, 0x0a, 0x38, 2, 0x81, 6,
    0xc0, 0xc0,
];

// A second HID interface gives Darwin an independent scroll resolution.
// With both wheels on one interface it reports physical clicks as precise.
#[rustfmt::skip]
pub(super) const PRECISION_DESCRIPTOR: &[u8] = &[
    0x05, 1, 0x09, 2, 0xa1, 1, 0x09, 1, 0xa1, 0,
    0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7f,
    0x75, 8, 0x95, 2, 0x81, 6, // X/Y stay at rest
    // ±12800 counts over ±2 inches gives 6400 counts per inch.
    0x05, 1, 0x09, 0x38,
    0x16, 0, 0xce, 0x26, 0, 0x32,
    0x35, 0xfe, 0x45, 2, 0x65, 0x13,
    0x75, 16, 0x95, 1, 0x81, 6,
    0x05, 12, 0x0a, 0x38, 2, 0x81, 6,
    0xc0, 0xc0,
];

#[derive(Default)]
pub(super) struct Mouse {
    buttons: u8,
    sent_buttons: u8,
    movement: [i32; 2],
    detents: [i32; 2],
    fine: [i32; 2],
    continuous: bool,
}

impl Mouse {
    pub(super) fn idle_report(&self) -> [u8; REPORT_SIZE] {
        [self.buttons, 0, 0, 0, 0, 0, 0]
    }

    pub(super) fn event(&mut self, event: VirtioInputEvent) {
        if event == VirtioInputEvent::SCROLL_GESTURE {
            self.continuous = true;
            return;
        }
        let axis = match (event.kind, event.code) {
            (EV_KEY, 0x110..=0x114) => {
                let mask = 1 << (event.code - 0x110);
                if event.value != 0 {
                    self.buttons |= mask;
                } else {
                    self.buttons &= !mask;
                }
                return;
            }
            (EV_REL, 0 | 1) => &mut self.movement[event.code as usize],
            (EV_REL, 8) => &mut self.detents[0],
            (EV_REL, 6) => &mut self.detents[1],
            (EV_REL, REL_WHEEL_HI_RES) => &mut self.fine[0],
            (EV_REL, REL_HWHEEL_HI_RES) => &mut self.fine[1],
            _ => return,
        };
        *axis = axis.saturating_add(event.value);
    }

    pub(super) fn sync(&mut self, mut send: impl FnMut(&[u8]), mut precision: impl FnMut(&[u8])) {
        let [x, y] = std::mem::take(&mut self.movement);
        let clicks = std::mem::take(&mut self.detents);
        let fine = std::mem::take(&mut self.fine);
        let continuous = std::mem::take(&mut self.continuous);
        // The two wheel resolutions in a frame describe the same motion.
        let [vertical, horizontal] = if continuous { [0; 2] } else { clicks };
        if x != 0 || y != 0 || self.sent_buttons != self.buttons || vertical != 0 || horizontal != 0
        {
            self.sent_buttons = self.buttons;
            let movement = |v: i32| (v.clamp(-32767, 32767) as i16).to_le_bytes();
            let [x0, x1] = movement(x);
            let [y0, y1] = movement(y);
            let click = |v: i32| (-v.clamp(-127, 127)) as u8;
            send(&[
                self.buttons,
                x0,
                x1,
                y0,
                y1,
                click(vertical),
                click(horizontal),
            ]);
        }
        if continuous && fine != [0; 2] {
            let encode = |v: i32| (-v.clamp(-LIMIT, LIMIT) as i16).to_le_bytes();
            let [v0, v1] = encode(fine[0]);
            let [h0, h1] = encode(fine[1]);
            precision(&[0, 0, v0, v1, h0, h1]);
        }
    }
}
