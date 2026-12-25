use super::{Controls, Guest, PINCH_IN, PINCH_OUT, Pick, State, Swipe, Touch, View};
use crate::grid::{Hints, PAGE, Target};

// Trackpads report relative motion in points, independent of the viewer width.
const SWIPE_POINTS: u16 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackpadPhase {
    Begin,
    Update,
    End,
    Cancel,
    Momentum,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrackpadMotion {
    /// A boundary around an entire gesture, which can contain phased motions.
    Boundary,
    /// Fractional change in scale since the start of this pinch.
    Magnify(f64),
    /// Displacement in desktop points. Negative X moves the picture left.
    Scroll {
        dx: f64,
        dy: f64,
    },
    Swipe {
        next: bool,
    },
}

#[derive(Default)]
pub(super) struct Trackpad {
    grouped: bool,
    sequence: Sequence,
}

#[derive(Default)]
enum Sequence {
    #[default]
    Idle,
    // Keep ownership until lift even if no report arrives during guest exit.
    Guest,
    Tracking {
        card: Option<Guest>,
        can_swipe: bool,
        dx: f64,
        dy: f64,
    },
    // A view change can finish before the fingers lift.
    Consumed,
    // Momentum can follow the end of a scroll.
    Finished,
}

impl Trackpad {
    pub(super) fn cancel(&mut self) {
        if matches!(self.sequence, Sequence::Tracking { .. } | Sequence::Guest) {
            self.sequence = Sequence::Consumed;
        }
    }
}

impl Sequence {
    fn start(s: &State, (x, y): (u16, u16)) -> Self {
        let (w, h) = s.size();
        if x >= w || y >= h || s.grid.size != (w, h) {
            return Self::Consumed;
        }
        let (card, can_swipe) = match &s.view {
            View::Grid => {
                // Swipes can start between tiles. A pinch needs an actual tile.
                let card = match s.pick_at(x.into(), y.into()) {
                    Some(Pick::Card(_, guest)) => Some(guest),
                    Some(Pick::Control(_)) => return Self::Consumed,
                    None => None,
                };
                (card, s.guests.len() > PAGE)
            }
            // Observe has a single target. An indirect swipe can start with the
            // pointer anywhere, even while a new preview is still loading.
            View::Observe(_) => (s.ready_preview(), true),
            View::Open(_) => return Self::Consumed,
        };
        Self::Tracking {
            card,
            can_swipe,
            dx: 0.0,
            dy: 0.0,
        }
    }
}

impl State {
    fn guest_owns_trackpad(&self) -> bool {
        self.attached().is_some()
            && matches!(self.trackpad.sequence, Sequence::Idle | Sequence::Guest)
    }

    fn trackpad_motion(&mut self, phase: TrackpadPhase, motion: TrackpadMotion) -> bool {
        let Sequence::Tracking {
            card,
            can_swipe,
            dx,
            dy,
        } = &mut self.trackpad.sequence
        else {
            return false;
        };
        match motion {
            TrackpadMotion::Magnify(amount) => {
                if !amount.is_finite() {
                    self.trackpad.sequence = Sequence::Consumed;
                    return false;
                }
                if amount >= PINCH_OUT {
                    let card = card.take();
                    self.trackpad.sequence = Sequence::Consumed;
                    return self.pinch_out(card);
                }
                return amount <= PINCH_IN && self.pinch_in();
            }
            TrackpadMotion::Scroll { dx: x, dy: y } => {
                *dx += x;
                *dy += y;
            }
            _ => {}
        }
        if !dx.is_finite() || !dy.is_finite() {
            self.trackpad.sequence = Sequence::Consumed;
            return false;
        }
        if !*can_swipe || phase != TrackpadPhase::End {
            return false;
        }
        let next = match motion {
            TrackpadMotion::Swipe { next } => next,
            _ => match Swipe::horizontal(*dx, *dy, SWIPE_POINTS) {
                Some(target) => target == Target::Next,
                None => return false,
            },
        };
        if self.view == View::Grid {
            let focus = self.page_focus(next);
            if focus / PAGE == self.focus / PAGE {
                return false;
            }
            self.focus = focus;
            self.grid.hovered = None;
            self.grid.disconnect_focused = false;
            self.reflow();
        } else {
            self.browse(next);
        }
        true
    }
}

impl Controls {
    /// Positions are framebuffer pixels. Return true for the whole sequence
    /// if it began in the picker.
    pub fn trackpad(
        &self,
        position: (u16, u16),
        phase: TrackpadPhase,
        motion: TrackpadMotion,
    ) -> bool {
        use TrackpadPhase::*;
        let mut s = self.state.lock().unwrap();
        s.taps.interrupt();
        if phase == Momentum {
            return !s.guest_owns_trackpad();
        }
        // Some clients wrap one or more phased motions in a single Begin/End.
        // Only the outer begin can rearm navigation or change the original tile.
        let boundary = motion == TrackpadMotion::Boundary;
        if phase == Begin && (boundary || !s.trackpad.grouped) {
            s.trackpad = Trackpad::default();
        }
        if matches!(s.trackpad.sequence, Sequence::Finished) {
            if matches!(phase, End | Cancel) && !matches!(motion, TrackpadMotion::Swipe { .. }) {
                return true;
            }
            s.trackpad.sequence = Sequence::Idle;
        }
        if boundary {
            s.trackpad.grouped = phase == Begin;
        }
        let finished = matches!(phase, End | Cancel) && !s.trackpad.grouped;
        if s.guest_owns_trackpad() {
            s.trackpad.sequence = if finished {
                Sequence::Idle
            } else {
                Sequence::Guest
            };
            return false;
        }
        if phase == Cancel
            || s.stop
            || s.transitioning
            || !matches!(s.touch, Touch::Idle)
            || s.buttons != [false; 2]
        {
            s.trackpad.sequence = Sequence::Consumed;
        }
        if matches!(s.trackpad.sequence, Sequence::Idle) {
            s.trackpad.sequence = Sequence::start(&s, position);
            if s.grid.hints != Hints::Trackpad {
                s.grid.hints = Hints::Trackpad;
                self.notify(&mut s);
            }
        }
        if s.trackpad_motion(phase, motion) {
            self.notify(&mut s);
        }
        if matches!(phase, End | Cancel) {
            s.trackpad.sequence = if finished {
                Sequence::Finished
            } else {
                Sequence::Consumed
            };
        }
        true
    }
}
