//! Convert a viewer's active touch contacts into virtio protocol B reports.
use crate::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y, BTN_TOUCH,
    InputDevice, InputSender, Screen, VirtioInput, VirtioInputEvent,
};
use anyhow::Result;
use std::sync::Mutex;
use vvv_bridge_proto::input::MT_SLOTS;

/// Stable contact ID with coordinates normalized to the full viewer canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchContact {
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

impl TouchContact {
    pub fn from_pixel(id: u8, x: i32, y: i32, (w, h): (u16, u16)) -> Self {
        let scale = |p: i32, extent: u16| {
            let max = i64::from(extent.saturating_sub(1).max(1));
            ((i64::from(p).clamp(0, max) * 65535 + max / 2) / max) as u16
        };
        Self {
            id,
            x: scale(x, w),
            y: scale(y, h),
        }
    }

    pub fn pixel(self, (w, h): (u16, u16)) -> (i32, i32) {
        let scale = |p: u16, extent: u16| {
            ((u32::from(p) * u32::from(extent.saturating_sub(1)) + 32767) / 65535) as i32
        };
        (scale(self.x, w), scale(self.y, h))
    }
}

pub struct TouchDevice {
    device: VirtioInput,
    state: Mutex<TouchState>,
}

impl TouchDevice {
    pub fn new(sender: InputSender) -> Self {
        Self {
            device: VirtioInput::new(sender, InputDevice::Touch),
            state: Mutex::default(),
        }
    }

    /// Submit one snapshot after the viewer seat has granted input.
    pub fn report(
        &self,
        screen: &Screen,
        contacts: impl IntoIterator<Item = TouchContact>,
    ) -> Result<()> {
        let viewport = if screen.has_viewer_canvas() {
            let Some(viewport) = screen.viewport() else {
                return Ok(());
            };
            Some(viewport)
        } else {
            None
        };
        let mut active = Vec::with_capacity(MT_SLOTS);
        for mut c in contacts {
            if let Some(view) = viewport {
                let Some((x, y)) = view.touch(c.x, c.y) else {
                    continue;
                };
                (c.x, c.y) = (x, y);
            }
            if !active.iter().any(|a: &TouchContact| a.id == c.id) {
                active.push(c);
                if active.len() == MT_SLOTS {
                    break;
                }
            }
        }
        let mut state = self.state.lock().unwrap();
        let events = state.update(&active);
        if events.is_empty() {
            return Ok(());
        }
        self.device.report_events(&events)
    }

    pub fn release_all(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let events = state.release_all();
        if events.is_empty() {
            return Ok(());
        }
        self.device.report_events(&events)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveTouch {
    contact_id: u8,
    tracking_id: usize,
    x: u16,
    y: u16,
}

#[derive(Default)]
struct TouchState {
    slots: [Option<ActiveTouch>; MT_SLOTS],
    primary_slot: Option<usize>,
    last_st_pos: Option<(u16, u16)>,
    btn_touch: bool,
    next_tracking_id: usize,
}

impl TouchState {
    fn update(&mut self, active: &[TouchContact]) -> Vec<VirtioInputEvent> {
        let mut events = Vec::new();
        // Prefer fresh tracking IDs even when a contact leaves in this report.
        let mut reserved_ids = [false; MT_SLOTS];
        for touch in self.slots.iter().flatten() {
            reserved_ids[touch.tracking_id] = true;
        }

        for (s, entry) in self.slots.iter_mut().enumerate() {
            if let Some(cur) = *entry
                && !active.iter().any(|c| c.id == cur.contact_id)
            {
                *entry = None;
                events.push(VirtioInputEvent::abs(ABS_MT_SLOT, s as i32));
                events.push(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1));
            }
        }

        for c in active {
            if let Some(s) = self
                .slots
                .iter()
                .position(|e| e.is_some_and(|cur| cur.contact_id == c.id))
            {
                let cur = self.slots[s].as_mut().unwrap();
                if (cur.x, cur.y) != (c.x, c.y) {
                    cur.x = c.x;
                    cur.y = c.y;
                    events.push(VirtioInputEvent::abs(ABS_MT_SLOT, s as i32));
                    events.push(VirtioInputEvent::abs(ABS_MT_POSITION_X, i32::from(c.x)));
                    events.push(VirtioInputEvent::abs(ABS_MT_POSITION_Y, i32::from(c.y)));
                }
            } else {
                let preferred = usize::from(c.id);
                let slot = if preferred < MT_SLOTS && self.slots[preferred].is_none() {
                    Some(preferred)
                } else {
                    self.slots.iter().position(Option::is_none)
                };
                if let Some(s) = slot {
                    let tid = (0..MT_SLOTS)
                        .map(|offset| (self.next_tracking_id + offset) % MT_SLOTS)
                        .find(|&id| !reserved_ids[id])
                        // A frame replacing more than half the contacts may
                        // exhaust fresh IDs. Recycle only a released ID.
                        .or_else(|| {
                            (0..MT_SLOTS).find(|&id| {
                                self.slots.iter().flatten().all(|t| t.tracking_id != id)
                            })
                        })
                        .expect("a free slot has a free tracking ID");
                    reserved_ids[tid] = true;
                    self.next_tracking_id = (tid + 1) % MT_SLOTS;
                    self.slots[s] = Some(ActiveTouch {
                        contact_id: c.id,
                        tracking_id: tid,
                        x: c.x,
                        y: c.y,
                    });
                    events.push(VirtioInputEvent::abs(ABS_MT_SLOT, s as i32));
                    events.push(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, tid as i32));
                    events.push(VirtioInputEvent::abs(ABS_MT_POSITION_X, i32::from(c.x)));
                    events.push(VirtioInputEvent::abs(ABS_MT_POSITION_Y, i32::from(c.y)));
                }
            }
        }

        if self.primary_slot.is_none_or(|p| self.slots[p].is_none()) {
            self.primary_slot = self.slots.iter().position(Option::is_some);
        }
        let now_touching = self.primary_slot.is_some();
        if now_touching != self.btn_touch {
            self.btn_touch = now_touching;
            events.push(VirtioInputEvent::key(BTN_TOUCH, now_touching));
        }
        if let Some(p) = self.primary_slot
            && let Some(cur) = self.slots[p]
            && self.last_st_pos != Some((cur.x, cur.y))
        {
            self.last_st_pos = Some((cur.x, cur.y));
            events.push(VirtioInputEvent::abs(ABS_X, i32::from(cur.x)));
            events.push(VirtioInputEvent::abs(ABS_Y, i32::from(cur.y)));
        }
        if !now_touching {
            self.last_st_pos = None;
        }

        events
    }

    fn release_all(&mut self) -> Vec<VirtioInputEvent> {
        let mut events = Vec::new();
        for (s, entry) in self.slots.iter_mut().enumerate() {
            if entry.take().is_some() {
                events.push(VirtioInputEvent::abs(ABS_MT_SLOT, s as i32));
                events.push(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1));
            }
        }
        if self.btn_touch {
            self.btn_touch = false;
            events.push(VirtioInputEvent::key(BTN_TOUCH, false));
        }
        self.primary_slot = None;
        self.last_st_pos = None;
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_contacts_round_trip_at_letterbox_edges() {
        for canvas in [(1024, 768), (1366, 768), (768, 1024), (1280, 720)] {
            let view = crate::Viewport::new((800, 600), canvas);
            let r = view.rect;
            let at = |x, y| {
                let c = TouchContact::from_pixel(44, x, y, canvas);
                assert_eq!(c.pixel(canvas), (x, y));
                view.touch(c.x, c.y)
            };
            let (x, y) = (r.x as i32, r.y as i32);
            assert!(at(x, y).is_some());
            assert!(at(x + r.width as i32 - 1, y + r.height as i32 - 1).is_some());
            if x > 0 {
                assert_eq!(at(x - 1, y), None);
            }
            if y > 0 {
                assert_eq!(at(x, y - 1), None);
            }
        }
    }

    fn make_report(contacts: &[(u8, bool, u16, u16)]) -> Vec<TouchContact> {
        contacts
            .iter()
            .filter(|c| c.1)
            .map(|&(id, _, x, y)| TouchContact { id, x, y })
            .collect()
    }

    #[test]
    fn multitouch_tracking_id_wrap_skips_a_held_contact() {
        let mut st = TouchState::default();
        let held = [(0, true, 1000, 2000)];
        let held_and_tap = [(0, true, 1000, 2000), (1, true, 3000, 4000)];
        let first = st.update(&make_report(&held));
        assert_eq!(first[1], VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 0));

        for tap in 1..=MT_SLOTS {
            let down = st.update(&make_report(&held_and_tap));
            assert_eq!(down[0], VirtioInputEvent::abs(ABS_MT_SLOT, 1));
            let tracking = down[1];
            assert_eq!(
                tracking,
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, tracking.value)
            );
            assert!(
                (1..MT_SLOTS as i32).contains(&tracking.value),
                "tap {tap} assigned tracking ID {}, held contact has 0",
                tracking.value,
            );
            assert_eq!(
                st.update(&make_report(&held)),
                vec![
                    VirtioInputEvent::abs(ABS_MT_SLOT, 1),
                    VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
                ]
            );
        }
    }

    #[test]
    fn multitouch_replacement_does_not_reuse_an_id_in_the_same_report() {
        let mut st = TouchState::default();
        // Both contact IDs fall back to slot 0.
        let first = st.update(&make_report(&[(15, true, 1000, 2000)]));
        assert_eq!(first[1], VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 0));
        // Make the ID about to be retired the allocator's next candidate.
        st.next_tracking_id = 0;

        let replacement = st.update(&make_report(&[(16, true, 3000, 4000)]));
        assert_eq!(
            &replacement[..3],
            &[
                VirtioInputEvent::abs(ABS_MT_SLOT, 0),
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
                VirtioInputEvent::abs(ABS_MT_SLOT, 0),
            ]
        );
        let tracking = replacement[3];
        assert_eq!(
            tracking,
            VirtioInputEvent::abs(ABS_MT_TRACKING_ID, tracking.value)
        );
        assert!((1..MT_SLOTS as i32).contains(&tracking.value));
    }

    #[test]
    fn multitouch_protocol_b_tracks_packed_contacts_and_lifts() {
        let mut st = TouchState::default();

        // Finger 0 and Finger 1 touch down.
        let ev1 = st.update(&make_report(&[
            (0, true, 1000, 2000),
            (1, true, 3000, 4000),
        ]));
        assert_eq!(
            ev1,
            vec![
                VirtioInputEvent::abs(ABS_MT_SLOT, 0),
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 0),
                VirtioInputEvent::abs(ABS_MT_POSITION_X, 1000),
                VirtioInputEvent::abs(ABS_MT_POSITION_Y, 2000),
                VirtioInputEvent::abs(ABS_MT_SLOT, 1),
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 1),
                VirtioInputEvent::abs(ABS_MT_POSITION_X, 3000),
                VirtioInputEvent::abs(ABS_MT_POSITION_Y, 4000),
                VirtioInputEvent::key(BTN_TOUCH, true),
                VirtioInputEvent::abs(ABS_X, 1000),
                VirtioInputEvent::abs(ABS_Y, 2000),
            ]
        );

        // Finger 0 lifts while Finger 1 stays down (and moves on the next packed report).
        let ev2 = st.update(&make_report(&[
            (0, false, 1000, 2000),
            (1, true, 3000, 4000),
        ]));
        assert_eq!(
            ev2,
            vec![
                VirtioInputEvent::abs(ABS_MT_SLOT, 0),
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
                VirtioInputEvent::abs(ABS_X, 3000),
                VirtioInputEvent::abs(ABS_Y, 4000),
            ]
        );

        // Next report packs Finger 1 into array index 0; slot 1 must update without reopening slot 0.
        let ev3 = st.update(&make_report(&[(1, true, 3500, 4500)]));
        assert_eq!(
            ev3,
            vec![
                VirtioInputEvent::abs(ABS_MT_SLOT, 1),
                VirtioInputEvent::abs(ABS_MT_POSITION_X, 3500),
                VirtioInputEvent::abs(ABS_MT_POSITION_Y, 4500),
                VirtioInputEvent::abs(ABS_X, 3500),
                VirtioInputEvent::abs(ABS_Y, 4500),
            ]
        );

        // Release all lifts slot 1 and clears BTN_TOUCH.
        let rel = st.release_all();
        assert_eq!(
            rel,
            vec![
                VirtioInputEvent::abs(ABS_MT_SLOT, 1),
                VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
                VirtioInputEvent::key(BTN_TOUCH, false),
            ]
        );
        assert!(st.release_all().is_empty());
    }
}
