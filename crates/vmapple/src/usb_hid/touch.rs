//! Convert complete bridge protocol B frames into parallel USB HID contact reports.
use vvv_bridge_proto::input::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, EV_ABS,
    MT_SLOTS as SLOTS, VirtioInputEvent,
};

// The bridge can use slots 0..=10, even in a single-finger report. Reserve ID 0
// for empty collections. One 4-bit ID and four flags keep the whole frame
// within a single 64-byte full-speed interrupt transaction.
const CONTACT_SIZE: usize = 5;
pub(super) const REPORT_SIZE: usize = 1 + CONTACT_SIZE * SLOTS;
const _: () = assert!(REPORT_SIZE <= 64 && SLOTS <= 15);
pub(super) const INPUT_ID: u8 = 1;
pub(super) const MAX_CONTACTS: [u8; 2] = [2, SLOTS as u8];

pub(super) fn descriptor() -> Vec<u8> {
    let mut d = vec![
        0x05, 0x0d, 0x09, 0x04, 0xa1, 0x01, // Digitizers / Touch Screen
        0x85, INPUT_ID,
    ];
    for _ in 0..SLOTS {
        #[rustfmt::skip]
        d.extend([
            0x09, 0x22, 0xa1, 0x02, // Finger (Logical)
            0x09, 0x42, 0x09, 0x32, 0x09, 0x47, // Tip switch, in range, confidence
            0x15, 0, 0x25, 1, 0x75, 1, 0x95, 3, 0x81, 2,
            0x95, 1, 0x81, 3, // one bit padding
            0x09, 0x51, 0x25, SLOTS as u8, 0x75, 4, 0x81, 2, // Contact ID
            0xa4, // push globals for Generic Desktop axes
            0x05, 1, 0x26, 0xff, 0x7f, 0x75, 16,
            0x55, 0x0f, 0x65, 0x11, // SI linear, 10^-1 cm
            0x09, 0x30, 0x46, 0x40, 1, 0x81, 2, // X, 320 mm
            0x09, 0x31, 0x46, 0xdc, 0, 0x81, 2, // Y, 220 mm
            0xb4, 0xc0, // pop globals, end Finger
        ]);
    }
    d.extend([0x85, MAX_CONTACTS[0], 0x09, 0x55, 0x75, 8, 0xb1, 2, 0xc0]);
    d
}

#[derive(Clone, Copy, Default)]
struct Slot {
    // The bridge assigns tracking IDs in 0..SLOTS. A lift has value -1.
    tracking_id: Option<u16>,
    x: u16,
    y: u16,
}

#[derive(Default)]
pub(super) struct Touchscreen {
    current: usize,
    slots: [Slot; SLOTS],
    sent: [Slot; SLOTS],
    lifted: [bool; SLOTS],
}

impl Touchscreen {
    pub(super) fn event(&mut self, event: VirtioInputEvent) {
        if event.kind != EV_ABS {
            return;
        }
        if event.code == ABS_MT_SLOT {
            self.current = event.value as usize;
            return;
        }
        let Some(slot) = self.slots.get_mut(self.current) else {
            return;
        };
        let coordinate = || (event.value.clamp(0, 65535) >> 1) as u16;
        match event.code {
            ABS_MT_TRACKING_ID => {
                // A new tracking ID starts a new contact, including when the
                // bridge frees and reuses this slot before the next SYN_REPORT.
                let next = u16::try_from(event.value).ok();
                self.lifted[self.current] |= slot.tracking_id.is_some() && next != slot.tracking_id;
                slot.tracking_id = next;
            }
            ABS_MT_POSITION_X => slot.x = coordinate(),
            ABS_MT_POSITION_Y => slot.y = coordinate(),
            _ => {}
        }
    }

    fn report(slots: &[Slot; SLOTS], old: &[Slot; SLOTS]) -> [u8; REPORT_SIZE] {
        let mut bytes = [0; REPORT_SIZE];
        bytes[0] = INPUT_ID;
        for (i, data) in bytes[1..]
            .as_chunks_mut::<CONTACT_SIZE>()
            .0
            .iter_mut()
            .enumerate()
        {
            // Report a lift with the same ID and last delivered position.
            let (flags, pos) = if slots[i].tracking_id.is_some() {
                (7, &slots[i])
            } else if old[i].tracking_id.is_some() {
                (4, &old[i])
            } else {
                continue;
            };
            data[0] = ((i as u8 + 1) << 4) | flags;
            data[1..3].copy_from_slice(&pos.x.to_le_bytes());
            data[3..5].copy_from_slice(&pos.y.to_le_bytes());
        }
        bytes
    }

    pub(super) fn sync(&mut self, mut send: impl FnMut(&[u8])) {
        // When a slot was reused, send an intermediate frame to end the old
        // contact before macOS sees the same HID identifier at a new position.
        let mut released = self.sent;
        let mut reused = false;
        for (i, slot) in released.iter_mut().enumerate() {
            if self.lifted[i] && slot.tracking_id.is_some() {
                slot.tracking_id = None;
                reused |= self.slots[i].tracking_id.is_some();
            }
        }
        if reused {
            send(&Self::report(&released, &self.sent));
            self.sent = released;
        }
        self.lifted.fill(false);
        send(&Self::report(&self.slots, &self.sent));
        self.sent = self.slots;
    }
}
