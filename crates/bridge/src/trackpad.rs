//! Reconstruct two contacts for the virtio trackpad.
use std::time::{Duration, Instant};
use vvv_bridge_proto::{
    VirtioInputEvent as Event,
    input::{
        ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
        BTN_TOUCH, EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, ScrollPhase, iter_events,
    },
};

const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_PRESSURE: u16 = 0x3a;
const PRESSURE: i32 = 60;
const LOST_LIFT: Duration = Duration::from_millis(500);
// A briefer stationary pair can become a secondary click with tap-to-click.
const HOLD: Duration = Duration::from_millis(260);

// The supervisor declares a 3500 x 2500 pad. Keep both contacts away
// from the edges. Store the center in eighths of a viewer point to
// preserve the VNC streamer's fractional motion across samples.
const UNITS: i32 = 8;
const HOME: [i32; 2] = [1750, 1250];
const HALF_SPREAD: i32 = 300;

#[derive(Default, Clone, Copy)]
enum State {
    #[default]
    Idle,
    Dragging {
        last: Instant,
        first_motion_pending: bool,
    },
    Coasting,
    Holding {
        until: Instant,
    },
}

#[derive(Default)]
pub(crate) struct Trackpad {
    state: State,
    offset: [i32; 2],
    next_id: i32,
}

impl Trackpad {
    fn contacts(&self, out: &mut Vec<u8>, begin: bool) {
        let [vx, vy] = [HALF_SPREAD, 0];
        let x = HOME[0] + self.offset[0] / UNITS - vx;
        let y = HOME[1] + self.offset[1] / UNITS - vy;
        let mut push = |ev: Event| out.extend_from_slice(&ev.to_le_bytes());
        if begin {
            push(Event::key(BTN_TOUCH, true));
            push(Event::key(BTN_TOOL_DOUBLETAP, true));
            push(Event::abs(ABS_PRESSURE, PRESSURE));
        }
        for slot in 0..2 {
            push(Event::abs(ABS_MT_SLOT, slot));
            if begin {
                push(Event::abs(ABS_MT_TRACKING_ID, self.next_id + slot));
                push(Event::abs(ABS_MT_PRESSURE, PRESSURE));
            }
            push(Event::abs(ABS_MT_POSITION_X, x + slot * 2 * vx));
            push(Event::abs(ABS_MT_POSITION_Y, y + slot * 2 * vy));
        }
        push(Event::abs(ABS_X, x));
        push(Event::abs(ABS_Y, y));
        push(Event::SYN);
    }

    fn down(&mut self, out: &mut Vec<u8>) {
        self.contacts(out, true);
        self.next_id = (self.next_id + 2) & 0xffff;
    }

    fn hold(&mut self, now: Instant, out: &mut Vec<u8>) {
        if !matches!(self.state, State::Holding { .. }) {
            self.down(out);
            self.state = State::Holding { until: now + HOLD };
        }
    }

    fn lift(&mut self, out: &mut Vec<u8>) {
        let previous = self.state;
        if matches!(previous, State::Idle | State::Coasting) {
            self.state = State::Idle;
            return;
        }
        // Always move before lifting, even on a one-sample flick.
        // Otherwise a tap-enabled guest may generate a secondary click.
        if matches!(
            previous,
            State::Dragging {
                first_motion_pending: true,
                ..
            }
        ) {
            self.contacts(out, false);
        }
        self.state = State::Idle;
        for ev in [
            Event::key(BTN_TOUCH, false),
            Event::key(BTN_TOOL_DOUBLETAP, false),
            Event::abs(ABS_MT_SLOT, 0),
            Event::abs(ABS_MT_TRACKING_ID, -1),
            Event::abs(ABS_MT_SLOT, 1),
            Event::abs(ABS_MT_TRACKING_ID, -1),
            Event::abs(ABS_PRESSURE, 0),
            Event::SYN,
        ] {
            out.extend_from_slice(&ev.to_le_bytes());
        }
        self.offset = [0, 0];
    }

    pub(crate) fn expire(&mut self, now: Instant) -> Option<Vec<u8>> {
        match self.state {
            State::Dragging { last, .. } if now.saturating_duration_since(last) >= LOST_LIFT => {}
            State::Holding { until } if now >= until => {}
            _ => return None,
        }
        let mut out = Vec::new();
        self.lift(&mut out);
        Some(out)
    }

    pub(crate) fn report(&mut self, now: Instant, phase: ScrollPhase, report: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // A stationary pair must outlast the tap timeout, including when a
        // zero-motion begin is immediately followed by cancel. A new drag
        // reuses these contacts instead of lifting and tapping them.
        if matches!(self.state, State::Holding { .. })
            && matches!(
                phase,
                ScrollPhase::Cancel | ScrollPhase::Momentum | ScrollPhase::MomentumEnd
            )
        {
            return out;
        }
        match phase {
            ScrollPhase::Cancel => {
                self.lift(&mut out);
                return out;
            }
            ScrollPhase::Momentum | ScrollPhase::MomentumEnd => {
                // Some clients omit the finger-up before the first momentum sample.
                if matches!(self.state, State::Dragging { .. }) {
                    self.lift(&mut out);
                    self.state = State::Coasting;
                }
                // Marionette ends its momentum stream when the fingers return.
                // Report a stationary pair so libinput can cancel the guest fling.
                if phase == ScrollPhase::MomentumEnd && matches!(self.state, State::Coasting) {
                    self.hold(now, &mut out);
                }
                return out;
            }
            ScrollPhase::Begin if matches!(self.state, State::Dragging { .. }) => {
                self.lift(&mut out)
            }
            _ => {}
        }
        let mut dx = 0i32;
        let mut dy = 0i32;
        for event in iter_events(report) {
            match (event.kind, event.code) {
                (EV_REL, REL_HWHEEL_HI_RES) => dx = dx.saturating_add(event.value),
                (EV_REL, REL_WHEEL_HI_RES) => dy = dy.saturating_sub(event.value),
                _ => {} // Legacy detents describe the same movement.
            }
        }
        if dx == 0 && dy == 0 && phase == ScrollPhase::Begin {
            self.hold(now, &mut out);
        } else if dx != 0 || dy != 0 {
            let first = matches!(self.state, State::Idle | State::Coasting);
            if first || matches!(self.state, State::Holding { .. }) {
                // VNC already recognized a scroll. libinput needs ~3.2 mm
                // to distinguish a slow drag from a tap. Use the same
                // distance when dragging from a stationary hold.
                let distance = 160.0;
                let length = f64::from(dx).hypot(f64::from(dy));
                let lead = |v| (-f64::from(v) * distance / length).round() as i32 * UNITS;
                if first {
                    self.offset = [lead(dx), lead(dy)];
                    self.down(&mut out);
                    self.offset = [0, 0];
                } else {
                    self.offset = [-lead(dx), -lead(dy)];
                }
            }
            self.offset[0] = self.offset[0]
                .saturating_add(dx)
                .clamp(-1150 * UNITS, 1150 * UNITS);
            self.offset[1] = self.offset[1]
                .saturating_add(dy)
                .clamp(-950 * UNITS, 950 * UNITS);
            if !first {
                self.contacts(&mut out, false);
            }
            self.state = State::Dragging {
                last: now,
                first_motion_pending: first,
            };
        }
        if phase == ScrollPhase::End && matches!(self.state, State::Dragging { .. }) {
            self.lift(&mut out);
            self.state = State::Coasting;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_bridge_proto::input::encode_report;

    fn events(bytes: &[u8]) -> Vec<Event> {
        iter_events(bytes).collect()
    }

    #[test]
    fn contacts_move_together_and_keep_subpoint_motion() {
        let now = Instant::now();
        let mut pad = Trackpad::default();
        let delta = encode_report(&[
            Event::rel(REL_HWHEEL_HI_RES, 4),
            Event::rel(REL_WHEEL_HI_RES, -8),
            Event::rel(8, -1),
        ]);
        let down = events(&pad.report(now, ScrollPhase::Begin, &delta));
        assert!(down.contains(&Event::key(BTN_TOUCH, true)));
        assert!(down.contains(&Event::key(BTN_TOOL_DOUBLETAP, true)));
        assert!(down.contains(&Event::abs(ABS_MT_TRACKING_ID, 0)));
        assert!(down.contains(&Event::abs(ABS_MT_TRACKING_ID, 1)));
        assert_eq!(down.last(), Some(&Event::SYN));
        let movement = events(&pad.report(now, ScrollPhase::Update, &delta));
        for slot in 0..2 {
            assert_eq!(
                &movement[slot * 3..slot * 3 + 3],
                &[
                    Event::abs(ABS_MT_SLOT, slot as i32),
                    Event::abs(
                        ABS_MT_POSITION_X,
                        HOME[0] + 1 + (2 * slot as i32 - 1) * HALF_SPREAD
                    ),
                    Event::abs(ABS_MT_POSITION_Y, HOME[1] + 2),
                ]
            );
        }
        let end = events(&pad.report(now, ScrollPhase::End, &delta));
        assert!(end.contains(&Event::abs(ABS_MT_POSITION_Y, HOME[1] + 3)));
        assert_eq!(
            end.iter()
                .filter(|&&e| e == Event::abs(ABS_MT_TRACKING_ID, -1))
                .count(),
            2
        );
        assert!(pad.report(now, ScrollPhase::Momentum, &delta).is_empty());
    }

    #[test]
    fn momentum_end_holds_two_fingers_only_after_a_drag() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, 8)]);
        let empty = encode_report(&[]);
        let mut pad = Trackpad::default();
        assert!(pad.report(now, ScrollPhase::MomentumEnd, &empty).is_empty());
        pad.report(now, ScrollPhase::Begin, &delta);
        pad.report(now, ScrollPhase::End, &empty);
        assert!(pad.report(now, ScrollPhase::Momentum, &delta).is_empty());
        let hold = events(&pad.report(now, ScrollPhase::MomentumEnd, &empty));
        assert!(hold.contains(&Event::key(BTN_TOOL_DOUBLETAP, true)));
        assert!(hold.contains(&Event::abs(ABS_MT_TRACKING_ID, 2)));
        assert!(hold.contains(&Event::abs(ABS_MT_TRACKING_ID, 3)));
        assert!(pad.report(now, ScrollPhase::MomentumEnd, &empty).is_empty());
        assert!(pad.expire(now + HOLD - Duration::from_millis(1)).is_none());
        let up = events(&pad.expire(now + HOLD).unwrap());
        assert_eq!(
            up.iter()
                .filter(|&&e| e == Event::abs(ABS_MT_TRACKING_ID, -1))
                .count(),
            2
        );
        assert!(pad.expire(now + HOLD).is_none());
        assert!(
            pad.report(now + HOLD, ScrollPhase::MomentumEnd, &empty)
                .is_empty()
        );
    }

    #[test]
    fn brief_rest_cannot_tap_and_an_immediate_drag_reuses_the_contacts() {
        let now = Instant::now();
        let empty = encode_report(&[]);
        let mut pad = Trackpad::default();
        let down = events(&pad.report(now, ScrollPhase::Begin, &empty));
        assert!(down.contains(&Event::key(BTN_TOUCH, true)));
        assert!(pad.report(now, ScrollPhase::Cancel, &empty).is_empty());
        assert!(pad.report(now, ScrollPhase::End, &empty).is_empty());
        assert!(pad.expire(now + HOLD).is_some());

        let now = now + HOLD;
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, 8)]);
        pad.report(now, ScrollPhase::Begin, &empty);
        let motion = events(&pad.report(now, ScrollPhase::Begin, &delta));
        assert!(motion.iter().any(|e| e.code == ABS_MT_POSITION_Y));
        assert!(!motion.iter().any(|e| e.code == ABS_MT_TRACKING_ID));
        assert!(pad.expire(now + HOLD).is_none());
        let up = events(&pad.report(now + HOLD, ScrollPhase::End, &empty));
        assert!(up.contains(&Event::key(BTN_TOUCH, false)));
    }

    #[test]
    fn one_sample_flick_moves_before_lift_and_lost_lift_expires() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, 8)]);
        let mut pad = Trackpad::default();
        for phase in [ScrollPhase::Cancel, ScrollPhase::Momentum, ScrollPhase::End] {
            pad.report(now, ScrollPhase::Update, &delta);
            let up = events(&pad.report(now, phase, &encode_report(&[])));
            let motion = up.iter().position(|e| e.code == ABS_MT_POSITION_Y).unwrap();
            let lift = up
                .iter()
                .position(|&e| e == Event::key(BTN_TOUCH, false))
                .unwrap();
            assert!(motion < lift);
            assert_eq!(up.last(), Some(&Event::SYN));
            assert!(pad.expire(now + LOST_LIFT).is_none());
        }
        pad.report(now, ScrollPhase::Begin, &delta);
        assert!(pad.expire(now).is_none());
        let up = events(&pad.expire(now + LOST_LIFT).unwrap());
        assert!(up.contains(&Event::key(BTN_TOUCH, false)));
        assert!(pad.expire(now + LOST_LIFT).is_none());
    }
}
