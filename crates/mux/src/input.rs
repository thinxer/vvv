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
use vvv_desktop::DisplayLayout;

const ESC: u16 = 1;
const TAP: Duration = Duration::from_millis(350);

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
    click: Option<Guest>,
    button: bool,
}

impl State {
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
        self.grid = Grid::new(self.size(), self.guests.len(), self.focus);
    }

    fn navigate(&mut self, key: u16) {
        let n = self.guests.len();
        if n == 0 {
            return;
        }
        let cols = self.grid.cols;
        let choose = match key {
            105 => {
                self.focus = self.focus.saturating_sub(1);
                None
            }
            106 => {
                self.focus = (self.focus + 1).min(n - 1);
                None
            }
            103 => {
                self.focus = self.focus.saturating_sub(cols);
                None
            }
            108 => {
                self.focus = (self.focus + cols).min(n - 1);
                None
            }
            104 => {
                self.focus = self.focus.saturating_sub(PAGE);
                None
            }
            109 => {
                self.focus = (self.focus + PAGE).min(n - 1);
                None
            }
            28 | 96 => self.guests.get(self.focus).cloned(),
            2..=10 => self
                .guests
                .get(self.grid.first + usize::from(key - 2))
                .cloned(),
            _ => None,
        };
        self.reflow();
        self.target = choose;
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
                s.active = false;
                s.transitioning = true;
                s.target = None;
                self.notify(&mut s);
                return true;
            }
            return false;
        }
        if down {
            s.consumed.insert(code);
            if !s.transitioning && s.target.is_none() {
                s.navigate(code);
                self.notify(&mut s);
            }
        }
        true
    }

    /// The left button selects on release over the same named guest. There
    /// is deliberately no pointer gesture to leave an attached guest.
    pub fn pointer(&self, x: i32, y: i32, left: Option<bool>) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.active {
            if left == Some(true) {
                s.taps.interrupt()
            }
            return false;
        }
        if s.transitioning || s.target.is_some() {
            return true;
        }
        let hit = s.grid.hit(x, y);
        if let Some(index) = hit
            && index != s.focus
        {
            s.focus = index;
            self.notify(&mut s);
        }
        if let Some(down) = left
            && down != s.button
        {
            s.button = down;
            let guest = hit.and_then(|i| s.guests.get(i).cloned());
            if down {
                s.click = guest;
            } else if s.click.take() == guest && guest.is_some() && s.target.is_none() {
                s.target = guest;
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
        s.click = None;
        s.button = false;
        s.taps = Taps::default();
        s.consumed.clear();
    }

    /// Keep the preferred canvas while the guest is detached. The Apple
    /// display reply must describe a frame that's already available.
    pub fn layout(&self, layout: DisplayLayout) -> Option<DisplayLayout> {
        let mut s = self.state.lock().unwrap();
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
