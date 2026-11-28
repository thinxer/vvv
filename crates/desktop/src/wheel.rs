//! Linux high-resolution wheel reports and their legacy detent companions.
#[derive(Default)]
pub struct Wheel {
    horizontal: i32,
    vertical: i32,
}

impl Wheel {
    /// Positive x moves right and positive y moves up. One detent is 120 units.
    pub fn report(&mut self, x: i32, y: i32, mut emit: impl FnMut(u16, u16, i32)) {
        for (delta, remainder, fine, coarse) in [
            (x, &mut self.horizontal, 12, 6),
            (y, &mut self.vertical, 11, 8),
        ] {
            if delta == 0 {
                continue;
            }
            emit(2, fine, delta);
            let total = i64::from(*remainder) + i64::from(delta);
            *remainder = (total % 120) as i32;
            let steps = (total / 120) as i32;
            if steps != 0 {
                emit(2, coarse, steps);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fine_motion_accumulates_independently_and_reverses() {
        let mut wheel = Wheel::default();
        let mut report = |x, y| {
            let mut events = Vec::new();
            wheel.report(x, y, |kind, code, value| events.push((kind, code, value)));
            events
        };
        assert_eq!(report(119, -8), [(2, 12, 119), (2, 11, -8)]);
        assert_eq!(report(-9, -112), [(2, 12, -9), (2, 11, -112), (2, 8, -1)]);
        assert_eq!(report(250, 0), [(2, 12, 250), (2, 6, 3)]);
        assert!(report(0, 0).is_empty());
    }
}
