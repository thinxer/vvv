//! Reconstruct two contacts for the virtio and USB trackpads.
use std::time::{Duration, Instant};
use vvv_bridge_proto::{
    VirtioInputEvent as Event,
    input::{
        ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
        BTN_TOUCH, EV_REL, REL_HWHEEL_HI_RES, REL_WHEEL_HI_RES, ScrollPhase, TrackpadTransform,
        iter_events,
    },
};

const BTN_TOOL_DOUBLETAP: u16 = 0x14d;
const ABS_PRESSURE: u16 = 0x18;
const ABS_MT_PRESSURE: u16 = 0x3a;
const PRESSURE: i32 = 60;
// Darwin estimates release velocity from recent contact frames. Display-rate
// reports and a lift in the same packet can leave a short flick with no inertia.
const USB_FRAME: Duration = Duration::from_millis(8);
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
        frames: u8,
        usb: Option<UsbDrag>,
    },
    Transforming {
        last: Instant,
        vector: [i32; 2],
        motion: TransformMotion,
    },
    Coasting,
    Holding {
        since: Instant,
    },
}

#[derive(Clone, Copy)]
enum TransformMotion {
    Sent,
    Coalescing,
    // The midpoint was sent. The target is due one USB frame later.
    MidpointSent,
}

// Keep one target (Trackpad::offset), never a queue of viewer samples.
#[derive(Clone, Copy)]
struct UsbDrag {
    sent: [i32; 2],
    next: Instant,
    ending: bool,
}

#[derive(Default)]
pub(crate) struct Trackpad {
    state: State,
    offset: [i32; 2],
    next_id: i32,
    device: Device,
}

#[derive(Default)]
enum Device {
    #[default]
    Virtio,
    Usb {
        needs_wake: bool,
    },
}

impl Trackpad {
    pub(crate) fn usb() -> Self {
        Self {
            device: Device::Usb { needs_wake: true },
            ..Self::default()
        }
    }

    // Darwin starts its multitouch session on the first interrupt. An
    // empty frame on the viewer's first input lets that happen before
    // a swipe, without starting the session during guest boot.
    pub(crate) fn wake(&mut self) -> Option<[u8; 8]> {
        if let Device::Usb { needs_wake } = &mut self.device
            && std::mem::take(needs_wake)
        {
            return Some(Event::SYN.to_le_bytes());
        }
        None
    }

    fn contacts(&self, out: &mut Vec<u8>, begin: bool) {
        let vector = match self.state {
            State::Transforming { vector, .. } => vector,
            _ => [HALF_SPREAD, 0],
        };
        self.contacts_at(out, begin, self.offset, vector);
    }

    fn contacts_at(&self, out: &mut Vec<u8>, begin: bool, offset: [i32; 2], [vx, vy]: [i32; 2]) {
        let x = HOME[0] + offset[0] / UNITS - vx;
        let y = HOME[1] + offset[1] / UNITS - vy;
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
            self.state = State::Holding { since: now };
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
            State::Dragging { frames: 1.., .. }
                | State::Transforming {
                    motion: TransformMotion::Coalescing | TransformMotion::MidpointSent,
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

    pub(crate) fn usb_deadline(&self) -> Option<Instant> {
        match self.state {
            State::Dragging {
                frames,
                usb: Some(usb),
                ..
            } if frames > 0 || usb.ending => Some(usb.next),
            State::Transforming {
                last,
                motion: TransformMotion::MidpointSent,
                ..
            } => Some(last + USB_FRAME),
            // Expiring a stationary hold on the next viewer packet can
            // put the lift and the new touchdown in the same USB frame.
            State::Holding { since } if matches!(self.device, Device::Usb { .. }) => {
                Some(since + HOLD)
            }
            _ => None,
        }
    }

    fn end_drag(&mut self, out: &mut Vec<u8>) {
        match &mut self.state {
            // Finish the movement, then lift on a separate USB frame. The
            // viewer's first momentum event can arrive before either frame.
            State::Dragging { usb: Some(usb), .. } => usb.ending = true,
            State::Dragging { .. } => {
                self.lift(out);
                self.state = State::Coasting;
            }
            _ => {}
        }
    }

    pub(crate) fn expire(&mut self, now: Instant) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        match &mut self.state {
            State::Dragging { last, .. } | State::Transforming { last, .. }
                if now.saturating_duration_since(*last) >= LOST_LIFT =>
            {
                self.lift(&mut out)
            }
            State::Holding { since } if now >= *since + HOLD => self.lift(&mut out),
            State::Transforming {
                last,
                motion: motion @ TransformMotion::MidpointSent,
                ..
            } if now >= *last + USB_FRAME => {
                *motion = TransformMotion::Sent;
                self.contacts(&mut out, false);
            }
            State::Dragging {
                frames,
                usb: Some(usb),
                ..
            } if now >= usb.next => {
                if *frames > 0 {
                    for (sent, target) in usb.sent.iter_mut().zip(self.offset) {
                        *sent += (target - *sent) / i32::from(*frames);
                    }
                    *frames -= 1;
                    usb.next = now + USB_FRAME;
                    let sent = usb.sent;
                    self.contacts_at(&mut out, false, sent, [HALF_SPREAD, 0]);
                } else if usb.ending {
                    self.lift(&mut out);
                    self.state = State::Coasting;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
        Some(out)
    }

    pub(crate) fn transform(&mut self, now: Instant, update: TrackpadTransform) -> Vec<u8> {
        let mut out = Vec::new();
        if update.scale == 0.0 {
            if matches!(self.state, State::Transforming { .. }) {
                self.lift(&mut out);
            }
            return out;
        }
        // The pair rotates around a fixed center in pad coordinates. Apple
        // measures positive angles counterclockwise, while pad Y grows down.
        let scale = f64::from(update.scale);
        let (rest, radius) = match self.device {
            Device::Virtio => (500.0, (500.0 * scale).clamp(80.0, 1000.0)),
            Device::Usb { .. } => {
                // Darwin turns changes of separation into successive zoom
                // factors. Give each doubling the same travel. Below 0.5x
                // continue along the tangent so the contacts stay apart
                // down to 0.1x. A linear radius used to stall at 2x.
                let travel = if scale < 0.5 {
                    2.0 * scale - 1.0 - std::f64::consts::LN_2
                } else {
                    scale.ln()
                };
                (650.0, (650.0 + 375.0 * travel).clamp(80.0, 1200.0))
            }
        };
        let (sin, cos) = (-f64::from(update.rotation_degrees)).to_radians().sin_cos();
        let vector = [(radius * cos).round() as i32, (radius * sin).round() as i32];
        let first = !matches!(
            self.state,
            State::Transforming { .. } | State::Holding { .. }
        );
        if first {
            let dx = f64::from(vector[0]) - rest;
            let dy = f64::from(vector[1]);
            let length = dx.hypot(dy);
            if length == 0.0 {
                return out;
            }
            self.lift(&mut out);
            // Start just behind the requested movement. Otherwise libinput
            // consumes the first part of the transform recognizing the pinch.
            let start = [
                (rest - 150.0 * dx / length).round() as i32,
                (-150.0 * dy / length).round() as i32,
            ];
            self.state = State::Transforming {
                last: now,
                vector: start,
                motion: TransformMotion::Sent,
            };
            self.down(&mut out);
        }
        // Magnify and rotate can arrive back to back for one hardware sample.
        // Merge them into the next frame to keep libinput's speed estimate valid.
        let (last, previous, motion) = match self.state {
            State::Transforming {
                last,
                vector,
                motion,
            } => (last, vector, motion),
            _ => (now, vector, TransformMotion::Sent),
        };
        let interval = now.saturating_duration_since(last);
        let (last, motion) =
            if matches!(motion, TransformMotion::MidpointSent) && interval < USB_FRAME {
                // Replace the pending target without delaying its deadline.
                (last, motion)
            } else if first || interval < Duration::from_millis(3) {
                (last, TransformMotion::Coalescing)
            } else if matches!(self.device, Device::Usb { .. })
                && interval >= USB_FRAME * 3 / 2
                && previous[1] == 0
                && vector[1] == 0
                && previous[0] > 0
                && vector[0] > 0
                && previous[0].abs_diff(vector[0]) >= 2
            {
                // At display cadence Darwin can discard alternate pinch samples.
                // Split finger travel only for a pure pinch. Interpolating a turn
                // along a straight line would also change the finger separation.
                let halfway = [previous[0].midpoint(vector[0]), 0];
                self.contacts_at(&mut out, false, self.offset, halfway);
                (now, TransformMotion::MidpointSent)
            } else {
                self.contacts_at(&mut out, false, self.offset, vector);
                (now, TransformMotion::Sent)
            };
        self.state = State::Transforming {
            last,
            vector,
            motion,
        };
        out
    }

    fn start_drag(&mut self, now: Instant, [dx, dy]: [i32; 2], out: &mut Vec<u8>) {
        // VNC already recognized a scroll. libinput needs ~3.2 mm to
        // distinguish a drag from a tap. Darwin recognizes ~0.4 mm and
        // a larger jump can distort the fling velocity.
        let distance = match self.device {
            Device::Virtio => 160.0,
            Device::Usb { .. } => 10.0,
        };
        let length = f64::from(dx).hypot(f64::from(dy));
        let lead = [dx, dy].map(|v| (f64::from(v) * distance / length).round() as i32 * UNITS);
        let held = if let State::Holding { since } = self.state {
            // MayBegin and Begin sometimes arrive a few hundred microseconds
            // apart. Darwin can cancel a drag if the first two frames have
            // the same timestamp. Only split the lead after a full frame.
            if matches!(self.device, Device::Usb { .. }) && now >= since + USB_FRAME {
                self.offset = lead.map(|v| v / 2);
                self.contacts(out, false);
            }
            true
        } else {
            self.offset = lead.map(|v| -v);
            self.down(out);
            false
        };
        let usb = matches!(self.device, Device::Usb { .. }).then_some(UsbDrag {
            sent: self.offset,
            next: now + USB_FRAME,
            ending: false,
        });
        self.state = State::Dragging {
            last: now,
            frames: u8::from(!held || usb.is_some()),
            usb,
        };
        self.offset = if held { lead } else { [0, 0] };
    }

    fn drag(&mut self, now: Instant, delta: [i32; 2], ending: bool, out: &mut Vec<u8>) {
        let starting = !matches!(self.state, State::Dragging { .. });
        if starting {
            self.start_drag(now, delta, out);
        }
        let [dx, dy] = delta;
        self.offset[0] = self.offset[0]
            .saturating_add(dx)
            .clamp(-1150 * UNITS, 1150 * UNITS);
        self.offset[1] = self.offset[1]
            .saturating_add(dy)
            .clamp(-950 * UNITS, 950 * UNITS);

        let State::Dragging { last, frames, usb } = &mut self.state else {
            unreachable!()
        };
        let interval = now.saturating_duration_since(*last);
        *last = now;
        if let Some(drag) = usb {
            // Round the viewer interval to one or two frames. Splitting a
            // single pad unit would insert a stationary sample, which can
            // suppress gentle scrolling. Ignore sub-unit residue on lift.
            let distance = self
                .offset
                .iter()
                .zip(drag.sent)
                .map(|(target, sent)| (target / UNITS - sent / UNITS).abs())
                .max()
                .unwrap();
            if !ending && interval >= USB_FRAME * 3 / 2 && distance >= 2 {
                *frames = 2;
            } else if distance > 0 {
                *frames = (*frames).max(1);
            }
        } else if !starting || *frames == 0 {
            *frames = 0;
            self.contacts(out, false);
        }
    }

    pub(crate) fn report(&mut self, now: Instant, phase: ScrollPhase, report: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if matches!(self.state, State::Transforming { .. }) {
            if matches!(phase, ScrollPhase::Begin | ScrollPhase::Cancel) {
                self.lift(&mut out);
            } else {
                return out;
            }
        }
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
            ScrollPhase::Momentum => {
                // Some clients omit the finger-up before the first momentum sample.
                self.end_drag(&mut out);
                return out;
            }
            ScrollPhase::MomentumEnd => {
                // Marionette ends its momentum stream when the fingers return.
                // A retouch takes priority over any pending USB movement.
                if matches!(self.state, State::Dragging { .. } | State::Coasting) {
                    self.lift(&mut out);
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
            // Wheel deltas describe viewport motion. Fingers move with the
            // content, in the opposite direction. VMApple already inverts
            // the contact center when it encodes the USB sensor report.
            let delta = match self.device {
                Device::Virtio => [dx, dy].map(i32::saturating_neg),
                Device::Usb { .. } => [dx, dy],
            };
            self.drag(now, delta, phase == ScrollPhase::End, &mut out);
        }
        if phase == ScrollPhase::End {
            self.end_drag(&mut out);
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
    fn usb_uses_the_same_small_first_movement_with_and_without_a_hold() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -8)]);
        for held in [false, true] {
            let mut pad = Trackpad::usb();
            let first = if held {
                encode_report(&[])
            } else {
                delta.clone()
            };
            let mut reports = pad.report(now, ScrollPhase::Begin, &first);
            if held {
                reports.extend(pad.report(now, ScrollPhase::Begin, &delta));
            }
            assert!(pad.report(now, ScrollPhase::End, &[]).is_empty());
            reports.extend(pad.expire(now + USB_FRAME).unwrap());
            let lift = pad.expire(now + USB_FRAME * 2).unwrap();
            assert!(events(&lift).contains(&Event::key(BTN_TOUCH, false)));
            let ys: Vec<_> = iter_events(&reports)
                .filter(|ev| ev.code == ABS_MT_POSITION_Y)
                .map(|ev| ev.value)
                .collect();
            // Contact and motion in one packet never produce two frames
            // with the same timestamp.
            assert_eq!(ys.len(), 4);
            assert_eq!(ys[ys.len() - 2] - ys[0], 11);
            assert_eq!(ys[ys.len() - 1] - ys[1], 11);
            assert!(pad.usb_deadline().is_none());
        }
    }

    #[test]
    fn usb_starts_a_slow_drag_before_the_next_viewer_sample() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -8)]);
        for held in [false, true] {
            let mut pad = Trackpad::usb();
            if held {
                pad.report(now - USB_FRAME, ScrollPhase::Begin, &encode_report(&[]));
                assert_eq!(pad.usb_deadline(), Some(now - USB_FRAME + HOLD));
            }
            let first = pad.report(now, ScrollPhase::Begin, &delta);
            let deadline = now + USB_FRAME;
            assert_eq!(pad.usb_deadline(), Some(deadline));
            assert!(pad.expire(deadline - Duration::from_millis(1)).is_none());
            let next = pad.expire(deadline).unwrap();
            let y = |report: &[u8]| {
                iter_events(report)
                    .find(|e| e.code == ABS_MT_POSITION_Y)
                    .unwrap()
                    .value
            };
            assert!(y(&next) > y(&first));
            assert_eq!(y(&next), HOME[1] + if held { 11 } else { 1 });
            assert_eq!(pad.usb_deadline(), None);
            assert!(pad.expire(deadline + USB_FRAME).is_none());
            assert!(pad.expire(deadline + LOST_LIFT).is_some());
        }
    }

    #[test]
    fn usb_coalesces_early_updates_without_postponing_the_first_frame() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -8)]);
        let mut pad = Trackpad::usb();
        pad.report(now, ScrollPhase::Begin, &delta);
        assert!(
            pad.report(now + USB_FRAME / 2, ScrollPhase::Update, &delta)
                .is_empty()
        );
        assert_eq!(pad.usb_deadline(), Some(now + USB_FRAME));
        let update = pad.expire(now + USB_FRAME).unwrap();
        assert!(events(&update).contains(&Event::abs(ABS_MT_POSITION_Y, HOME[1] + 2)));
        assert_eq!(pad.usb_deadline(), None);
        let mut linux = Trackpad::default();
        linux.report(now, ScrollPhase::Begin, &delta);
        assert_eq!(linux.usb_deadline(), None);
    }

    #[test]
    fn usb_keeps_single_unit_motion_and_skips_stationary_frames_on_lift() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -8)]);
        let mut pad = Trackpad::usb();
        pad.report(now, ScrollPhase::Begin, &delta);
        pad.expire(now + USB_FRAME).unwrap();
        let last = now + 2 * USB_FRAME;
        pad.report(last, ScrollPhase::Update, &delta);
        let movement = pad.expire(last).unwrap();
        assert!(events(&movement).contains(&Event::abs(ABS_Y, HOME[1] + 2)));
        assert_eq!(pad.usb_deadline(), None);

        let residue = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -1)]);
        pad.report(last, ScrollPhase::End, &residue);
        let lift = pad.expire(last + USB_FRAME).unwrap();
        assert!(events(&lift).contains(&Event::key(BTN_TOUCH, false)));
        assert!(!events(&lift).iter().any(|ev| ev.code == ABS_Y));
    }

    #[test]
    fn usb_finishes_a_display_rate_flick_before_lifting_even_if_momentum_arrives() {
        let now = Instant::now();
        let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -80)]);
        let mut pad = Trackpad::usb();
        pad.report(now, ScrollPhase::Begin, &delta);
        pad.expire(now + USB_FRAME).unwrap();
        let last = now + 2 * USB_FRAME;
        pad.report(last, ScrollPhase::Update, &delta);
        assert_eq!(pad.usb_deadline(), Some(last));
        let midpoint = pad.expire(last).unwrap();
        assert!(events(&midpoint).contains(&Event::abs(ABS_Y, HOME[1] + 15)));
        assert!(pad.report(last, ScrollPhase::End, &[]).is_empty());
        assert!(pad.report(last, ScrollPhase::Momentum, &delta).is_empty());
        let end = pad.expire(last + USB_FRAME).unwrap();
        assert!(events(&end).contains(&Event::abs(ABS_Y, HOME[1] + 20)));
        assert!(!events(&end).contains(&Event::key(BTN_TOUCH, false)));
        let lift = pad.expire(last + 2 * USB_FRAME).unwrap();
        assert!(events(&lift).contains(&Event::key(BTN_TOUCH, false)));
        assert!(pad.usb_deadline().is_none());
        assert!(pad.expire(last + LOST_LIFT).is_none());
    }

    #[test]
    fn usb_cancel_and_retouch_clear_pending_frames() {
        for phase in [
            ScrollPhase::Cancel,
            ScrollPhase::MomentumEnd,
            ScrollPhase::Begin,
        ] {
            let now = Instant::now();
            let mut pad = Trackpad::usb();
            let delta = encode_report(&[Event::rel(REL_WHEEL_HI_RES, -8)]);
            pad.report(now, ScrollPhase::Begin, &delta);
            pad.report(now, ScrollPhase::Momentum, &delta);
            let report = events(&pad.report(now, phase, &[]));
            assert!(report.contains(&Event::key(BTN_TOUCH, false)));
            assert_eq!(
                report.contains(&Event::key(BTN_TOUCH, true)),
                phase != ScrollPhase::Cancel
            );
            let hold = (phase != ScrollPhase::Cancel).then_some(now + HOLD);
            assert_eq!(pad.usb_deadline(), hold);
            assert!(pad.expire(now + USB_FRAME).is_none());
            assert_eq!(pad.expire(now + HOLD).is_some(), hold.is_some());
            assert!(pad.usb_deadline().is_none());
        }
    }

    #[test]
    fn virtio_contacts_follow_natural_scroll_motion_and_keep_subpoint_travel() {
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
                        HOME[0] - 1 + (2 * slot as i32 - 1) * HALF_SPREAD
                    ),
                    Event::abs(ABS_MT_POSITION_Y, HOME[1] - 2),
                ]
            );
        }
        let end = events(&pad.report(now, ScrollPhase::End, &delta));
        assert!(end.contains(&Event::abs(ABS_MT_POSITION_Y, HOME[1] - 3)));
        assert_eq!(
            end.iter()
                .filter(|&&e| e == Event::abs(ABS_MT_TRACKING_ID, -1))
                .count(),
            2
        );
        assert!(pad.report(now, ScrollPhase::Momentum, &delta).is_empty());
    }

    #[test]
    fn virtio_drag_from_rest_moves_both_fingers_right_and_down() {
        let now = Instant::now();
        let mut pad = Trackpad::default();
        pad.report(now, ScrollPhase::Begin, &[]);
        // Positive Apple X and Y produce a left/up wheel report.
        let delta = encode_report(&[
            Event::rel(REL_HWHEEL_HI_RES, -8),
            Event::rel(REL_WHEEL_HI_RES, 8),
        ]);
        let motion = events(&pad.report(now, ScrollPhase::Begin, &delta));
        let (frames, _) = motion.as_chunks::<3>();
        for (slot, [_, x, y]) in frames[..2].iter().enumerate() {
            let start_x = HOME[0] + (2 * slot as i32 - 1) * HALF_SPREAD;
            assert!(x.value > start_x);
            assert!(y.value > HOME[1]);
        }
    }

    fn pinch(scale: f32) -> TrackpadTransform {
        TrackpadTransform {
            scale,
            rotation_degrees: 0.0,
        }
    }

    fn radius(report: &[u8]) -> i32 {
        let xs: Vec<_> = iter_events(report)
            .filter(|ev| ev.code == ABS_MT_POSITION_X)
            .map(|ev| ev.value)
            .collect();
        assert_eq!(xs.len(), 2);
        assert_eq!(xs[0] + xs[1], 2 * HOME[0]);
        xs[1] - HOME[0]
    }

    #[test]
    fn usb_pinch_splits_display_rate_motion_and_reaches_each_target() {
        let mut pad = Trackpad::usb();
        let mut now = Instant::now();
        pad.transform(now, pinch(1.1));
        now += USB_FRAME;
        let start = radius(&pad.transform(now, pinch(1.0)));
        assert!(pad.usb_deadline().is_none());

        now += 2 * USB_FRAME;
        let mid = radius(&pad.transform(now, pinch(2.0)));
        assert_eq!(pad.usb_deadline(), Some(now + USB_FRAME));
        assert!(pad.expire(now + USB_FRAME / 2).is_none());
        let end = radius(&pad.expire(now + USB_FRAME).unwrap());
        assert!(start < mid && mid < end);
        assert_eq!(mid, start.midpoint(end));
        assert!(pad.usb_deadline().is_none());

        now += 2 * USB_FRAME;
        assert_eq!(radius(&pad.transform(now, pinch(1.0))), mid);
        // Lift before the second frame flushes the endpoint exactly once.
        let up = pad.transform(now, TrackpadTransform::END);
        assert_eq!(radius(&up), start);
        assert!(events(&up).contains(&Event::key(BTN_TOUCH, false)));
        assert!(pad.expire(now + USB_FRAME).is_none());
    }

    #[test]
    fn usb_pinch_merges_a_simultaneous_turn_without_interpolating_rotation() {
        let mut pad = Trackpad::usb();
        let now = Instant::now();
        pad.transform(now, pinch(1.1));
        let next = now + 2 * USB_FRAME;
        pad.transform(next, pinch(1.5));
        let turn = TrackpadTransform {
            scale: 1.5,
            rotation_degrees: 90.0,
        };
        assert!(pad.transform(next, turn).is_empty());
        let turned = pad.expire(next + USB_FRAME).unwrap();
        assert_eq!(radius(&turned), 0);
        let straight = pad.transform(next + 2 * USB_FRAME, pinch(1.5));
        let r = radius(&straight);
        assert!(r > 0);
        assert!(events(&turned).contains(&Event::abs(ABS_MT_POSITION_Y, HOME[1] + r)));
        assert!(pad.usb_deadline().is_none());
    }

    #[test]
    fn usb_pinch_keeps_moving_past_double_size_and_through_a_reversal() {
        let mut pad = Trackpad::usb();
        let mut now = Instant::now();
        let mut sample = |scale| {
            now += Duration::from_millis(8);
            radius(&pad.transform(now, pinch(scale)))
        };
        sample(1.01);
        let sizes = [1.0, 2.0, 2.4, 2.64, 4.0].map(&mut sample);
        assert!(sizes.windows(2).all(|p| p[0] < p[1]));
        assert!(sizes[4] < HOME[1]); // also fits when rotated a quarter turn
        assert!((sizes[4] - 2 * sizes[1] + sizes[0]).abs() <= 1);
        assert_eq!(sample(2.64), sizes[3]);
        let sizes = [1.0, 0.5, 0.33, 0.25, 0.1].map(sample);
        assert!(sizes.windows(2).all(|p| p[0] > p[1]));
        assert!(sizes[4] > 0);
    }

    #[test]
    fn transforms_rotate_and_scale_about_a_fixed_center_without_restarting_the_pair() {
        let mut pad = Trackpad::default();
        let now = Instant::now();
        let update = |scale, rotation_degrees| TrackpadTransform {
            scale,
            rotation_degrees,
        };
        assert!(pad.transform(now, update(1.0, 0.0)).is_empty());
        let down = events(&pad.transform(now, update(1.1, 0.0)));
        assert!(down.contains(&Event::key(BTN_TOUCH, true)));
        assert!(pad.transform(now, update(1.1, 10.0)).is_empty());
        let next = now + Duration::from_millis(8);
        let motion = events(&pad.transform(next, update(1.5, 90.0)));
        assert_eq!(
            &motion[..6],
            &[
                Event::abs(ABS_MT_SLOT, 0),
                Event::abs(ABS_MT_POSITION_X, HOME[0]),
                Event::abs(ABS_MT_POSITION_Y, HOME[1] + 750),
                Event::abs(ABS_MT_SLOT, 1),
                Event::abs(ABS_MT_POSITION_X, HOME[0]),
                Event::abs(ABS_MT_POSITION_Y, HOME[1] - 750),
            ]
        );
        let up = events(&pad.transform(next, TrackpadTransform::END));
        assert!(up.contains(&Event::key(BTN_TOUCH, false)));
        assert!(pad.transform(next, TrackpadTransform::END).is_empty());
        pad.transform(next, update(0.9, 0.0));
        assert!(pad.expire(next + LOST_LIFT).is_some());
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
