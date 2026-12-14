//! The viewer supplies normalized, direct contacts using evdev protocol B.
//! AppleVirtIOInput exposes pointer events only. Translate deliberate two-finger
//! gestures without generating extra clicks or moving the viewer's pointer.
use vvv_bridge_proto::{VirtioInputEvent, input::*};

#[derive(Debug, PartialEq)]
pub enum Gesture {
    Scroll(i32),
    Zoom(bool),
}

#[derive(Default, Clone, Copy)]
struct Slot {
    id: Option<i32>,
    x: Option<u16>,
    y: Option<u16>,
}

#[derive(Clone, Copy)]
struct Pair {
    ids: [i32; 2],
    center_y: i32,
    span: i32,
}

#[derive(Default)]
pub struct Touch {
    current: usize,
    slots: [Slot; 11],
    origin: Option<Pair>,
    pinching: Option<bool>,
}

impl Touch {
    pub fn event(&mut self, ev: VirtioInputEvent) -> Option<Gesture> {
        match (ev.kind, ev.code) {
            (EV_ABS, ABS_MT_SLOT) => self.current = ev.value as usize,
            (EV_ABS, code) => {
                let s = self.slots.get_mut(self.current)?;
                match code {
                    ABS_MT_TRACKING_ID => {
                        *s = Slot {
                            id: (ev.value >= 0).then_some(ev.value),
                            ..Default::default()
                        }
                    }
                    ABS_MT_POSITION_X => s.x = ev.value.try_into().ok(),
                    ABS_MT_POSITION_Y => s.y = ev.value.try_into().ok(),
                    _ => {}
                }
            }
            (EV_SYN, SYN_REPORT) => return self.finish_frame(),
            _ => {}
        }
        None
    }

    fn pair(&self) -> Option<Pair> {
        let mut contacts = self.slots.iter().filter(|s| s.id.is_some());
        let (a, b) = (contacts.next()?, contacts.next()?);
        if contacts.next().is_some() || a.id == b.id {
            return None;
        }
        let (y1, y2) = (i32::from(a.y?), i32::from(b.y?));
        let dx = i32::from(a.x?) - i32::from(b.x?);
        Some(Pair {
            ids: [a.id?, b.id?],
            center_y: (y1 + y2) / 2,
            span: f64::from(dx).hypot(f64::from(y1 - y2)) as i32,
        })
    }

    fn finish_frame(&mut self) -> Option<Gesture> {
        // One wheel detent per ~2% of the display, one zoom step per ~6%.
        // Lock the gesture until lift so pinch drift cannot also scroll.
        const PAN: i32 = 1300;
        const PINCH: i32 = 3900;
        let pair = self.pair();
        let Some((now, start)) = pair.zip(self.origin).filter(|(a, b)| a.ids == b.ids) else {
            self.origin = pair;
            self.pinching = None;
            return None;
        };
        let dy = now.center_y - start.center_y;
        let spread = now.span - start.span;
        if self.pinching.is_none() {
            if spread.abs() >= PINCH && spread.abs() > 2 * dy.abs() {
                self.pinching = Some(true);
            } else if dy.abs() >= PAN && spread.abs() < 2 * dy.abs() {
                self.pinching = Some(false);
            }
        }
        match self.pinching {
            Some(true) if spread.abs() >= PINCH => {
                self.origin = Some(now);
                Some(Gesture::Zoom(spread > 0))
            }
            Some(false) if dy.abs() >= PAN => {
                self.origin = Some(Pair {
                    center_y: now.center_y - dy % PAN,
                    ..now
                });
                Some(Gesture::Scroll((-dy / PAN).clamp(-8, 8)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(t: &mut Touch, points: &[(i32, i32, i32)]) -> Option<Gesture> {
        for &(slot, x, y) in points {
            t.event(VirtioInputEvent::abs(ABS_MT_SLOT, slot));
            if t.slots[slot as usize].id.is_none() {
                t.event(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, slot));
            }
            t.event(VirtioInputEvent::abs(ABS_MT_POSITION_X, x));
            t.event(VirtioInputEvent::abs(ABS_MT_POSITION_Y, y));
        }
        t.event(VirtioInputEvent::SYN)
    }
    #[test]
    fn pinch_ignores_pan_and_resets_on_lift() {
        let mut t = Touch::default();
        assert_eq!(frame(&mut t, &[(0, 20000, 12000)]), None);
        assert_eq!(frame(&mut t, &[(8, 30000, 12000)]), None);
        assert_eq!(
            frame(&mut t, &[(8, 35000, 12000)]),
            Some(Gesture::Zoom(true))
        );
        assert_eq!(frame(&mut t, &[(8, 35000, 15000), (0, 20000, 15000)]), None);
        assert_eq!(
            frame(&mut t, &[(8, 30000, 15000)]),
            Some(Gesture::Zoom(false))
        );
        t.event(VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1));
        assert_eq!(t.event(VirtioInputEvent::SYN), None);
        assert_eq!(frame(&mut t, &[(8, 50000, 65000)]), None);
    }
    #[test]
    fn scroll_accumulates_and_stops_on_third_contact() {
        let mut t = Touch::default();
        assert_eq!(frame(&mut t, &[(2, 1000, 4000), (5, 5000, 4000)]), None);
        assert_eq!(frame(&mut t, &[(2, 1000, 3000), (5, 5000, 3000)]), None);
        assert_eq!(
            frame(&mut t, &[(2, 1000, 1000), (5, 5000, 1000)]),
            Some(Gesture::Scroll(2))
        );
        assert_eq!(
            frame(&mut t, &[(0, 500, 9000), (2, 0, 9000), (5, 9000, 9000)]),
            None
        );
    }
}
