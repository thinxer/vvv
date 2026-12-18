use anyhow::Result;
use apple_screen_sharing::input::{
    Gesture, InputSink, ScrollEvent, TouchReport,
    evdev::{BTN_EXTRA, BTN_SIDE, KEY_0, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_RIGHTSHIFT},
    keyboard::{KbAction, KeyboardEngine, MOD_SHIFT},
    pointer::{Axis, PointerEngine, PtrAction},
};
use std::sync::Arc;
use vvv_bridge_client::{
    ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
    BTN_TOUCH, InputSender, Screen, VirtioInput, VirtioInputEvent,
};

#[derive(Default)]
struct ShiftBridge {
    phys_left: bool,
    phys_right: bool,
    sent_left: bool,
    sent_right: bool,
}

impl ShiftBridge {
    fn apply(
        &mut self,
        actions: Vec<KbAction>,
        mut emit: impl FnMut(u32, bool) -> Result<()>,
    ) -> Result<()> {
        for action in actions {
            match action {
                KbAction::Key { code, down } => {
                    match code {
                        KEY_LEFTSHIFT => {
                            self.phys_left = down;
                            if self.sent_left != down {
                                self.sent_left = down;
                                emit(KEY_LEFTSHIFT, down)?;
                            }
                        }
                        KEY_RIGHTSHIFT => {
                            self.phys_right = down;
                            if self.sent_right != down {
                                self.sent_right = down;
                                emit(KEY_RIGHTSHIFT, down)?;
                            }
                        }
                        _ => emit(code, down)?,
                    }
                }
                KbAction::Modifiers { depressed, .. } => {
                    let want_shift = depressed & MOD_SHIFT != 0;
                    let sent_shift = self.sent_left || self.sent_right;
                    if want_shift && !sent_shift {
                        if self.phys_right && !self.phys_left {
                            self.sent_right = true;
                            emit(KEY_RIGHTSHIFT, true)?;
                        } else {
                            self.sent_left = true;
                            emit(KEY_LEFTSHIFT, true)?;
                        }
                    } else if !want_shift && sent_shift {
                        if self.sent_left {
                            self.sent_left = false;
                            emit(KEY_LEFTSHIFT, false)?;
                        }
                        if self.sent_right {
                            self.sent_right = false;
                            emit(KEY_RIGHTSHIFT, false)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn send_pointer_actions(
    tablet: &VirtioInput,
    wheel: &mut vvv_desktop::wheel::Wheel,
    actions: Vec<PtrAction>,
) -> Result<()> {
    let mut events = Vec::new();
    for action in actions {
        match action {
            PtrAction::Motion {
                x,
                y,
                width,
                height,
            } => {
                let abs = |pos: u32, extent: u32| {
                    (pos as i64 * 32767 / i64::from(extent.saturating_sub(1).max(1))) as i32
                };
                events.push(VirtioInputEvent::abs(ABS_X, abs(x, width)));
                events.push(VirtioInputEvent::abs(ABS_Y, abs(y, height)));
            }
            PtrAction::Button { code, pressed } => {
                events.push(VirtioInputEvent::key(code as u16, pressed));
            }
            PtrAction::AxisDiscrete { axis, value, .. } | PtrAction::Axis { axis, value } => {
                let units = (value * 8.0).round();
                let mut emit = |kind, code, val| {
                    events.push(VirtioInputEvent::new(kind, code, val));
                };
                match axis {
                    Axis::Vertical => wheel.report(0, -units as i32, &mut emit),
                    Axis::Horizontal => wheel.report(units as i32, 0, &mut emit),
                }
            }
        }
    }
    if events.is_empty() {
        return Ok(());
    }
    tablet.report_events(&events)
}

const MAGNIFY_STEP: f64 = 0.08;
const MT_SLOTS: usize = 11;

#[derive(Default)]
struct GestureState {
    magnify_accum: f64,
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
    fn update(&mut self, report: &TouchReport) -> Vec<VirtioInputEvent> {
        let mut active = Vec::with_capacity(5);
        for c in report.touching() {
            if !active.iter().any(|existing: &apple_screen_sharing::input::TouchContact| existing.id == c.id) {
                active.push(c);
            }
        }
        let mut events = Vec::new();

        // Reserve IDs for the entire report, including contacts retired below.
        // Five previous and five new contacts fit in the 11 crosvm tracking IDs.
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
                    let Some(tid) = (0..MT_SLOTS)
                        .map(|offset| (self.next_tracking_id + offset) % MT_SLOTS)
                        .find(|&id| !reserved_ids[id])
                    else {
                        continue;
                    };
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

pub struct GuestInput {
    screen: Arc<Screen>,
    bridge: InputSender,
    keys: Arc<VirtioInput>,
    keyboard: KeyboardEngine,
    shift: ShiftBridge,
    pointer: PointerEngine,
    pointer_extent: (u32, u32),
    held_buttons: u8,
    suppressed_buttons: u8,
    wheel: vvv_desktop::wheel::Wheel,
    tablet: Arc<VirtioInput>,
    touch: Arc<VirtioInput>,
    gesture: GestureState,
    touch_state: TouchState,
}

impl GuestInput {
    pub fn new(
        screen: Arc<Screen>,
        bridge: InputSender,
        keys: Arc<VirtioInput>,
        tablet: Arc<VirtioInput>,
        touch: Arc<VirtioInput>,
        w: u32,
        h: u32,
    ) -> Self {
        Self {
            screen,
            bridge,
            keys,
            tablet,
            touch,
            keyboard: KeyboardEngine::new(Default::default()),
            shift: ShiftBridge::default(),
            pointer: PointerEngine::new(
                apple_screen_sharing::input::PointerConfig {
                    momentum: true,
                    ..Default::default()
                },
                w,
                h,
            ),
            wheel: Default::default(),
            pointer_extent: (w, h),
            held_buttons: 0,
            suppressed_buttons: 0,
            gesture: GestureState::default(),
            touch_state: TouchState::default(),
        }
    }

    fn emit_wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let mut events = Vec::new();
        self.wheel.report(dx, dy, |kind, code, val| {
            events.push(VirtioInputEvent::new(kind, code, val));
        });
        if events.is_empty() {
            return Ok(());
        }
        self.tablet.report_events(&events)
    }

    fn emit_zoom_step(&mut self, zoom_in: bool) -> Result<()> {
        self.keys.key(KEY_LEFTCTRL, true)?;
        let res = self.emit_wheel(0, if zoom_in { 120 } else { -120 });
        let up = self.keys.key(KEY_LEFTCTRL, false);
        res.and(up)
    }
}

impl InputSink for GuestInput {
    fn key(&mut self, down: bool, sym: u32, code: Option<u16>) -> Result<()> {
        let actions = self.keyboard.key(down, sym, code);
        self.shift.apply(actions, |c, d| self.keys.key(c, d))
    }

    fn pointer(&mut self, mut x: i32, mut y: i32, mut buttons: u8) -> Result<()> {
        if self.screen.has_viewer_canvas() {
            let Some(view) = self.screen.viewport() else {
                return Ok(());
            };
            let extent = (u32::from(view.guest.0), u32::from(view.guest.1));
            if self.pointer_extent != extent {
                self.set_extent(extent.0, extent.1);
            }
            self.suppressed_buttons &= buttons;
            let outside = !view.contains((x, y));
            if outside {
                self.suppressed_buttons |= buttons & !self.held_buttons;
                if self.held_buttons == 0 {
                    return Ok(());
                }
            }
            buttons &= !self.suppressed_buttons;
            self.held_buttons = buttons & 7;
            (x, y) = view.to_guest((x, y));
        }
        self.screen.set_pointer_local((x, y), &self.bridge);
        send_pointer_actions(
            &self.tablet,
            &mut self.wheel,
            self.pointer.pointer(x, y, buttons),
        )
    }

    fn scroll(&mut self, event: &ScrollEvent) -> Result<()> {
        send_pointer_actions(&self.tablet, &mut self.wheel, self.pointer.scroll(event))
    }

    fn set_extent(&mut self, w: u32, h: u32) {
        self.pointer_extent = (w, h);
        self.pointer.set_extent(w, h);
    }

    fn gesture(&mut self, ev: &Gesture) -> Result<()> {
        match *ev {
            Gesture::GestureScroll {
                dx, dy, natural, ..
            } => {
                let sign = if natural { 1.0 } else { -1.0 };
                let x_units = (dx * 8.0 * sign).round() as i32;
                let y_units = (dy * 8.0 * sign).round() as i32;
                self.emit_wheel(x_units, y_units)
            }
            Gesture::Magnify {
                magnification,
                phase,
                ..
            } => {
                if phase == 1 || phase == 4 || phase == 8 {
                    self.gesture.magnify_accum = 0.0;
                }
                self.gesture.magnify_accum += magnification;
                while self.gesture.magnify_accum >= MAGNIFY_STEP {
                    self.gesture.magnify_accum -= MAGNIFY_STEP;
                    self.emit_zoom_step(true)?;
                }
                while self.gesture.magnify_accum <= -MAGNIFY_STEP {
                    self.gesture.magnify_accum += MAGNIFY_STEP;
                    self.emit_zoom_step(false)?;
                }
                if phase == 4 || phase == 8 {
                    self.gesture.magnify_accum = 0.0;
                }
                Ok(())
            }
            Gesture::SmartZoom { .. } => {
                self.keys.key(KEY_LEFTCTRL, true)?;
                let r1 = self.keys.key(KEY_0, true);
                let r2 = self.keys.key(KEY_0, false);
                let r3 = self.keys.key(KEY_LEFTCTRL, false);
                r1.and(r2).and(r3)
            }
            Gesture::Swipe {
                motion,
                swipe_mask,
                progress,
                ..
            } => {
                // Emit browser back/forward on completed swipe gesture.
                if motion != 2 && swipe_mask == 4 && progress.abs() >= 0.5 {
                    let btn = if progress > 0.0 { BTN_SIDE } else { BTN_EXTRA } as u16;
                    self.tablet.report_events(&[
                        VirtioInputEvent::key(btn, true),
                        VirtioInputEvent::key(btn, false),
                    ])?;
                }
                Ok(())
            }
            Gesture::Begin { .. } | Gesture::End { .. } => {
                self.gesture.magnify_accum = 0.0;
                Ok(())
            }
            Gesture::Rotate { .. } | Gesture::Lookup { .. } | Gesture::LegacyScroll => Ok(()),
        }
    }

    fn touch(&mut self, report: &TouchReport) -> Result<()> {
        let mut mapped = *report;
        if self.screen.has_viewer_canvas() {
            let Some(view) = self.screen.viewport() else {
                return Ok(());
            };
            for contact in &mut mapped.slots {
                match view.touch(contact.x, contact.y) {
                    Some((x, y)) => (contact.x, contact.y) = (x, y),
                    None => contact.touching = false,
                }
            }
        }
        let events = self.touch_state.update(&mapped);
        if events.is_empty() {
            return Ok(());
        }
        self.touch.report_events(&events)
    }

    fn release_all(&mut self) -> Result<()> {
        self.held_buttons = 0;
        self.suppressed_buttons = 0;
        self.wheel = Default::default();
        self.gesture.magnify_accum = 0.0;
        let touch_release = self.touch_state.release_all();
        if !touch_release.is_empty() {
            let _ = self.touch.report_events(&touch_release);
        }
        let actions = self.keyboard.release_all();
        self.shift.apply(actions, |c, d| self.keys.key(c, d))?;
        send_pointer_actions(&self.tablet, &mut self.wheel, self.pointer.release_all())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apple_screen_sharing::input::evdev::{KEY_2, KEY_A};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use vvv_bridge_client::InputDevice;

    #[test]
    fn shifted_keysym_synthesizes_left_shift() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, u32::from('@'), None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            sent,
            vec![
                (KEY_LEFTSHIFT, true),
                (KEY_2, true),
                (KEY_LEFTSHIFT, false),
            ]
        );
    }

    #[test]
    fn unshifted_keysym_with_right_shift_held_temporarily_releases_and_restores() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, 0xffe2, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        sent.clear();
        shift
            .apply(kb.key(true, u32::from('a'), None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            sent,
            vec![
                (KEY_RIGHTSHIFT, false),
                (KEY_A, true),
                (KEY_RIGHTSHIFT, true),
            ]
        );
    }

    #[test]
    fn unmapped_non_ascii_keysyms_are_ignored() {
        let mut kb = KeyboardEngine::new(Default::default());
        let mut shift = ShiftBridge::default();
        let mut sent = Vec::new();
        shift
            .apply(kb.key(true, 0x00e9, None), |c, d| {
                sent.push((c, d));
                Ok(())
            })
            .unwrap();
        assert!(sent.is_empty(), "expected unmapped keysym ignored, got {sent:?}");
    }

    #[test]
    fn one_point_trackpad_motion_reaches_the_tablet_without_a_detent() -> Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
        let sender = InputSender::new();
        sender.attach(tx);
        let tablet = VirtioInput::new(sender, InputDevice::Tablet);
        let mut pointer = PointerEngine::new(Default::default(), 800, 600);
        let actions = pointer.scroll(&ScrollEvent {
            flags: 2,
            point_x: 1,
            point_y: 1,
            ..Default::default()
        });
        send_pointer_actions(&tablet, &mut Default::default(), actions)?;
        let (tag, flags, report, fd) =
            vvv_bridge_proto::protocol::read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, vvv_bridge_proto::protocol::TAG_INPUT);
        assert_eq!(flags, InputDevice::Tablet as u8);
        assert!(fd.is_none());
        assert_eq!(report.len(), 24);
        assert_eq!(&report[..8], &[2, 0, 11, 0, 8, 0, 0, 0]);
        assert_eq!(&report[8..16], &[2, 0, 12, 0, 248, 255, 255, 255]);
        assert_eq!(&report[16..], &[0; 8]);
        Ok(())
    }

    fn make_report(contacts: &[(u8, bool, u16, u16)]) -> TouchReport {
        let mut slots = [apple_screen_sharing::input::TouchContact::default(); 5];
        for (i, &(id, touching, x, y)) in contacts.iter().enumerate() {
            slots[i] = apple_screen_sharing::input::TouchContact {
                id,
                resting: false,
                touching,
                in_range: touching,
                x,
                y,
            };
        }
        TouchReport {
            display: 1,
            count: contacts.len() as u8,
            max_contacts: 5,
            slots,
        }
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
