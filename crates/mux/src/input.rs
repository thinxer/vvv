//! The adapters translate keys to evdev positions before viewer-seat arbitration.
//! An Esc tap completes on release. Normal shortcuts are forwarded immediately.
use crate::{
    Guest,
    grid::{Grid, PAGE},
};
use std::{
    collections::BTreeSet,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};
use vvv_bridge_client::TouchContact;
use vvv_desktop::DisplayLayout;

const ESC: u16 = 1;
const TAB: u16 = 15;
const TAP: Duration = Duration::from_millis(350);
const HOLD: Duration = Duration::from_millis(800);
// Contacts span the viewer's full 16-bit coordinate range on both protocols.
const DRIFT: u16 = u16::MAX / 100;

#[derive(Default)]
struct Taps {
    held: BTreeSet<u16>,
    candidate: Option<Instant>,
    last: Option<Instant>,
    taps: u8,
}

impl Taps {
    fn interrupt(&mut self) {
        self.taps = 0;
        self.candidate = None;
    }

    fn key(&mut self, code: u16, down: bool, now: Instant) -> bool {
        if down {
            if !self.held.insert(code) {
                return false;
            }
            if code == ESC && self.held.len() == 1 {
                if self.last.is_none_or(|prev| now.duration_since(prev) > TAP) {
                    self.taps = 0
                }
                self.candidate = Some(now);
            } else {
                self.interrupt();
            }
        } else if self.held.remove(&code)
            && let Some(start) = self.candidate.take()
        {
            if now.duration_since(start) > TAP {
                self.interrupt();
                return false;
            }
            self.last = Some(now);
            self.taps += 1;
            if self.taps == 3 {
                self.interrupt();
                return true;
            }
        }
        false
    }
}

/// Apple sends snapshots. RDPEI can also supply a final contact position
/// or explicitly cancel a touch, which must never open a tile.
#[derive(Clone, Copy)]
pub enum TouchUpdate {
    Snapshot,
    Lift(TouchContact),
    Cancel,
}

/// Follow each finger from touchdown. A swipe that pauses or reverses
/// direction must not turn into a hold. Contact order can change per report.
#[derive(Default)]
struct Hold {
    origins: Vec<TouchContact>,
    deadline: Option<Instant>,
}

impl Hold {
    fn track(mut self, contacts: impl Iterator<Item = TouchContact>, now: Instant) -> Option<Self> {
        let mut count = 0;
        for c in contacts {
            count += 1;
            if let Some(start) = self.origins.iter().find(|start| start.id == c.id) {
                if start.x.abs_diff(c.x) > DRIFT || start.y.abs_diff(c.y) > DRIFT {
                    return None;
                }
            } else {
                self.origins.push(c);
            }
        }
        // Apple reports a lift by omitting a contact from its next snapshot.
        if count != self.origins.len() {
            return None;
        }
        if count >= 3 && self.deadline.is_none() {
            self.deadline = Some(now + HOLD);
            tracing::debug!(count, "mux touch hold started");
        }
        Some(self)
    }
}

/// Keep the identity of the press across discovery updates and page changes.
#[derive(PartialEq)]
enum Pick {
    Open(Guest),
    Disconnect,
}

#[derive(Default)]
enum Touch {
    #[default]
    Idle,
    Grid {
        pick: Pick,
        contact: TouchContact,
    },
    // None keeps forwarding a disqualified gesture until all fingers lift.
    Guest(Option<Hold>),
    // Never pass part of a touch sequence to a different desktop.
    IgnoreUntilLift,
}

#[derive(Default)]
pub(crate) struct State {
    pub stop: bool,
    pub dirty: bool,
    pub guests: Vec<Guest>,
    pub grid: Grid,
    pub focus: usize,
    pub previous: Option<Guest>,
    pub target: Option<Guest>,
    pub active: bool,
    pub transitioning: bool,
    pub layout: Option<DisplayLayout>,
    pub painted: Option<(u16, u16)>,
    taps: Taps,
    consumed: BTreeSet<u16>,
    click: Option<Pick>,
    button: bool,
    touch: Touch,
}

impl State {
    pub fn hold_deadline(&self) -> Option<Instant> {
        match &self.touch {
            Touch::Guest(Some(hold)) => hold.deadline,
            _ => None,
        }
    }

    fn reset_inputs(&mut self) {
        self.click = None;
        self.button = false;
        self.grid.disconnect_focused = false;
        self.grid.disconnect_hovered = false;
        self.taps = Taps::default();
        self.consumed.clear();
    }

    pub fn reset_after_guest(&mut self) {
        self.reset_inputs();
        if !matches!(self.touch, Touch::Idle) {
            self.touch = Touch::IgnoreUntilLift;
        }
    }

    fn picking(&self) -> bool {
        !self.stop && !self.transitioning && self.target.is_none()
    }

    fn pick_at(&self, x: i32, y: i32) -> Option<Pick> {
        if self.grid.hits_disconnect(x, y) {
            return Some(Pick::Disconnect);
        }
        self.grid
            .hit(x, y)
            .map(|i| Pick::Open(self.guests[i].clone()))
    }

    fn touch_pick(&self, contact: TouchContact) -> Option<Pick> {
        let (x, y) = contact.pixel(self.grid.size);
        self.pick_at(x, y)
    }

    fn choose(&mut self, pick: Pick) {
        match pick {
            Pick::Open(guest) => self.target = Some(guest),
            Pick::Disconnect => self.stop = true,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.layout.map_or((1280, 720), |l| l.backing)
    }

    pub fn update(&mut self, guests: Vec<Guest>) {
        let selected = self.guests.get(self.focus).or(self.previous.as_ref());
        self.focus = selected
            .and_then(|g| guests.iter().position(|x| x == g))
            .unwrap_or(0);
        self.guests = guests;
        self.reflow();
    }

    pub fn reflow(&mut self) {
        let mut grid = Grid::new(self.size(), self.guests.len(), self.focus);
        grid.disconnect_focused = self.grid.disconnect_focused;
        grid.disconnect_hovered = self.grid.disconnect_hovered;
        self.grid = grid;
    }

    fn navigate(&mut self, key: u16) {
        let last = self.guests.len().saturating_sub(1);
        let cols = self.grid.cols;
        match key {
            TAB => {
                self.grid.disconnect_focused = !self.grid.disconnect_focused;
                return;
            }
            ESC => {}
            105 => self.focus = self.focus.saturating_sub(1),
            106 => self.focus = (self.focus + 1).min(last),
            103 => self.focus = self.focus.saturating_sub(cols),
            108 => self.focus = (self.focus + cols).min(last),
            104 => self.focus = self.focus.saturating_sub(PAGE),
            109 => self.focus = (self.focus + PAGE).min(last),
            28 | 96 if self.grid.disconnect_focused => self.choose(Pick::Disconnect),
            28 | 96 => self.target = self.guests.get(self.focus).cloned(),
            2..=10 => {
                self.target = self
                    .guests
                    .get(self.grid.first + usize::from(key - 2))
                    .cloned()
            }
            _ => return,
        }
        self.grid.disconnect_focused = false;
        self.reflow();
    }
}

#[derive(Default)]
pub struct Controls {
    pub(crate) state: Mutex<State>,
    pub(crate) wake: Condvar,
}

impl Controls {
    fn notify(&self, s: &mut State) {
        s.dirty = true;
        self.wake.notify_all();
    }

    pub fn in_grid(&self) -> bool {
        !self.state.lock().unwrap().active
    }

    /// Only an attached guest can be resumed. The grid's highlighted guest
    /// (including the last one the viewer left) is not a selection.
    pub fn current_guest(&self) -> Option<Guest> {
        let s = self.state.lock().unwrap();
        if s.active && !s.stop {
            s.target.clone()
        } else {
            None
        }
    }

    /// Seed a returning viewer's first selection. The worker revalidates the
    /// full guest identity and falls back to the picker if attachment fails.
    pub fn resume(&self, guest: Guest) {
        let mut s = self.state.lock().unwrap();
        if s.picking() && s.previous.is_none() {
            s.target = Some(guest);
            self.notify(&mut s);
        }
    }

    /// The protocol owner still holds the desktop when processing input.
    /// Stopping the picker here requests a clean close of this connection only.
    pub fn disconnect_requested(&self) -> bool {
        self.state.lock().unwrap().stop
    }

    fn return_to_grid(&self, s: &mut State) {
        s.active = false;
        s.transitioning = true;
        s.target = None;
        self.notify(s);
    }

    /// Returns true if the event belongs to the mux. Swallow the release and
    /// auto-repeat of a picker key even when the guest has already appeared.
    pub fn key(&self, code: u16, down: bool) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.consumed.contains(&code) {
            if !down {
                s.consumed.remove(&code);
            }
            return true;
        }
        if s.active {
            if s.taps.key(code, down, Instant::now()) {
                self.return_to_grid(&mut s);
                return true;
            }
            return false;
        }
        if down {
            s.consumed.insert(code);
            if s.picking() {
                s.navigate(code);
                self.notify(&mut s);
            }
        }
        true
    }

    /// The left button selects on release over the same control. There
    /// is deliberately no pointer gesture to leave an attached guest.
    pub fn pointer(&self, x: i32, y: i32, left: Option<bool>) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.active {
            if left == Some(true) {
                s.taps.interrupt()
            }
            return false;
        }
        if !s.picking() {
            return true;
        }
        let hover = s.grid.hits_disconnect(x, y);
        if !hover && s.click == Some(Pick::Disconnect) {
            s.click = None;
        }
        if hover != s.grid.disconnect_hovered {
            s.grid.disconnect_hovered = hover;
            self.notify(&mut s);
        }
        if let Some(index) = s.grid.hit(x, y)
            && (index != s.focus || s.grid.disconnect_focused)
        {
            s.grid.disconnect_focused = false;
            s.focus = index;
            self.notify(&mut s);
        }
        if let Some(down) = left
            && down != s.button
        {
            s.button = down;
            let hit = s.pick_at(x, y);
            if down {
                s.click = hit;
            } else if let Some(pick) = s.click.take()
                && hit.as_ref() == Some(&pick)
            {
                s.choose(pick);
                self.notify(&mut s);
            }
        }
        true
    }

    /// Consume a single-finger tap on a live grid. Forward guest contacts
    /// immediately while watching for a stationary hold in parallel.
    pub fn touch(
        &self,
        contacts: impl IntoIterator<Item = TouchContact>,
        update: TouchUpdate,
    ) -> bool {
        let mut s = self.state.lock().unwrap();
        let mut iter = contacts.into_iter();
        let first = iter.next();
        let now = Instant::now();
        // A lift can race the viewer worker waking up at the deadline.
        if s.active && s.hold_deadline().is_some_and(|d| d <= now) {
            self.return_to_grid(&mut s);
        }
        let previous = std::mem::take(&mut s.touch);
        if s.active {
            let hold = match previous {
                Touch::Idle => Some(Hold::default()),
                Touch::Guest(hold) => hold,
                _ => {
                    if first.is_some() {
                        s.touch = Touch::IgnoreUntilLift;
                    }
                    return true;
                }
            };
            if let Some(c) = first {
                let next = hold
                    .filter(|_| matches!(update, TouchUpdate::Snapshot))
                    .and_then(|h| h.track(std::iter::once(c).chain(iter), now));
                s.touch = Touch::Guest(next);
                s.taps.interrupt();
            }
            return false;
        }
        let picking = s.picking() && !matches!(update, TouchUpdate::Cancel);
        if matches!(
            previous,
            Touch::Grid {
                pick: Pick::Disconnect,
                ..
            }
        ) {
            s.grid.disconnect_hovered = false;
            self.notify(&mut s);
        }
        if let Some(c) = first {
            s.touch = Touch::IgnoreUntilLift;
            if picking
                && iter.next().is_none()
                && let Some(pick) = s.touch_pick(c)
            {
                match previous {
                    Touch::Idle => {
                        s.grid.disconnect_focused = false;
                        let (x, y) = c.pixel(s.grid.size);
                        if let Some(i) = s.grid.hit(x, y) {
                            s.focus = i;
                        }
                        self.notify(&mut s);
                    }
                    Touch::Grid {
                        pick: original,
                        contact,
                    } if original == pick && contact.id == c.id => {}
                    _ => return true,
                }
                s.grid.disconnect_hovered = pick == Pick::Disconnect;
                s.touch = Touch::Grid { pick, contact: c };
            }
        } else if picking && let Touch::Grid { pick, contact } = previous {
            let end = match update {
                TouchUpdate::Lift(end) => end,
                _ => contact,
            };
            if end.id == contact.id && s.touch_pick(end).as_ref() == Some(&pick) {
                s.choose(pick);
                self.notify(&mut s);
            }
        }
        true
    }

    pub fn interrupt(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        s.taps.interrupt();
        !s.active
    }

    pub fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        s.reset_inputs();
        s.touch = Touch::Idle;
        self.notify(&mut s);
    }

    /// Keep the preferred canvas while the guest is detached. The Apple
    /// display reply must describe a frame that's already available.
    pub fn layout(&self, layout: DisplayLayout) -> Option<DisplayLayout> {
        let mut s = self.state.lock().unwrap();
        if !s.active && s.size() != layout.backing {
            s.click = None;
            s.grid.disconnect_hovered = false;
            if !matches!(s.touch, Touch::Idle) {
                s.touch = Touch::IgnoreUntilLift;
            }
        }
        s.layout = Some(layout);
        if s.active {
            return Some(layout.with_refresh_hz(layout.refresh_hz.min(s.target.as_ref()?.max_fps)));
        }
        self.notify(&mut s);
        if s.target.is_none() {
            let _wait = self
                .wake
                .wait_timeout_while(s, Duration::from_secs(2), |s| {
                    !s.stop && s.target.is_none() && s.painted != Some(layout.backing)
                })
                .unwrap();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> (Controls, TouchContact, TouchContact) {
        let controls = Controls::default();
        let mut state = controls.state.lock().unwrap();
        state.update(
            ["one", "two"]
                .map(|name| Guest {
                    name: name.to_owned(),
                    socket: Default::default(),
                    shm: true,
                    max_fps: 60,
                    supervisor_pid: 1,
                })
                .into(),
        );
        let contact = |index: usize| {
            let r = state.grid.cards[index];
            TouchContact::from_pixel(
                5,
                (r.x + r.width / 2) as i32,
                (r.y + r.height / 2) as i32,
                state.grid.size,
            )
        };
        let (a, b) = (contact(0), contact(1));
        drop(state);
        (controls, a, b)
    }

    #[test]
    fn disconnect_requires_an_explicit_key_choice_even_without_guests() {
        let c = Controls::default();
        c.state.lock().unwrap().update(vec![]);
        for code in [28, TAB, TAB, 28, TAB, ESC, 28, TAB] {
            c.key(code, true);
            c.key(code, true); // repeat
            c.key(code, false);
            assert!(!c.disconnect_requested());
        }
        c.state.lock().unwrap().update(vec![]);
        c.key(96, true);
        assert!(c.disconnect_requested());

        let (c, _, _) = grid();
        for code in [TAB, 106, 28] {
            c.key(code, true);
            c.key(code, false);
        }
        assert_eq!(c.state.lock().unwrap().target.as_ref().unwrap().name, "two");
        assert!(!c.disconnect_requested());
    }

    #[test]
    fn disconnect_click_requires_matching_press_and_release() {
        let (c, a, _) = grid();
        let r = c.state.lock().unwrap().grid.disconnect_rect();
        let (x, y) = ((r.x + r.width / 2) as i32, (r.y + r.height / 2) as i32);
        let (gx, gy) = a.pixel(c.state.lock().unwrap().grid.size);
        c.pointer(x, y, None);
        assert!(!c.state.lock().unwrap().grid.disconnect_focused);
        c.pointer(gx, gy, Some(true));
        c.pointer(x, y, Some(false));
        c.pointer(x, y, Some(true));
        c.pointer(gx, gy, None);
        c.pointer(x, y, Some(false));
        assert!(!c.disconnect_requested());
        c.pointer(x, y, Some(true));
        assert!(!c.disconnect_requested());
        c.pointer(x, y, Some(false));
        c.key(28, true);
        assert!(c.disconnect_requested());
        assert!(c.state.lock().unwrap().target.is_none());
    }

    #[test]
    fn disconnect_tap_rejects_drag_cancel_and_multiple_fingers() {
        let button = TouchContact::from_pixel(5, 1160, 45, (1280, 720));
        for lift in [TouchUpdate::Snapshot, TouchUpdate::Lift(button)] {
            let (c, a, _) = grid();
            let other = TouchContact { id: 6, ..button };
            c.touch([button], TouchUpdate::Snapshot);
            c.touch([], TouchUpdate::Cancel);
            c.touch([button], TouchUpdate::Snapshot);
            c.touch([], TouchUpdate::Lift(a));
            c.touch([button], TouchUpdate::Snapshot);
            c.touch([button, other], TouchUpdate::Snapshot);
            c.touch([button], TouchUpdate::Snapshot);
            c.touch([], lift);
            assert!(!c.disconnect_requested());
            c.touch([button], TouchUpdate::Snapshot);
            assert!(!c.disconnect_requested());
            c.touch([], lift);
            assert!(c.disconnect_requested());
        }
    }

    #[test]
    fn a_tap_selects_once_on_lift_and_only_on_the_original_guest() {
        let (c, a, b) = grid();
        let second = TouchContact { id: 9, ..b };
        for sequence in [
            vec![vec![a], vec![b]],
            vec![vec![a, second], vec![a]],
            vec![vec![a], vec![TouchContact { id: 8, ..a }]],
        ] {
            for frame in sequence {
                assert!(c.touch(frame, TouchUpdate::Snapshot));
            }
            assert!(c.touch([], TouchUpdate::Snapshot));
            assert!(c.state.lock().unwrap().target.is_none());
        }
        assert!(c.touch([a], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Lift(b)));
        assert!(c.state.lock().unwrap().target.is_none());
        assert!(c.touch([b], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Cancel));
        assert!(c.state.lock().unwrap().target.is_none());
        assert!(c.touch([a], TouchUpdate::Snapshot));
        c.state.lock().unwrap().guests[0].supervisor_pid += 1;
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert!(c.state.lock().unwrap().target.is_none());
        assert!(c.touch([b], TouchUpdate::Snapshot));
        assert!(c.state.lock().unwrap().target.is_none());
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert_eq!(c.state.lock().unwrap().target.as_ref().unwrap().name, "two");
    }

    #[test]
    fn touch_sequences_never_cross_the_zoom_or_reopen_a_guest() {
        let (c, a, b) = grid();
        c.state.lock().unwrap().transitioning = true;
        assert!(c.touch([a], TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            s.transitioning = false;
            s.active = true;
        }
        assert!(c.touch([b], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Snapshot));
        let two = [a, TouchContact { id: 6, ..b }];
        assert!(!c.touch(two, TouchUpdate::Snapshot));
        assert!(!c.touch([a], TouchUpdate::Snapshot));
        assert!(!c.touch([], TouchUpdate::Snapshot));
        assert!(!c.touch(two, TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            s.active = false;
            s.reset_after_guest();
        }
        assert!(c.touch([a], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert!(c.state.lock().unwrap().target.is_none());
    }

    #[test]
    fn hold_starts_at_the_third_finger_and_tolerates_jitter_and_reordering() {
        let now = Instant::now();
        let [a, b, c, d] = [1, 2, 3, 4].map(|id| TouchContact { id, x: 0, y: 0 });
        let hold = Hold::default().track([a, b].into_iter(), now).unwrap();
        assert_eq!(hold.deadline, None);
        let third = now + Duration::from_millis(100);
        let hold = hold.track([c, b, a].into_iter(), third).unwrap();
        assert_eq!(hold.deadline, Some(third + HOLD));
        let drift = TouchContact { x: DRIFT, ..a };
        let hold = hold
            .track(
                [b, drift, d, c].into_iter(),
                third + Duration::from_millis(200),
            )
            .unwrap();
        assert_eq!(hold.deadline, Some(third + HOLD));
        let moved = TouchContact { x: DRIFT + 1, ..a };
        assert!(
            hold.track(
                [b, moved, d, c].into_iter(),
                third + Duration::from_millis(200)
            )
            .is_none()
        );
    }

    #[test]
    fn interrupted_holds_forward_until_all_fingers_lift() {
        let (controls, a, _) = grid();
        controls.state.lock().unwrap().active = true;
        let [b, c, d] = [6, 7, 8].map(|id| TouchContact { id, ..a });
        let moved = TouchContact {
            y: a.y + DRIFT + 1,
            ..a
        };
        for (frame, update) in [
            (vec![a, b], TouchUpdate::Snapshot),
            (vec![a, b, d], TouchUpdate::Snapshot),
            (vec![moved, b, c], TouchUpdate::Snapshot),
            (vec![a, b], TouchUpdate::Lift(c)),
            (vec![a, b, c], TouchUpdate::Cancel),
        ] {
            assert!(!controls.touch([a, b, c], TouchUpdate::Snapshot));
            assert!(controls.state.lock().unwrap().hold_deadline().is_some());
            assert!(!controls.touch(frame, update));
            assert!(!controls.touch([a, b, c], TouchUpdate::Snapshot));
            assert!(controls.state.lock().unwrap().hold_deadline().is_none());
            assert!(!controls.touch([], TouchUpdate::Snapshot));
        }
        assert!(!controls.in_grid());
    }

    #[test]
    fn only_three_clean_esc_taps_count() {
        let mut t = Taps::default();
        let now = Instant::now();
        for tap in 1..=3 {
            assert!(!t.key(ESC, true, now));
            assert!(!t.key(ESC, true, now)); // auto-repeat
            assert_eq!(t.key(ESC, false, now), tap == 3);
            assert!(!t.key(ESC, false, now));
        }
        for (code, down) in [
            (ESC, true),
            (ESC, false),
            (29, true), // Ctrl+Esc interrupts the sequence
            (ESC, true),
            (ESC, false),
            (29, false),
            (ESC, true),
            (ESC, false),
            (ESC, true),
            (ESC, false),
        ] {
            assert!(!t.key(code, down, now));
        }
        let later = now + Duration::from_secs(1);
        assert!(!t.key(ESC, true, later));
        assert!(!t.key(ESC, false, later));
        assert!(!t.key(ESC, true, later));
        assert!(!t.key(ESC, false, later + Duration::from_secs(1)));
    }

    #[test]
    fn ctrl_is_always_forwarded_and_esc_switches_on_third_release() {
        let controls = Controls::default();
        controls.state.lock().unwrap().active = true;
        for key in [29, 97, 29, ESC, ESC] {
            assert!(!controls.key(key, true));
            assert!(!controls.key(key, false));
        }
        assert!(!controls.key(ESC, true));
        assert!(!controls.in_grid());
        assert!(controls.key(ESC, false));
        assert!(controls.in_grid());
    }
}
