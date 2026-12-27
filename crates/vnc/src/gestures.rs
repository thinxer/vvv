//! Normalize EventMessage2 before the mux and guest see a gesture.
use apple_screen_sharing::input::{Gesture, ScrollEvent};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Pan,
    Points,
}

#[derive(Default)]
enum Scroll {
    #[default]
    Idle,
    Contact,
    Dragging(Source),
    Ended(Source),
}

#[derive(Default)]
pub(super) struct ViewerGestures {
    scroll: Scroll,
    magnification: f64,
}

impl ViewerGestures {
    // Screen Sharing pairs raw pans (8) with accelerated point scrolls (11).
    // Either begin can arrive first. Forward it immediately, then use a single
    // stream for the drag. A second begin can make Darwin cancel the swipe.
    fn accept(&mut self, source: Source, phase: u32, trackpad: bool) -> bool {
        match phase {
            128 => {
                if matches!(self.scroll, Scroll::Contact) {
                    return false;
                }
                self.scroll = Scroll::Contact;
            }
            1 => {
                if let Scroll::Dragging(first) = self.scroll
                    && first != source
                {
                    // A trackpad applies acceleration itself. The picker and
                    // wheel fallback need the already accelerated points.
                    let preferred = if trackpad {
                        Source::Pan
                    } else {
                        Source::Points
                    };
                    self.scroll = Scroll::Dragging(preferred);
                    return false;
                }
                self.scroll = Scroll::Dragging(source);
            }
            2 | 4 | 8 => {
                match self.scroll {
                    Scroll::Dragging(active) if active != source => return false,
                    Scroll::Ended(_) => return false,
                    _ => {}
                }
                self.scroll = if phase == 2 {
                    Scroll::Dragging(source)
                } else {
                    Scroll::Ended(source)
                };
            }
            _ => {}
        }
        true
    }

    pub(super) fn scroll(&mut self, event: &ScrollEvent, trackpad: bool) -> bool {
        if event.momentum_phase != 0 {
            // After a raw finger lift the guest already owns inertia.
            // Apple sends a new contact for a retouch. Passing the paired
            // wheel tail would also put fingers down on natural decay,
            // which can cancel the next short flick.
            if trackpad && matches!(self.scroll, Scroll::Ended(Source::Pan)) {
                return false;
            }
            self.scroll = Scroll::Ended(Source::Points);
            return true;
        }
        self.accept(Source::Points, event.scroll_phase, trackpad)
    }

    pub(super) fn gesture(&mut self, mut event: Gesture, trackpad: bool) -> Option<Gesture> {
        match &mut event {
            Gesture::GestureScroll { phase, .. } => {
                if !self.accept(Source::Pan, *phase, trackpad) {
                    return None;
                }
            }
            Gesture::Magnify {
                magnification,
                phase,
                mask,
                ..
            } => {
                // Apple sends scale increments, including a possible last
                // increment on lift. The tested iPadOS viewer sent running
                // totals with mask 4. Keep that compatibility case narrow.
                if *phase == 1 {
                    self.magnification = 0.0;
                }
                if *mask != 4 && *phase != 8 && magnification.is_finite() {
                    let scale = (1.0 + self.magnification) * (1.0 + *magnification);
                    self.magnification = scale.clamp(0.1, 4.0) - 1.0;
                    *magnification = self.magnification;
                }
                if matches!(*phase, 4 | 8) {
                    self.magnification = 0.0;
                }
            }
            Gesture::Begin { .. } | Gesture::End { .. } => *self = Self::default(),
            _ => {}
        }
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pan(phase: u32) -> Gesture {
        Gesture::GestureScroll {
            dx: 1.0,
            dy: 16.0,
            dz: 0.0,
            natural: true,
            phase,
            mask: 0,
            x: 12,
            y: 34,
        }
    }

    fn points(scroll_phase: u32) -> ScrollEvent {
        ScrollEvent {
            flags: 6,
            scroll_phase,
            point_y: if matches!(scroll_phase, 1 | 2) { 5 } else { 0 },
            ..Default::default()
        }
    }

    #[test]
    fn paired_streams_forward_one_begin_one_motion_per_sample_and_one_lift() {
        for trackpad in [true, false] {
            for pan_first in [true, false] {
                let mut viewer = ViewerGestures::default();
                for phase in [128, 1, 2, 2, 4] {
                    let sample = pan(phase);
                    let (raw, point) = if pan_first {
                        let raw = viewer.gesture(sample, trackpad).is_some();
                        (raw, viewer.scroll(&points(phase), trackpad))
                    } else {
                        let point = viewer.scroll(&points(phase), trackpad);
                        (viewer.gesture(sample, trackpad).is_some(), point)
                    };
                    assert_ne!(raw, point);
                    assert_eq!(
                        raw,
                        if matches!(phase, 128 | 1) {
                            pan_first
                        } else {
                            trackpad
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn a_second_begin_can_arrive_after_an_update_and_a_lift_can_arrive_late() {
        let mut viewer = ViewerGestures::default();
        assert!(viewer.scroll(&points(1), true));
        assert!(viewer.scroll(&points(2), true));
        assert!(viewer.gesture(pan(1), true).is_none());
        assert!(!viewer.scroll(&points(2), true));
        assert_eq!(viewer.gesture(pan(2), true), Some(pan(2)));
        assert_eq!(viewer.gesture(pan(4), true), Some(pan(4)));
        assert!(!viewer.scroll(&points(4), true));
    }

    #[test]
    fn only_a_completed_raw_drag_replaces_the_paired_wheel_tail() {
        for (trackpad, paired) in [(true, true), (true, false), (false, true)] {
            let mut viewer = ViewerGestures::default();
            for phase in [1, 2, 4] {
                viewer.scroll(&points(phase), trackpad);
                if paired {
                    viewer.gesture(pan(phase), trackpad);
                }
            }
            for momentum_phase in [1, 2, 3] {
                let event = ScrollEvent {
                    momentum_phase,
                    ..Default::default()
                };
                assert_eq!(viewer.scroll(&event, trackpad), !(trackpad && paired));
            }
            assert_eq!(viewer.gesture(pan(128), trackpad), Some(pan(128)));
            assert!(!viewer.scroll(&points(128), trackpad));
        }
    }

    #[test]
    fn single_streams_keep_all_samples_and_independent_detents() {
        let mut viewer = ViewerGestures::default();
        let wheel = ScrollEvent {
            lines_y: 1,
            ..Default::default()
        };
        for phase in [128, 8, 1, 2, 4, 1, 4] {
            assert!(viewer.scroll(&points(phase), true));
            assert!(viewer.scroll(&wheel, true));
        }
        for phase in [128, 8, 1, 2, 4, 1, 4, 0] {
            assert_eq!(viewer.gesture(pan(phase), false), Some(pan(phase)));
            assert!(viewer.scroll(&wheel, false));
        }
    }

    fn pinch(magnification: f64, phase: u64, mask: u64) -> Gesture {
        Gesture::Magnify {
            magnification,
            phase,
            mask,
            x: 12,
            y: 34,
        }
    }

    #[test]
    fn screen_sharing_compounds_pinch_increments_and_resets_between_gestures() {
        let mut viewer = ViewerGestures::default();
        for (delta, phase, total) in [
            (0.25, 1, 0.25),
            (0.25, 2, 0.5625),
            (-0.5, 4, -0.21875),
            (-0.5, 1, -0.5),
            (0.0, 8, 0.0),
            (0.125, 2, 0.125),
            (0.25, 1, 0.25),
        ] {
            assert_eq!(
                viewer.gesture(pinch(delta, phase, 0), true),
                Some(pinch(total, phase, 0))
            );
        }
    }

    #[test]
    fn preserve_cumulative_mask_four_magnification() {
        let mut viewer = ViewerGestures::default();
        for (total, phase) in [(0.25, 1), (0.25, 2), (0.5, 2), (0.0, 4)] {
            let event = pinch(total, phase, 4);
            assert_eq!(viewer.gesture(event, true), Some(event));
        }
    }
}
