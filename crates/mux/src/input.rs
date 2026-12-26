//! The adapters translate keys to evdev positions before viewer-seat arbitration.
//! An Esc tap completes on release. Normal shortcuts are forwarded immediately.
use crate::{
    Guest,
    grid::{Grid, Hints, PAGE, Target},
};
use std::{
    collections::BTreeSet,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};
use vvv_bridge_client::TouchContact;
use vvv_desktop::DisplayLayout;

mod trackpad;
pub use trackpad::{TrackpadMotion, TrackpadPhase};

const ESC: u16 = 1;
const SPACE: u16 = 57;
const TAB: u16 = 15;
const TAP: Duration = Duration::from_millis(350);
const PREVIEW: Duration = Duration::from_millis(450);
const PROGRESS_START: Duration = Duration::from_millis(150);
const HOLD: Duration = Duration::from_millis(800);
// Relative change in the distance between the two fingers.
const PINCH_OUT: f64 = 0.25;
const PINCH_IN: f64 = -0.20;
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

/// The requested view becomes interactive only after its first paint.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum View {
    #[default]
    Grid,
    Observe(Guest),
    Open(Guest),
}

/// Keep the identity of the press across discovery updates and page changes.
#[derive(Clone, PartialEq)]
enum Pick {
    Card(usize, Guest),
    Control(Target),
}

impl Pick {
    fn target(&self) -> Target {
        match self {
            Self::Card(i, _) => Target::Card(*i),
            Self::Control(target) => *target,
        }
    }
}

struct Tap {
    pick: Pick,
    start: TouchContact,
    since: Instant,
}

impl Tap {
    fn matches(&self, state: &State, c: TouchContact) -> bool {
        let (x, y) = self.start.pixel(state.size());
        let (ex, ey) = c.pixel(state.size());
        let (w, h) = state.size();
        let slop = (i32::from(w.min(h)) / 60).clamp(8, 32);
        c.id == self.start.id
            && (ex - x).abs() <= slop
            && (ey - y).abs() <= slop
            && state.touch_pick(c).as_ref() == Some(&self.pick)
    }
}

struct Swipe {
    start: TouchContact,
    last: TouchContact,
}

impl Swipe {
    fn start(s: &State, start: TouchContact) -> Option<Self> {
        if s.grid.size != s.size() {
            return None;
        }
        let (x, y) = start.pixel(s.size());
        let enabled = match s.view {
            View::Grid => s.guests.len() > PAGE && !s.grid.hits_disconnect(x, y),
            View::Observe(_) => s.grid.in_preview(x, y),
            View::Open(_) => false,
        };
        enabled.then_some(Self { start, last: start })
    }

    fn action(&self, end: TouchContact, size: (u16, u16)) -> Option<Target> {
        if end.id != self.start.id {
            return None;
        }
        let (x, y) = self.start.pixel(size);
        let (ex, ey) = end.pixel(size);
        let threshold = (size.0 / 8).clamp(40, 160);
        Self::horizontal(f64::from(ex - x), f64::from(ey - y), threshold)
    }

    fn horizontal(dx: f64, dy: f64, threshold: u16) -> Option<Target> {
        if dx.abs() >= f64::from(threshold) && dx.abs() >= 2.0 * dy.abs() {
            Some(if dx < 0.0 {
                Target::Next
            } else {
                Target::Previous
            })
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinchDirection {
    In,
    Out,
}

struct Pinch {
    ids: [u8; 2],
    start: f32,
    card: Option<Guest>,
}

impl Pinch {
    fn distance(a: TouchContact, b: TouchContact, size: (u16, u16)) -> f32 {
        let (ax, ay) = a.pixel(size);
        let (bx, by) = b.pixel(size);
        ((bx - ax) as f32).hypot((by - ay) as f32)
    }

    fn start(
        state: &State,
        a: TouchContact,
        b: TouchContact,
        observed: Option<Guest>,
    ) -> Option<Self> {
        let size = state.size();
        let card = if state.view == View::Grid {
            let (ax, ay) = a.pixel(size);
            let (bx, by) = b.pixel(size);
            let mid = ((ax + bx) / 2, (ay + by) / 2);
            match state.pick_at(mid.0, mid.1) {
                Some(Pick::Card(_, guest)) => Some(guest),
                _ => return None,
            }
        } else {
            observed
        };
        Some(Self {
            ids: [a.id, b.id],
            start: Self::distance(a, b, size),
            card,
        })
    }

    fn matches(&self, a: TouchContact, b: TouchContact) -> bool {
        (a.id == self.ids[0] && b.id == self.ids[1]) || (a.id == self.ids[1] && b.id == self.ids[0])
    }

    fn direction(
        &self,
        a: TouchContact,
        b: TouchContact,
        size: (u16, u16),
    ) -> Option<PinchDirection> {
        let dist = Self::distance(a, b, size);
        let min_delta = (i32::from(size.0.min(size.1)) / 16).clamp(24, 64) as f32;
        if dist - self.start >= min_delta && dist >= self.start * (1.0 + PINCH_OUT as f32) {
            Some(PinchDirection::Out)
        } else if self.start - dist >= min_delta && dist <= self.start * (1.0 + PINCH_IN as f32) {
            Some(PinchDirection::In)
        } else {
            None
        }
    }
}

#[derive(Default)]
enum TouchPinch {
    #[default]
    Done,
    // Capture the visible guest on first contact, even if the second
    // finger arrives after a pending preview has finished loading.
    Armed(Option<Guest>),
    Active(Pinch),
}

#[derive(Default)]
enum Touch {
    #[default]
    Idle,
    Tracking {
        tap: Option<Tap>,
        hold: Option<Hold>,
        swipe: Option<Swipe>,
        pinch: TouchPinch,
    },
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
    pub view: View,
    pub transitioning: bool,
    /// Browsing stays interactive while the old picture is still displayed.
    /// Only allow joining once we have published the requested identity.
    pub browsing: Option<Instant>,
    pub layout: Option<DisplayLayout>,
    pub hdr: bool,
    pub painted: Option<(u16, u16)>,
    taps: Taps,
    consumed: BTreeSet<u16>,
    click: Option<Pick>,
    buttons: [bool; 2],
    touch: Touch,
    trackpad: trackpad::Trackpad,
}

impl State {
    pub fn hold_deadline(&self) -> Option<Instant> {
        match &self.touch {
            Touch::Tracking {
                hold: Some(hold), ..
            } => hold.deadline,
            _ => None,
        }
    }

    fn reset_inputs(&mut self) {
        self.click = None;
        self.buttons = [false; 2];
        self.grid.disconnect_focused = false;
        self.grid.hovered = None;
        self.grid.pressed = None;
        self.grid.progress = 0;
        self.taps = Taps::default();
        self.consumed.clear();
    }

    pub fn switch_to(&mut self, view: View) {
        self.trackpad.cancel();
        self.browsing = None;
        self.view = view;
        self.transitioning = true;
        self.grid.disconnect_focused = false;
        self.click = None;
        self.grid.hovered = None;
        self.grid.pressed = None;
        self.grid.progress = 0;
        if !matches!(self.touch, Touch::Idle) {
            self.touch = Touch::IgnoreUntilLift;
        }
    }

    pub fn reset_after_guest(&mut self) {
        self.reset_inputs();
        self.switch_to(View::Grid);
    }

    pub fn attached(&self) -> Option<&Guest> {
        match &self.view {
            View::Open(guest) if !self.transitioning => Some(guest),
            _ => None,
        }
    }

    fn pick_at(&self, x: i32, y: i32) -> Option<Pick> {
        if self.attached().is_some() || self.grid.size != self.size() {
            return None;
        }
        let target = self.grid.target(x, y)?;
        match target {
            Target::Card(i) => Some(Pick::Card(i, self.guests.get(i)?.clone())),
            _ => Some(Pick::Control(target)),
        }
    }

    fn touch_pick(&self, contact: TouchContact) -> Option<Pick> {
        let (x, y) = contact.pixel(self.size());
        self.pick_at(x, y)
    }

    fn choose(&mut self, pick: Pick, secondary: bool) {
        match pick {
            Pick::Card(..) if !secondary && self.browsing.is_some() => {}
            Pick::Card(index, guest) => {
                self.focus = index;
                self.switch_to(if !secondary {
                    View::Open(guest)
                } else if self.grid.expanded {
                    View::Grid
                } else {
                    View::Observe(guest)
                });
                // Even a tap between frames should produce a visible press.
                self.grid.pressed = Some(Target::Card(index));
            }
            Pick::Control(Target::Disconnect) if !secondary => self.stop = true,
            Pick::Control(_) if self.grid.expanded && secondary => self.switch_to(View::Grid),
            Pick::Control(Target::Outside) => self.switch_to(View::Grid),
            Pick::Control(Target::Next) => self.browse(true),
            Pick::Control(Target::Previous) => self.browse(false),
            _ => {}
        }
    }

    // Drive the countdown even on clients that send only down and up.
    pub fn tick_preview(&mut self, now: Instant) -> Option<Duration> {
        self.grid.progress = 0;
        let Touch::Tracking { tap: Some(tap), .. } = &self.touch else {
            return None;
        };
        if self.view != View::Grid
            || !matches!(tap.pick, Pick::Card(..))
            || !tap.matches(self, tap.start)
        {
            return None;
        }
        let elapsed = now.saturating_duration_since(tap.since);
        if elapsed >= PREVIEW {
            self.choose(tap.pick.clone(), true);
            self.grid.progress = 100;
            return None;
        }
        if elapsed < PROGRESS_START {
            return Some(PROGRESS_START - elapsed);
        }
        self.grid.progress = (100 * (elapsed - PROGRESS_START).as_millis()
            / (PREVIEW - PROGRESS_START).as_millis()) as u8;
        Some((PREVIEW - elapsed).min(Duration::from_millis(24)))
    }

    fn browse(&mut self, next: bool) {
        let index = if next {
            self.focus + 1
        } else {
            self.focus.saturating_sub(1)
        };
        if index != self.focus
            && let Some(guest) = self.guests.get(index).cloned()
        {
            self.focus = index;
            self.switch_to(View::Observe(guest));
            self.transitioning = false;
            self.browsing = Some(Instant::now());
            self.reflow();
        }
    }

    fn ready_preview(&self) -> Option<Guest> {
        match &self.view {
            View::Observe(guest) if self.browsing.is_none() => Some(guest.clone()),
            _ => None,
        }
    }

    fn pinch_in(&mut self) -> bool {
        if matches!(self.view, View::Observe(_)) {
            self.switch_to(View::Grid);
            return true;
        }
        false
    }

    fn pinch_out(&mut self, card: Option<Guest>) -> bool {
        let Some(guest) = card else {
            return false;
        };
        match &self.view {
            View::Grid => {
                if let Some(index) = self.guests.iter().position(|g| g == &guest) {
                    self.focus = index;
                    self.switch_to(View::Observe(guest));
                    return true;
                }
                false
            }
            View::Observe(current) if self.browsing.is_none() && *current == guest => {
                self.switch_to(View::Open(guest));
                true
            }
            View::Observe(_) | View::Open(_) => false,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.layout.map_or((1280, 720), |l| l.backing)
    }

    fn logical_size(&self) -> (u16, u16) {
        self.layout.map_or(self.size(), |layout| layout.logical)
    }

    pub fn update(&mut self, guests: Vec<Guest>) {
        let selected = match &self.view {
            View::Observe(guest) => Some(guest),
            _ => self.guests.get(self.focus).or(self.previous.as_ref()),
        };
        let index = selected.and_then(|g| guests.iter().position(|x| x == g));
        if index.is_none() && matches!(self.view, View::Observe(_)) {
            self.switch_to(View::Grid);
        }
        self.focus = index.unwrap_or(0);
        if guests != self.guests {
            self.grid.hovered = None;
            self.grid.pressed = None;
        }
        self.guests = guests;
        self.reflow();
    }

    pub fn reflow(&mut self) {
        let mut grid = if matches!(self.view, View::Observe(_)) {
            Grid::expanded(self.size(), self.guests.len(), self.focus)
        } else {
            Grid::new(self.size(), self.guests.len(), self.focus)
        };
        grid.disconnect_focused = self.grid.disconnect_focused;
        grid.hovered = self.grid.hovered;
        grid.pressed = self.grid.pressed;
        grid.hints = self.grid.hints;
        grid.progress = self.grid.progress;
        self.grid = grid;
    }

    fn page_focus(&self, next: bool) -> usize {
        if next {
            (self.focus + PAGE).min(self.guests.len().saturating_sub(1))
        } else {
            self.focus.saturating_sub(PAGE)
        }
    }

    fn swipe(&mut self, next: bool) -> bool {
        match self.view {
            View::Grid => {
                let focus = self.page_focus(next);
                if focus / PAGE == self.focus / PAGE {
                    return false;
                }
                self.focus = focus;
                self.grid.hovered = None;
                self.grid.disconnect_focused = false;
                self.reflow();
            }
            View::Observe(_) => self.browse(next),
            View::Open(_) => return false,
        }
        true
    }

    fn navigate(&mut self, key: u16) {
        self.grid.hints = Hints::Keyboard;
        self.grid.hovered = None;
        match key {
            TAB => {
                self.grid.disconnect_focused = !self.grid.disconnect_focused;
                return;
            }
            28 | 96 if self.grid.disconnect_focused => {
                self.stop = true;
                return;
            }
            SPACE if self.grid.disconnect_focused => return,
            _ => {}
        }
        if let View::Observe(guest) = &self.view {
            self.grid.disconnect_focused = false;
            match key {
                ESC | SPACE => self.switch_to(View::Grid),
                105 | 106 => self.browse(key == 106),
                28 | 96 if self.browsing.is_none() => self.switch_to(View::Open(guest.clone())),
                _ => {}
            }
            return;
        }
        let last = self.guests.len().saturating_sub(1);
        let cols = self.grid.cols;
        match key {
            ESC => {}
            105 => self.focus = self.focus.saturating_sub(1),
            106 => self.focus = (self.focus + 1).min(last),
            103 => self.focus = self.focus.saturating_sub(cols),
            108 => self.focus = (self.focus + cols).min(last),
            104 | 109 => self.focus = self.page_focus(key == 109),
            SPACE | 28 | 96 | 2..=10 => {
                let index = if (2..=10).contains(&key) {
                    self.grid.first + usize::from(key - 2)
                } else {
                    self.focus
                };
                if let Some(guest) = self.guests.get(index).cloned() {
                    self.switch_to(if key == SPACE {
                        View::Observe(guest)
                    } else {
                        View::Open(guest)
                    });
                }
            }
            _ => return,
        }
        self.grid.disconnect_focused = false;
        if !self.transitioning {
            self.reflow();
        }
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

    /// The mux owns navigation on the grid, while observing and during zooms.
    pub fn handles_input(&self) -> bool {
        self.state.lock().unwrap().attached().is_none()
    }

    /// Only an attached guest can be resumed. The grid's highlighted guest
    /// (including the last one the viewer left) is not a selection.
    pub fn current_guest(&self) -> Option<Guest> {
        let s = self.state.lock().unwrap();
        if !s.stop { s.attached().cloned() } else { None }
    }

    /// Seed a returning viewer's first selection. The worker revalidates the
    /// full guest identity and falls back to the picker if attachment fails.
    pub fn resume(&self, guest: Guest) {
        let mut s = self.state.lock().unwrap();
        if !s.stop && !s.transitioning && s.view == View::Grid && s.previous.is_none() {
            s.switch_to(View::Open(guest));
            self.notify(&mut s);
        }
    }

    /// The protocol owner still holds the desktop when processing input.
    /// Stopping the picker here requests a clean close of this connection only.
    pub fn disconnect_requested(&self) -> bool {
        self.state.lock().unwrap().stop
    }

    fn return_to_grid(&self, s: &mut State) {
        s.switch_to(View::Grid);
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
        if s.attached().is_some() {
            if s.taps.key(code, down, Instant::now()) {
                self.return_to_grid(&mut s);
                return true;
            }
            return false;
        }
        if down {
            s.consumed.insert(code);
            if !s.stop && !s.transitioning {
                s.trackpad.cancel();
                s.navigate(code);
                self.notify(&mut s);
            }
        }
        true
    }

    /// A VNC report updates both buttons together. RDP reports each
    /// edge separately. Chords and drags off the original target cancel.
    pub fn pointer(&self, x: i32, y: i32, left: Option<bool>, right: Option<bool>) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.attached().is_some() {
            if left == Some(true) || right == Some(true) {
                s.taps.interrupt()
            }
            return false;
        }
        let old = s.buttons;
        let buttons = [left.unwrap_or(old[0]), right.unwrap_or(old[1])];
        s.buttons = buttons;
        if s.stop || s.transitioning || !matches!(s.touch, Touch::Idle) {
            return true;
        }
        if !s.grid.hints.uses_pointer() {
            s.grid.hints = Hints::Mouse;
            self.notify(&mut s);
        }
        let pick = s.pick_at(x, y);
        let hover = pick.as_ref().map(Pick::target);
        if s.click.is_some() && pick != s.click {
            s.click = None;
            s.grid.pressed = None;
            self.notify(&mut s);
        }
        if hover != s.grid.hovered {
            s.grid.hovered = hover;
            self.notify(&mut s);
        }
        if let Some(Target::Card(index)) = hover
            && (index != s.focus || s.grid.disconnect_focused)
        {
            s.grid.disconnect_focused = false;
            s.focus = index;
            self.notify(&mut s);
        }
        if buttons != old {
            s.trackpad.cancel();
            if buttons == [false, false] {
                s.grid.pressed = None;
                if let Some(pick) = s.click.take() {
                    s.choose(pick, old[1]);
                }
            } else if old == [false, false] && buttons[0] != buttons[1] {
                s.click = pick.filter(|p| match p {
                    Pick::Card(..) => buttons[1] || s.browsing.is_none(),
                    Pick::Control(target) => !buttons[1] || *target != Target::Disconnect,
                });
                s.grid.pressed = s.click.as_ref().map(Pick::target);
            } else {
                s.click = None;
                s.grid.pressed = None;
            }
            self.notify(&mut s);
        }
        true
    }

    /// A single contact can tap a control, turn a page or swipe between previews.
    /// Track a hold from the first finger, including over a button.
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
        if s.hold_deadline().is_some_and(|d| d <= now) {
            self.return_to_grid(&mut s);
        }
        let previous = std::mem::take(&mut s.touch);
        if s.stop || s.transitioning || matches!(previous, Touch::IgnoreUntilLift) {
            if first.is_some() {
                s.touch = Touch::IgnoreUntilLift;
            }
            return true;
        }
        let attached = s.attached().is_some();
        let (tap, hold, swipe, pinch) = match previous {
            Touch::Idle => {
                // A digitizer may report only resting fingers. An empty
                // snapshot matters only when it ends a real touch sequence.
                let Some(start) = first else {
                    return !attached;
                };
                if !attached {
                    s.trackpad.cancel();
                    s.grid.hints = Hints::Touch;
                    s.click = None;
                }
                let tap = s
                    .touch_pick(start)
                    .filter(|p| s.browsing.is_none() || !matches!(p, Pick::Card(..)))
                    .map(|pick| Tap {
                        pick,
                        start,
                        since: now,
                    });
                let hold = (s.view != View::Grid).then(Hold::default);
                let swipe = Swipe::start(&s, start);
                let pinch = if !attached {
                    TouchPinch::Armed(s.ready_preview())
                } else {
                    TouchPinch::Done
                };
                if !attached {
                    s.grid.hovered = None;
                    s.grid.disconnect_focused = false;
                    self.notify(&mut s);
                }
                (tap, hold, swipe, pinch)
            }
            Touch::Tracking {
                tap,
                hold,
                swipe,
                pinch,
            } => (tap, hold, swipe, pinch),
            Touch::IgnoreUntilLift => unreachable!(),
        };
        if let Some(c) = first {
            s.taps.interrupt();
            let second = iter.next();
            let third = second.and_then(|_| iter.next());
            let snapshot = matches!(update, TouchUpdate::Snapshot);
            let single = second.is_none() && snapshot;
            let swipe = swipe
                .filter(|sw| single && sw.start.id == c.id)
                .map(|sw| Swipe { last: c, ..sw });
            let tap = tap.filter(|tap| single && tap.matches(&s, c));
            let pressed = tap.as_ref().map(|tap| tap.pick.target());
            if s.grid.pressed != pressed {
                if pressed.is_some() {
                    let (x, y) = c.pixel(s.grid.size);
                    if let Some(i) = s.grid.hit(x, y) {
                        s.focus = i;
                    }
                }
                s.grid.pressed = pressed;
                self.notify(&mut s);
            }
            let pinch = if !snapshot || third.is_some() {
                TouchPinch::Done
            } else if let Some(b) = second {
                match pinch {
                    TouchPinch::Armed(observed) => Pinch::start(&s, c, b, observed)
                        .map_or(TouchPinch::Done, TouchPinch::Active),
                    TouchPinch::Active(active) if active.matches(c, b) => {
                        match active.direction(c, b, s.size()) {
                            Some(PinchDirection::Out) => {
                                if s.pinch_out(active.card) {
                                    s.touch = Touch::IgnoreUntilLift;
                                    self.notify(&mut s);
                                    return true;
                                }
                                TouchPinch::Done
                            }
                            Some(PinchDirection::In) => {
                                if s.pinch_in() {
                                    s.touch = Touch::IgnoreUntilLift;
                                    self.notify(&mut s);
                                    return true;
                                }
                                TouchPinch::Active(active)
                            }
                            None => TouchPinch::Active(active),
                        }
                    }
                    TouchPinch::Active(_) | TouchPinch::Done => TouchPinch::Done,
                }
            } else {
                match pinch {
                    TouchPinch::Armed(_) => pinch,
                    TouchPinch::Active(_) | TouchPinch::Done => TouchPinch::Done,
                }
            };
            let hold = hold.filter(|_| snapshot).and_then(|h| {
                h.track(
                    std::iter::once(c).chain(second).chain(third).chain(iter),
                    now,
                )
            });
            s.touch = Touch::Tracking {
                tap,
                hold,
                swipe,
                pinch,
            };
        } else if !attached {
            let end = |last| match update {
                TouchUpdate::Lift(end) => end,
                _ => last,
            };
            s.grid.pressed = None;
            s.grid.progress = 0;
            if !matches!(update, TouchUpdate::Cancel) {
                if let Some(tap) = tap.filter(|tap| tap.matches(&s, end(tap.start))) {
                    // If lift wins the race with the timer, a completed
                    // long press must still never turn into Open.
                    let long = matches!(tap.pick, Pick::Card(..))
                        && now.duration_since(tap.since) >= PREVIEW;
                    if !long || !s.grid.expanded {
                        s.choose(tap.pick, long);
                    }
                } else if let Some(sw) = swipe
                    && let Some(action) = sw.action(end(sw.last), s.size())
                {
                    s.swipe(action == Target::Next);
                }
            }
            self.notify(&mut s);
        }
        !attached
    }

    pub fn interrupt(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        s.taps.interrupt();
        s.attached().is_none()
    }

    pub fn reset(&self) {
        let mut s = self.state.lock().unwrap();
        s.reset_inputs();
        s.touch = Touch::Idle;
        s.trackpad = Default::default();
        self.notify(&mut s);
    }

    /// The Apple display and media replies must describe an available frame.
    fn repaint(&self, mut s: std::sync::MutexGuard<'_, State>) {
        self.notify(&mut s);
        let _wait = self
            .wake
            .wait_timeout_while(s, Duration::from_secs(2), |s| {
                !s.stop && !matches!(s.view, View::Open(_)) && s.painted != Some(s.size())
            })
            .unwrap();
    }

    /// Change only this viewer's preview canvas, even on an idle desktop.
    pub fn set_hdr(&self, enabled: bool) {
        let mut s = self.state.lock().unwrap();
        if s.hdr != enabled {
            s.hdr = enabled;
            s.painted = None;
            if !matches!(s.view, View::Open(_)) {
                self.repaint(s);
            }
        }
    }

    /// Keep the preferred canvas while the guest is detached.
    pub fn layout(&self, layout: DisplayLayout) -> Option<DisplayLayout> {
        let mut s = self.state.lock().unwrap();
        if s.attached().is_none()
            && (s.size() != layout.backing || s.logical_size() != layout.logical)
        {
            s.trackpad.cancel();
        }
        if s.attached().is_none() && s.size() != layout.backing {
            s.click = None;
            s.grid.hovered = None;
            s.grid.pressed = None;
            s.grid.progress = 0;
            if !matches!(s.touch, Touch::Idle) {
                s.touch = Touch::IgnoreUntilLift;
            }
        }
        s.layout = Some(layout);
        if let Some(guest) = s.attached() {
            return Some(layout.with_refresh_hz(layout.refresh_hz.min(guest.max_fps)));
        }
        self.repaint(s);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach(controls: &Controls) {
        let mut state = controls.state.lock().unwrap();
        state.view = View::Open(state.guests[0].clone());
    }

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
                    vmapple: Some(false),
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
    fn tap_opens_on_release_and_drag_cancels_even_inside_the_same_card() {
        let (c, a, _) = grid();
        let (x, y) = a.pixel((1280, 720));
        c.pointer(x, y, None, None);
        assert_eq!(c.state.lock().unwrap().grid.hovered, Some(Target::Card(0)));
        let moved = TouchContact::from_pixel(a.id, x + 50, y, (1280, 720));
        c.touch([a], TouchUpdate::Snapshot);
        assert_eq!(c.state.lock().unwrap().grid.pressed, Some(Target::Card(0)));
        c.touch([moved], TouchUpdate::Snapshot);
        assert_eq!(c.state.lock().unwrap().grid.pressed, None);
        c.touch([], TouchUpdate::Lift(a));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        c.touch([a], TouchUpdate::Snapshot);
        c.key(106, true);
        c.key(106, false);
        c.touch([], TouchUpdate::Lift(a));
        let s = c.state.lock().unwrap();
        assert_eq!(s.focus, 0);
        assert_eq!(s.view, View::Open(s.guests[0].clone()));
        assert_eq!(s.grid.pressed, Some(Target::Card(0)));
    }

    #[test]
    fn long_press_wins_a_racing_lift_and_cannot_open_on_release() {
        for timer_first in [true, false] {
            let (c, a, _) = grid();
            c.touch([a], TouchUpdate::Snapshot);
            {
                let mut s = c.state.lock().unwrap();
                let Touch::Tracking { tap: Some(tap), .. } = &mut s.touch else {
                    panic!()
                };
                tap.since = Instant::now() - PREVIEW;
                let start = tap.since;
                s.tick_preview(start + Duration::from_millis(300));
                assert_eq!(s.grid.progress, 50);
                assert_eq!(s.view, View::Grid);
                if timer_first {
                    s.tick_preview(start + PREVIEW);
                    s.grid.pressed = None;
                    s.reflow();
                    s.transitioning = false;
                }
            }
            assert!(c.touch([], TouchUpdate::Lift(a)));
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[0].clone()));
            assert!(matches!(s.touch, Touch::Idle));
        }
    }

    #[test]
    fn swipes_and_arrows_browse_read_only_and_collapse_keeps_focus() {
        let (c, a, b) = grid();
        let key = |code| {
            assert!(c.key(code, true));
            assert!(c.key(code, false));
        };
        let settle = |index: usize| {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[index].clone()));
            s.reflow();
            s.transitioning = false;
            assert_eq!(s.grid.first, index);
            assert!(s.attached().is_none());
        };
        key(SPACE);
        settle(0);
        c.touch([b], TouchUpdate::Snapshot);
        c.touch([a], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Cancel);
        settle(0);
        c.touch([b], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(a));
        settle(1);
        key(106);
        settle(1);
        c.touch([a], TouchUpdate::Snapshot);
        c.touch([b], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Snapshot);
        settle(0);
        key(106);
        settle(1);
        key(105);
        settle(0);
        key(106);
        settle(1);
        key(SPACE);
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Grid);
        assert_eq!(s.focus, 1);
    }

    #[test]
    fn right_click_toggles_preview_and_left_click_opens() {
        let (c, a, b) = grid();
        let (x, y) = b.pixel((1280, 720));
        let (ax, ay) = a.pixel((1280, 720));
        c.pointer(x, y, None, Some(true));
        c.pointer(ax, ay, None, Some(false));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        for expanded in [true, false, true] {
            for down in [true, false] {
                assert!(c.pointer(x, y, Some(false), Some(down)));
            }
            let mut s = c.state.lock().unwrap();
            s.grid.pressed = None;
            s.reflow();
            s.transitioning = false;
            assert_eq!(s.grid.expanded, expanded);
            assert_eq!(s.focus, 1);
        }
        for key in [30, 2, TAB, TAB] {
            assert!(c.key(key, true));
            assert!(c.key(key, false));
        }
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
        assert!(c.current_guest().is_none());
        for down in [true, false] {
            assert!(c.pointer(x, y, Some(down), None));
        }
        assert!(matches!(&c.state.lock().unwrap().view, View::Open(g) if g.name == "two"));
        assert!(c.current_guest().is_none());
    }

    #[test]
    fn preview_ignores_swipe_down_and_accepts_outside_taps_without_opening() {
        let (c, a, _) = grid();
        c.key(SPACE, true);
        c.key(SPACE, false);
        {
            let mut s = c.state.lock().unwrap();
            s.reflow();
            s.transitioning = false;
        }
        let end = TouchContact::from_pixel(a.id, 315, 610, (1280, 720));
        c.touch([a], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(end));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));

        let outside = TouchContact::from_pixel(a.id, 12, 360, (1280, 720));
        c.touch([outside], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(outside));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
    }

    #[test]
    fn touch_pinch_enters_observe_opens_guest_and_returns_to_grid() {
        let (c, _, b) = grid();
        let size = (1280, 720);
        let (bx, by) = b.pixel(size);
        let pair = |half: i32| {
            [
                TouchContact::from_pixel(1, bx - half, by, size),
                TouchContact::from_pixel(2, bx + half, by, size),
            ]
        };

        // Sequential touchdown on card 1, then pinch out enters Observe without leaking on lift.
        let [p0, p1] = pair(40);
        assert!(c.touch([p0], TouchUpdate::Snapshot));
        assert!(c.touch([p0, p1], TouchUpdate::Snapshot));
        assert_eq!(c.state.lock().unwrap().grid.pressed, None);
        assert!(c.touch(pair(120), TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
            assert_eq!(s.focus, 1);
            assert!(matches!(s.touch, Touch::IgnoreUntilLift));
            s.reflow();
            s.transitioning = false;
        }
        // Further spread before lift must not immediately open the guest.
        assert!(c.touch(pair(200), TouchUpdate::Snapshot));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
        assert!(c.touch([], TouchUpdate::Snapshot));

        // Pinch in from Observe returns to Grid and preserves focus.
        assert!(c.touch(pair(160), TouchUpdate::Snapshot));
        assert!(c.touch(pair(60), TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.focus, 1);
            s.reflow();
            s.transitioning = false;
        }
        assert!(c.touch([], TouchUpdate::Snapshot));

        // Simultaneous pinch out on card 1 enters Observe, then pinch out while browsing is blocked.
        assert!(c.touch(pair(40), TouchUpdate::Snapshot));
        assert!(c.touch(pair(120), TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
            s.reflow();
            s.transitioning = false;
            s.browsing = Some(Instant::now());
        }
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert!(c.touch(pair(40), TouchUpdate::Snapshot));
        assert!(c.touch(pair(120), TouchUpdate::Snapshot));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
        assert!(c.touch([], TouchUpdate::Snapshot));

        // Once settled, pinch out in Observe opens the guest.
        c.state.lock().unwrap().browsing = None;
        assert!(c.touch(pair(40), TouchUpdate::Snapshot));
        assert!(c.touch(pair(120), TouchUpdate::Snapshot));
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Open(s.guests[1].clone()));
        assert!(matches!(s.touch, Touch::IgnoreUntilLift));
    }

    #[test]
    fn touch_pinch_started_during_browse_cannot_join_the_arriving_guest() {
        let (c, _, _) = grid();
        let pair = |d: i32| {
            [
                TouchContact::from_pixel(1, 640 - d, 300, (1280, 720)),
                TouchContact::from_pixel(2, 640 + d, 300, (1280, 720)),
            ]
        };
        c.key(SPACE, true);
        c.key(SPACE, false);
        for next in [true, false] {
            {
                let mut s = c.state.lock().unwrap();
                s.browse(next);
                assert!(s.browsing.is_some());
            }
            // The new picture can arrive before either the second contact
            // or the first update that crosses the pinch threshold.
            if next {
                c.touch([pair(40)[0]], TouchUpdate::Snapshot);
            } else {
                c.touch(pair(40), TouchUpdate::Snapshot);
            }
            c.state.lock().unwrap().browsing = None;
            c.touch(pair(40), TouchUpdate::Snapshot);
            c.touch(pair(120), TouchUpdate::Snapshot);
            c.touch([], TouchUpdate::Snapshot);
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[usize::from(next)].clone()));
        }

        // Returning to the grid remains available during the wait.
        c.state.lock().unwrap().browse(true);
        c.touch(pair(120), TouchUpdate::Snapshot);
        c.touch(pair(40), TouchUpdate::Snapshot);
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
    }

    #[test]
    fn retina_pinches_match_the_pointer_on_each_tile_and_use_absolute_magnification() {
        use TrackpadMotion::Magnify;
        use TrackpadPhase::*;

        let (c, _, _) = grid();
        {
            let mut s = c.state.lock().unwrap();
            let guest = s.guests[0].clone();
            s.layout = Some(DisplayLayout::from_rdp((2752, 2064), Some(200)));
            s.update(
                (0..4)
                    .map(|i| Guest {
                        name: i.to_string(),
                        ..guest.clone()
                    })
                    .collect(),
            );
        }
        // On a 2x viewer, scaling the first position twice hits tile four.
        // Scaling the next two moves them outside the framebuffer.
        for (i, (x, y)) in [(1020, 576), (2023, 513), (882, 1363), (2020, 1363)]
            .into_iter()
            .enumerate()
        {
            c.pointer(x.into(), y.into(), None, None);
            assert_eq!(c.state.lock().unwrap().grid.hovered, Some(Target::Card(i)));
            let pos = (x, y);
            c.trackpad(pos, Begin, Magnify(0.062));
            for amount in [0.100, 0.138, 0.24997] {
                c.trackpad(pos, Update, Magnify(amount));
                assert_eq!(c.state.lock().unwrap().view, View::Grid);
            }
            c.trackpad(pos, Update, Magnify(0.320));
            c.trackpad(pos, End, Magnify(0.0));
            {
                let mut s = c.state.lock().unwrap();
                assert_eq!(s.view, View::Observe(s.guests[i].clone()));
                s.reflow();
                s.transitioning = false;
            }
            c.trackpad(pos, Begin, Magnify(-0.093));
            c.trackpad(pos, Update, Magnify(-0.179));
            assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
            c.trackpad(pos, Update, Magnify(-0.252));
            c.trackpad(pos, End, Magnify(0.0));
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.focus, i);
            s.reflow();
            s.transitioning = false;
        }
    }

    #[test]
    fn trackpad_pinches_anchor_in_pixels_and_stay_local_through_attachment() {
        use TrackpadMotion::{Boundary, Magnify};
        use TrackpadPhase::*;

        let (c, _, b) = grid();
        let size = (1280, 720);
        let (x, y) = b.pixel(size);
        let start = (x as u16, y as u16);
        let elsewhere = (100, 120);
        c.state.lock().unwrap().layout = Some(DisplayLayout::from_rdp(size, Some(200)));
        assert!(c.trackpad(start, Begin, Boundary));
        assert!(c.trackpad(elsewhere, Begin, Magnify(0.1)));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.trackpad(elsewhere, Update, Magnify(0.15)));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.trackpad(elsewhere, Update, Magnify(0.25)));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
            assert_eq!(s.focus, 1);
            s.reflow();
            s.transitioning = false;
        }
        assert!(c.trackpad(start, Update, Magnify(0.5)));
        assert!(c.trackpad(start, End, Magnify(0.0)));
        assert!(c.trackpad(start, Begin, Magnify(0.5)));
        assert!(c.trackpad(start, End, Magnify(0.0)));
        assert!(c.trackpad(start, End, Boundary));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));

        assert!(c.trackpad(start, Begin, Boundary));
        assert!(c.trackpad(start, Update, Magnify(-0.1)));
        assert!(c.trackpad(start, End, Magnify(-0.20)));
        assert!(c.trackpad(start, End, Boundary));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.focus, 1);
            s.reflow();
            s.transitioning = false;
        }
        assert!(c.trackpad(start, Begin, Magnify(0.3)));
        assert!(c.trackpad(start, End, Boundary));
        {
            let mut s = c.state.lock().unwrap();
            s.reflow();
            s.transitioning = false;
        }
        assert!(c.trackpad(start, Begin, Magnify(0.3)));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Open(s.guests[1].clone()));
            s.transitioning = false;
        }
        assert!(c.trackpad(start, Update, Magnify(0.5)));
        assert!(c.trackpad(start, End, Magnify(0.2)));
        assert!(c.trackpad(start, End, Boundary));
        assert!(!c.trackpad(start, Begin, Magnify(-0.5)));
        assert!(!c.trackpad(start, End, Boundary));
        assert!(c.current_guest().is_some());
    }

    #[test]
    fn empty_touch_reports_leave_trackpad_pinches_and_clicks_alone() {
        use TrackpadMotion::Magnify;
        use TrackpadPhase::*;

        let (c, a, b) = grid();
        let (x, y) = a.pixel((1280, 720));
        let point = (x as u16, y as u16);
        c.trackpad(point, Begin, Magnify(0.05));
        c.touch([b], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Cancel);
        c.trackpad(point, End, Magnify(0.4));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);

        c.trackpad(point, Begin, Magnify(0.05));
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert!(c.state.lock().unwrap().grid.hints == Hints::Trackpad);
        c.trackpad(point, Update, Magnify(0.4));
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Observe(s.guests[0].clone()));
        drop(s);

        let (c, _, _) = grid();
        c.pointer(x, y, Some(true), None);
        assert!(c.touch([], TouchUpdate::Snapshot));
        c.pointer(x, y, Some(false), None);
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Open(s.guests[0].clone()));
    }

    #[test]
    fn trackpad_pinch_cannot_follow_a_guest_back_to_the_grid() {
        use TrackpadMotion::{Boundary, Magnify};
        use TrackpadPhase::*;

        for grouped in [false, true] {
            let (c, _, b) = grid();
            let (x, y) = b.pixel((1280, 720));
            let point = (x as u16, y as u16);
            attach(&c);
            if grouped {
                assert!(!c.trackpad(point, Begin, Boundary));
            }
            assert!(!c.trackpad(point, Begin, Magnify(0.05)));
            c.layout(DisplayLayout::from_rdp((1280, 720), Some(200)));
            assert!(!c.trackpad(point, Update, Magnify(0.15)));
            if grouped {
                assert!(!c.trackpad(point, End, Magnify(0.0)));
            }
            {
                let mut s = c.state.lock().unwrap();
                s.reset_after_guest();
                s.reflow();
                s.transitioning = false;
            }
            if grouped {
                assert!(c.trackpad(point, Begin, Magnify(0.05)));
            }
            assert!(c.trackpad(point, Update, Magnify(0.4)));
            assert!(c.trackpad(point, End, Magnify(0.0)));
            if grouped {
                assert!(c.trackpad(point, End, Boundary));
            }
            assert_eq!(c.state.lock().unwrap().view, View::Grid);
            assert!(c.trackpad(point, Begin, Magnify(0.3)));
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
        }
    }

    #[test]
    fn trackpad_never_retargets_a_pinch_or_combines_canceled_gestures() {
        use TrackpadMotion::Magnify;
        use TrackpadPhase::*;

        let (c, a, _) = grid();
        let (x, y) = a.pixel((1280, 720));
        let point = (x as u16, y as u16);
        c.trackpad((5, 5), Begin, Magnify(0.1));
        c.trackpad(point, End, Magnify(0.3));
        c.trackpad(point, Begin, Magnify(0.2));
        c.trackpad(point, Cancel, Magnify(0.3));
        c.trackpad(point, End, Magnify(0.3));
        c.trackpad(point, Begin, Magnify(0.1));
        c.trackpad(point, End, Magnify(0.1));
        c.trackpad(point, Begin, Magnify(f64::INFINITY));
        c.trackpad(point, End, Magnify(0.4));
        c.trackpad(point, Begin, Magnify(0.1));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            let mut guests = s.guests.clone();
            guests[0].supervisor_pid += 1;
            s.update(guests);
        }
        c.trackpad(point, End, Magnify(0.3));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
    }

    #[test]
    fn trackpad_cannot_follow_a_key_or_click_into_another_view() {
        use TrackpadMotion::{Magnify, Scroll};
        use TrackpadPhase::*;

        let (c, a, _) = grid();
        let (x, y) = a.pixel((1280, 720));
        let point = (x as u16, y as u16);
        c.trackpad(point, Begin, Magnify(0.15));
        c.key(SPACE, true);
        c.key(SPACE, false);
        {
            let mut s = c.state.lock().unwrap();
            s.reflow();
            s.transitioning = false;
        }
        c.trackpad(point, End, Magnify(0.30));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
        let scroll = Scroll {
            dx: -180.0,
            dy: 0.0,
        };
        assert!(c.trackpad(point, Begin, scroll));
        c.pointer(x, y, Some(true), None);
        c.pointer(x, y, Some(false), None);
        c.state.lock().unwrap().transitioning = false;
        assert!(c.current_guest().is_some());
        assert!(c.trackpad(point, End, scroll));
        assert!(c.trackpad(point, Momentum, scroll));
        assert!(!c.trackpad(point, Begin, scroll));
        assert!(!c.trackpad(point, End, scroll));
        assert!(!c.trackpad(point, Momentum, scroll));
    }

    fn populate_pages(c: &Controls) {
        let mut s = c.state.lock().unwrap();
        let guest = s.guests[0].clone();
        s.update(
            (0..2 * PAGE + 2)
                .map(|i| Guest {
                    name: i.to_string(),
                    ..guest.clone()
                })
                .collect(),
        );
    }

    #[test]
    fn ipad_wheel_swipes_turn_one_page_each_including_rapid_repeats() {
        let (c, _, _) = grid();
        populate_pages(&c);
        let start = Instant::now();
        // Windows App on iPadOS. Each pair is (milliseconds from the
        // first packet of this flick, signed horizontal wheel units).
        let flick = |ms, samples: &[(u64, i32)], first| {
            for &(dt, x) in samples {
                assert!(c.wheel_at(x, 0, start + Duration::from_millis(ms + dt)));
            }
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.grid.first, first, "at {ms} ms");
            assert!(s.grid.hints == Hints::Wheel);
        };
        flick(
            0,
            &[
                (0, 14),
                (7, 61),
                (15, 121),
                (23, 243),
                (35, 255),
                (40, 255),
                (48, 255),
                (57, 255),
                (83, 255),
                (83, 255),
            ],
            PAGE,
        );
        flick(
            274,
            &[
                (0, 29),
                (7, 90),
                (15, 122),
                (24, 199),
                (32, 255),
                (41, 255),
                (49, 255),
            ],
            2 * PAGE,
        );
        flick(
            1139,
            &[
                (0, -64),
                (8, -86),
                (17, -198),
                (25, -256),
                (33, -256),
                (41, -256),
                (53, -256),
                (58, -256),
            ],
            PAGE,
        );
        flick(
            1414,
            &[
                (0, -54),
                (9, -71),
                (17, -162),
                (25, -256),
                (34, -256),
                (44, -256),
            ],
            0,
        );
    }

    #[test]
    fn wheel_ignores_small_movements_vertical_scroll_and_coasting() {
        let (c, _, _) = grid();
        populate_pages(&c);
        let start = Instant::now();
        let wheel = |ms, x, y, first| {
            assert!(c.wheel_at(x, y, start + Duration::from_millis(ms)));
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.grid.first, first, "at {ms} ms");
        };
        wheel(0, 255, 0, 0);
        wheel(300, 0, -120, 0);
        wheel(312, 0, 120, 0);
        wheel(314, 200, 0, 0);
        wheel(320, 200, 0, 0);
        wheel(600, 170, 0, 0);
        wheel(608, 0, 12, 0);
        wheel(612, 189, 0, 0);
        wheel(616, 1, 0, PAGE);
        // Coasting keeps the burst alive past its original deadline.
        wheel(700, 220, 0, PAGE);
        wheel(820, 200, 0, PAGE);
        wheel(900, 180, 0, PAGE);
        wheel(920, -120, 0, PAGE);
    }

    #[test]
    fn wheel_switches_previews_and_never_follows_a_view_change() {
        let (c, _, _) = grid();
        let start = Instant::now();
        let wheel = |ms, x| {
            let now = start + Duration::from_millis(ms);
            let consumed = c.wheel_at(x, 0, now);
            assert_eq!(c.wheel_at(x, 0, now + Duration::from_millis(5)), consumed);
            consumed
        };
        let key = |code| {
            c.key(code, true);
            c.key(code, false);
        };
        assert!(wheel(0, 80));
        key(SPACE);
        {
            let mut s = c.state.lock().unwrap();
            s.transitioning = false;
            s.reflow();
        }
        assert!(wheel(30, 200));
        assert_eq!(c.state.lock().unwrap().focus, 0);
        assert!(wheel(400, 200));
        assert!(wheel(420, -200));
        {
            let mut s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
            assert!(s.grid.hints == Hints::Wheel);
            s.browsing = None;
        }
        key(28);
        c.state.lock().unwrap().transitioning = false;
        assert!(c.current_guest().is_some());
        assert!(wheel(470, 120));
        assert!(!wheel(800, -1));
        assert!(!wheel(810, 120));
        {
            let mut s = c.state.lock().unwrap();
            s.reset_after_guest();
            s.transitioning = false;
            s.reflow();
        }
        populate_pages(&c);
        assert!(wheel(840, 200));
        assert_eq!(c.state.lock().unwrap().grid.first, 0);
        assert!(wheel(1200, 200));
        assert_eq!(c.state.lock().unwrap().grid.first, PAGE);
    }

    #[test]
    fn wheel_does_not_combine_with_clicks_keys_or_touch() {
        let (c, a, _) = grid();
        populate_pages(&c);
        let start = Instant::now();
        let wheel = |ms, x, y| {
            assert!(c.wheel_at(x, y, start + Duration::from_millis(ms)));
            assert_eq!(c.state.lock().unwrap().grid.first, 0);
        };
        c.key(29, true);
        wheel(0, 200, 0);
        wheel(10, 0, 60);
        c.key(29, false);
        wheel(30, 200, 0);
        wheel(400, 200, 0);
        c.touch([a], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Cancel);
        wheel(440, 200, 0);
        c.pointer(5, 5, Some(true), None);
        wheel(800, 200, 0);
        c.pointer(5, 5, Some(false), None);
        wheel(850, 200, 0);
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
    }

    #[test]
    fn touch_turns_one_grid_page_on_lift_and_taps_the_visible_guest() {
        let (c, _, _) = grid();
        populate_pages(&c);
        let contact = |x, y| TouchContact::from_pixel(1, x, y, (1280, 720));
        let tile = |i: usize| {
            let r = c.state.lock().unwrap().grid.cards[i];
            contact((r.x + r.width / 2) as i32, (r.y + r.height / 2) as i32)
        };
        let check = |first| {
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!(s.grid.first, first);
            assert_eq!(s.grid.pressed, None);
            assert!(s.browsing.is_none());
        };
        let start = tile(4);
        let (x, y) = start.pixel((1280, 720));
        let left = contact(x - 400, y);
        let right = contact(x + 400, y);
        c.touch([start], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(right));
        check(0);

        // Apple omits the lifted contact. Motion alone must not page.
        c.touch([start], TouchUpdate::Snapshot);
        c.touch([left], TouchUpdate::Snapshot);
        check(0);
        c.touch([], TouchUpdate::Snapshot);
        check(PAGE);

        // RDPEI may supply the entire displacement in the final lift.
        c.touch([start], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(left));
        check(2 * PAGE);
        let gap = contact(640, 360);
        assert!(c.state.lock().unwrap().touch_pick(gap).is_none());
        c.touch([gap], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(left));
        check(2 * PAGE);
        c.touch([gap], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(right));
        check(PAGE);

        let a = tile(0);
        c.touch([a], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Lift(a));
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Open(s.guests[PAGE].clone()));
    }

    #[test]
    fn touch_grid_paging_requires_one_uninterrupted_horizontal_swipe() {
        let (c, _, _) = grid();
        populate_pages(&c);
        let contact = |x, y| TouchContact::from_pixel(1, x, y, (1280, 720));
        let start = contact(900, 360);
        let end = contact(300, 360);
        let button = c.state.lock().unwrap().grid.disconnect_rect();
        let disconnect = contact(button.x as i32 + 8, button.y as i32 + 8);
        for (down, up) in [
            (start, contact(800, 360)),
            (start, contact(650, 560)),
            (start, TouchContact { id: 2, ..end }),
            (disconnect, contact(300, button.y as i32 + 8)),
        ] {
            c.touch([down], TouchUpdate::Snapshot);
            c.touch([], TouchUpdate::Lift(up));
            assert_eq!(c.state.lock().unwrap().grid.first, 0);
        }
        c.touch([start], TouchUpdate::Snapshot);
        c.touch([end], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Cancel);
        c.touch([start], TouchUpdate::Snapshot);
        c.touch(
            [start, TouchContact { id: 2, ..end }],
            TouchUpdate::Snapshot,
        );
        c.touch([end], TouchUpdate::Snapshot);
        c.touch([], TouchUpdate::Snapshot);
        let s = c.state.lock().unwrap();
        assert!(!s.stop);
        assert_eq!(s.view, View::Grid);
        assert_eq!(s.grid.first, 0);
    }

    #[test]
    fn trackpad_turns_one_grid_page_per_swipe_and_stops_at_the_edges() {
        use TrackpadMotion::{Boundary, Magnify, Scroll, Swipe};
        use TrackpadPhase::*;

        let (c, _, _) = grid();
        let point = (640, 320);
        let check = |first, focus| {
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Grid);
            assert_eq!((s.grid.first, s.focus), (first, focus));
            assert!(s.browsing.is_none());
        };
        c.trackpad(point, End, Swipe { next: true });
        check(0, 0);
        populate_pages(&c);
        let gap = {
            let mut s = c.state.lock().unwrap();
            s.focus = 4;
            let r = s.grid.cards[0];
            ((r.x + r.width) as u16, (r.y + r.height / 2) as u16)
        };
        c.trackpad(point, End, Swipe { next: false });
        check(0, 4);
        let left = Scroll {
            dx: -300.0,
            dy: 0.0,
        };
        c.trackpad(gap, Begin, Boundary);
        c.trackpad(gap, Begin, left);
        c.trackpad(gap, End, left);
        c.trackpad(gap, End, Swipe { next: true });
        c.trackpad(gap, End, Boundary);
        c.trackpad(gap, Momentum, left);
        check(PAGE, PAGE + 4);
        c.trackpad(point, End, Swipe { next: true });
        check(2 * PAGE, 2 * PAGE + 1);
        c.trackpad(point, End, Swipe { next: true });
        check(2 * PAGE, 2 * PAGE + 1);
        c.trackpad(point, End, Swipe { next: false });
        check(PAGE, PAGE + 1);

        // Pinching a tile after paging must use the visible page's guest.
        let r = c.state.lock().unwrap().grid.cards[0];
        c.trackpad((r.x as u16 + 5, r.y as u16 + 5), Begin, Magnify(0.3));
        let s = c.state.lock().unwrap();
        assert_eq!(s.view, View::Observe(s.guests[PAGE].clone()));
    }

    #[test]
    fn observe_trackpad_swipes_use_finger_motion_across_the_viewer() {
        use TrackpadMotion::Scroll;
        use TrackpadPhase::*;

        let (c, _, _) = grid();
        {
            let mut s = c.state.lock().unwrap();
            s.layout = Some(DisplayLayout::from_rdp((2752, 2064), Some(200)));
            s.view = View::Observe(s.guests[0].clone());
            s.reflow();
        }
        let swipe = |pos, samples: &[(i32, i32)], index: usize| {
            for (i, &(x, y)) in samples.iter().enumerate() {
                let phase = if i == 0 { Begin } else { Update };
                assert!(c.trackpad(
                    pos,
                    phase,
                    Scroll {
                        dx: x.into(),
                        dy: y.into()
                    }
                ));
            }
            assert!(c.trackpad(pos, End, Scroll { dx: 0.0, dy: 0.0 }));
            let coast = if index == 1 { 300.0 } else { -300.0 };
            assert!(c.trackpad(pos, Momentum, Scroll { dx: coast, dy: 0.0 }));
            let s = c.state.lock().unwrap();
            assert_eq!(s.focus, index, "swipe at {pos:?}");
            assert_eq!(s.view, View::Observe(s.guests[index].clone()));
        };
        // Scroll reports from a 2x viewer. The first two start beyond the
        // logical desktop width. The short flick starts over the header.
        swipe(
            (2018, 1229),
            &[
                (-8, 0),
                (-13, 0),
                (-22, 1),
                (-24, 0),
                (-41, 2),
                (-45, 0),
                (-54, 2),
                (-56, 1),
                (-54, 2),
                (-22, 0),
            ],
            1,
        );
        swipe(
            (2079, 1505),
            &[
                (2, 0),
                (13, 1),
                (26, 3),
                (41, 4),
                (47, 5),
                (37, 4),
                (40, 4),
                (48, 3),
                (42, 2),
                (34, 1),
            ],
            0,
        );
        swipe(
            (949, 142),
            &[
                (-2, 0),
                (-7, 0),
                (-8, 1),
                (-8, 1),
                (-6, 1),
                (-7, 0),
                (-9, 1),
                (-9, 0),
                (-7, 0),
            ],
            1,
        );
        swipe((28, 440), &[(31, 0), (29, 2)], 0);
    }

    #[test]
    fn trackpad_browses_on_horizontal_release_only_and_blocks_join_while_loading() {
        use TrackpadMotion::{Boundary, Magnify, Scroll, Swipe};
        use TrackpadPhase::*;

        let (c, _, _) = grid();
        let point = (640, 300);
        c.key(SPACE, true);
        c.key(SPACE, false);
        {
            let mut s = c.state.lock().unwrap();
            s.reflow();
            s.transitioning = false;
        }
        let scroll = |dx, dy| Scroll { dx, dy };
        let left = scroll(-100.0, 5.0);
        for (start, motion, phase) in [
            (left, left, Cancel),
            (left, scroll(-90.0, 100.0), End),
            (scroll(-20.0, 0.0), scroll(-27.0, 0.0), End),
            (left, scroll(95.0, 0.0), End),
        ] {
            c.trackpad(point, Begin, start);
            c.trackpad(point, Update, motion);
            c.trackpad(point, phase, Boundary);
            assert_eq!(c.state.lock().unwrap().focus, 0);
        }
        c.trackpad(point, Begin, left);
        c.trackpad(point, Update, left);
        assert_eq!(c.state.lock().unwrap().focus, 0);
        c.trackpad(point, End, Boundary);
        c.trackpad(point, Momentum, scroll(500.0, 0.0));
        c.trackpad(point, Begin, Magnify(0.5));
        c.trackpad(point, End, Boundary);
        {
            let s = c.state.lock().unwrap();
            assert_eq!(s.view, View::Observe(s.guests[1].clone()));
            assert!(s.browsing.is_some());
        }
        c.trackpad(point, Begin, Magnify(0.1));
        c.state.lock().unwrap().browsing = None;
        c.trackpad(point, End, Magnify(0.3));
        assert!(matches!(c.state.lock().unwrap().view, View::Observe(_)));
        c.trackpad(point, End, Swipe { next: false });
        assert_eq!(c.state.lock().unwrap().focus, 0);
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
        assert!(matches!(&c.state.lock().unwrap().view, View::Open(g) if g.name == "two"));
        assert!(!c.disconnect_requested());
    }

    #[test]
    fn disconnect_click_requires_matching_press_and_release() {
        let (c, a, _) = grid();
        let r = c.state.lock().unwrap().grid.disconnect_rect();
        let (x, y) = ((r.x + r.width / 2) as i32, (r.y + r.height / 2) as i32);
        let (gx, gy) = a.pixel(c.state.lock().unwrap().grid.size);
        c.pointer(x, y, None, None);
        assert!(!c.state.lock().unwrap().grid.disconnect_focused);
        c.pointer(gx, gy, Some(true), None);
        c.pointer(x, y, Some(false), None);
        c.pointer(x, y, Some(true), None);
        c.pointer(gx, gy, None, None);
        c.pointer(x, y, Some(false), None);
        assert!(!c.disconnect_requested());
        c.pointer(x, y, Some(true), None);
        assert!(!c.disconnect_requested());
        c.pointer(x, y, Some(false), None);
        c.key(28, true);
        assert!(c.disconnect_requested());
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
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
            assert_eq!(c.state.lock().unwrap().view, View::Grid);
        }
        assert!(c.touch([a], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Lift(b)));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.touch([b], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Cancel));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.touch([a], TouchUpdate::Snapshot));
        c.state.lock().unwrap().guests[0].supervisor_pid += 1;
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.touch([b], TouchUpdate::Snapshot));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert!(matches!(&c.state.lock().unwrap().view, View::Open(g) if g.name == "two"));
    }

    #[test]
    fn touch_sequences_never_cross_the_zoom_or_reopen_a_guest() {
        let (c, a, b) = grid();
        c.state.lock().unwrap().transitioning = true;
        assert!(c.touch([a], TouchUpdate::Snapshot));
        {
            let mut s = c.state.lock().unwrap();
            s.transitioning = false;
            s.view = View::Open(s.guests[0].clone());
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
            s.reset_after_guest();
            s.transitioning = false;
        }
        assert!(c.touch([a], TouchUpdate::Snapshot));
        assert!(c.touch([], TouchUpdate::Snapshot));
        assert_eq!(c.state.lock().unwrap().view, View::Grid);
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
        attach(&controls);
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
        assert!(!controls.handles_input());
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
        let (controls, _, _) = grid();
        attach(&controls);
        for key in [29, 97, 29, ESC, ESC] {
            assert!(!controls.key(key, true));
            assert!(!controls.key(key, false));
        }
        assert!(!controls.key(ESC, true));
        assert!(!controls.handles_input());
        assert!(controls.key(ESC, false));
        assert!(controls.handles_input());
    }
}
