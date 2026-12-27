//! Convert evdev protocol B frames to one IOHID hand with finger children.
//! Coordinates are normalized over the full PVG panel (16.16 fixed point).
use super::event::{TOUCH, dispatch, record};
use std::collections::VecDeque;
use vvv_bridge_proto::input::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, EV_ABS, EV_SYN,
    MT_SLOTS as SLOTS, SYN_REPORT, VirtioInputEvent,
};

const DIGITIZER: u32 = 11;
const ABSOLUTE: u32 = 1;
const IN_RANGE_AND_TOUCHING: u32 = 3 << 16;
const DISPLAY_INTEGRATED: u32 = 1 << 19;
const PRESENCE: i32 = 1 | 2 | 32; // range, touch and identity changed
const POSITION: i32 = 4;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Slot {
    id: Option<u16>,
    x: i32,
    y: i32,
}

impl Slot {
    fn mask(self, old: Self) -> i32 {
        match (old.id, self.id) {
            (None, Some(_)) => PRESENCE | POSITION,
            (Some(_), None) => PRESENCE,
            (Some(_), Some(_)) if self != old => POSITION,
            _ => 0,
        }
    }
}

fn options(touching: bool) -> u32 {
    if touching {
        ABSOLUTE | IN_RANGE_AND_TOUCHING
    } else {
        ABSOLUTE
    }
}

#[derive(Default)]
pub(super) struct Touchscreen {
    current: usize,
    slots: [Slot; SLOTS],
    sent: [Slot; SLOTS],
    lifted: [bool; SLOTS],
}

impl Touchscreen {
    pub(super) fn push(&mut self, e: VirtioInputEvent, out: &mut VecDeque<Vec<u8>>) {
        if e.kind == EV_SYN && e.code == SYN_REPORT {
            self.sync(out);
            return;
        }
        if e.kind != EV_ABS {
            return;
        }
        if e.code == ABS_MT_SLOT {
            self.current = e.value as usize;
            return;
        }
        let Some(slot) = self.slots.get_mut(self.current) else {
            return;
        };
        match e.code {
            ABS_MT_TRACKING_ID => {
                let id = u16::try_from(e.value).ok();
                self.lifted[self.current] |= slot.id.is_some() && slot.id != id;
                slot.id = id;
            }
            ABS_MT_POSITION_X => slot.x = e.value.clamp(0, 65535),
            ABS_MT_POSITION_Y => slot.y = e.value.clamp(0, 65535),
            _ => {}
        }
    }

    fn sync(&mut self, out: &mut VecDeque<Vec<u8>>) {
        // A lift and new contact can reuse a slot, even its tracking ID,
        // within one SYN. Finish the old contact at its last position first.
        let mut released = self.sent;
        let mut reused = false;
        for (i, old) in released.iter_mut().enumerate() {
            if self.lifted[i] && old.id.is_some() {
                old.id = None;
                reused |= self.slots[i].id.is_some();
            }
        }
        if reused {
            self.report(&released, out);
            self.sent = released;
        }
        self.lifted.fill(false);
        self.report(&self.slots, out);
        self.sent = self.slots;
    }

    fn report(&self, slots: &[Slot; SLOTS], out: &mut VecDeque<Vec<u8>>) {
        let mut mask = 0;
        let mut count = 0;
        let mut active = 0;
        let (mut x, mut y) = (0, 0);
        for (&new, &old) in slots.iter().zip(&self.sent) {
            mask |= new.mask(old);
            if new.id.is_some() || old.id.is_some() {
                count += 1;
            }
            if new.id.is_some() {
                active += 1;
                x += new.x;
                y += new.y;
            }
        }
        if mask == 0 {
            return;
        }
        if active == 0 {
            for old in self.sent.iter().filter(|s| s.id.is_some()) {
                x += old.x;
                y += old.y;
            }
        }
        let divisor = if active == 0 { count as i32 } else { active };
        let flags = options(active != 0);
        let mut msg = dispatch(TOUCH, flags, 1 + count);
        // Each digitizer has a 16-byte header and a 22-word payload.
        // The hand carries the centroid and aggregate child event mask.
        let mut hand = [0; 22];
        hand[..8].copy_from_slice(&[x / divisor, y / divisor, 0, 0, 3, 0, mask, mask]);
        record(&mut msg, DIGITIZER, flags | DISPLAY_INTEGRATED, 0, &hand);
        for (i, (&new, &old)) in slots.iter().zip(&self.sent).enumerate() {
            if old.id.is_none() && new.id.is_none() {
                continue;
            }
            let pos = if new.id.is_some() { new } else { old };
            let id = i as i32 + 1;
            let mut finger = [0; 22];
            finger[..7].copy_from_slice(&[pos.x, pos.y, 0, id, 2, id, new.mask(old)]);
            // Quality orientation, unit quality/density/irregularity, 5-unit radii.
            let one = 1 << 16;
            finger[12..18].copy_from_slice(&[2, one, one, one, 5 * one, 5 * one]);
            record(&mut msg, DIGITIZER, options(new.id.is_some()), 1, &finger);
        }
        out.push_back(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_bridge_proto::input::{
        ABS_MT_POSITION_X as X, ABS_MT_POSITION_Y as Y, ABS_MT_SLOT as SLOT,
        ABS_MT_TRACKING_ID as ID,
    };

    const HAND: usize = 30;
    const FINGER: usize = HAND + 104;

    fn word(msg: &[u8], offset: usize) -> i32 {
        i32::from_le_bytes(msg[offset..offset + 4].try_into().unwrap())
    }

    fn frame(touch: &mut Touchscreen, changes: &[(u16, i32)]) -> VecDeque<Vec<u8>> {
        let mut out = VecDeque::new();
        for &(code, value) in changes {
            touch.push(VirtioInputEvent::abs(code, value), &mut out);
        }
        assert!(out.is_empty());
        touch.push(VirtioInputEvent::SYN, &mut out);
        out
    }

    #[test]
    fn sparse_contact_keeps_identity_and_last_position_on_lift() {
        let mut touch = Touchscreen::default();
        let down = &frame(&mut touch, &[(SLOT, 10), (ID, 0), (X, 60000), (Y, 234)])[0];
        assert_eq!(down[..2], [4, 2]);
        assert_eq!(word(down, 26), 2);
        assert_eq!(word(down, HAND + 4), 11);
        assert_eq!(word(down, HAND + 8), 0xb0001);
        assert_eq!(word(down, HAND + 32), 3);
        assert_eq!(word(down, FINGER + 8), 0x30001);
        assert_eq!(word(down, FINGER + 12), 1);
        assert_eq!(word(down, FINGER + 28), 11);
        assert_eq!(word(down, FINGER + 32), 2);
        assert_eq!(word(down, FINGER + 36), 11);
        assert_eq!(word(down, FINGER + 40), 39);
        assert!(frame(&mut touch, &[(X, 60000)]).is_empty());
        assert!(frame(&mut touch, &[(SLOT, 11), (X, 0), (ID, -1)]).is_empty());
        let up = &frame(&mut touch, &[(SLOT, 10), (ID, -1), (X, 0), (Y, 0)])[0];
        assert_eq!(word(up, FINGER + 8), 1);
        assert_eq!(word(up, FINGER + 36), 11);
        assert_eq!(word(up, FINGER + 40), 35);
        for i in [HAND, FINGER] {
            assert_eq!((word(up, i + 16), word(up, i + 20)), (60000, 234));
        }
        assert!(frame(&mut touch, &[]).is_empty());
    }

    #[test]
    fn hand_tracks_the_centroid_of_active_fingers_and_combines_changes() {
        let mut touch = Touchscreen::default();
        let down = &frame(&mut touch, &[(ID, 2), (X, 10), (SLOT, 3), (ID, 4), (X, 90)])[0];
        assert_eq!(word(down, HAND + 16), 50);
        let moved = &frame(&mut touch, &[(ID, -1), (SLOT, 0), (X, 70)])[0];
        assert_eq!(word(moved, 26), 3);
        assert_eq!(word(moved, HAND + 16), 70);
        assert_eq!(word(moved, HAND + 44), 39);
        assert_eq!(word(moved, FINGER + 40), 4);
        assert_eq!(word(moved, FINGER + 104 + 40), 35);
        let up = &frame(&mut touch, &[(ID, -1)])[0];
        assert_eq!(word(up, 26), 2);
    }

    #[test]
    fn slot_reuse_releases_old_contact_before_new_down() {
        for replacement in [&[(ID, -1), (ID, 7), (X, 200)][..], &[(ID, 8), (X, 200)][..]] {
            let mut touch = Touchscreen::default();
            frame(&mut touch, &[(ID, 7), (X, 100)]);
            let out = frame(&mut touch, replacement);
            assert_eq!(out.len(), 2);
            assert_eq!(word(&out[0], FINGER + 40), 35);
            assert_eq!(word(&out[0], FINGER + 16), 100);
            assert_eq!(word(&out[1], FINGER + 40), 39);
            assert_eq!(word(&out[1], FINGER + 16), 200);
        }
    }

    #[test]
    fn all_contacts_fit_one_guest_receive_buffer() {
        let mut touch = Touchscreen::default();
        let contacts: Vec<_> = (0..SLOTS as i32)
            .flat_map(|i| [(SLOT, i), (ID, i)])
            .collect();
        let out = frame(&mut touch, &contacts);
        assert_eq!(out.len(), 1);
        assert_eq!(word(&out[0], 26), 1 + SLOTS as i32);
        assert_eq!(out[0].len(), HAND + 104 * (1 + SLOTS));
        assert!(out[0].len() <= 2048);
    }
}
