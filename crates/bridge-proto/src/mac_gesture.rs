//! Typed indirect gestures. Only the VMM constructs serialized HID events.

/// Use a distinct name so a mismatched bridge cannot send raw contact reports.
pub const SOCKET_NAME: &str = "virtual-trackpad.sock";

/// One little-endian record per sample. Bytes 0..3 hold kind, phase and
/// momentum, 3..8 are reserved, and 8..16 carry two point deltas or one
/// incremental transform. Phase values follow Screen Sharing EventMessage2.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MacGesture {
    Scroll {
        phase: u8,
        momentum: u8,
        x: i32,
        y: i32,
    },
    Magnify {
        phase: u8,
        delta: f64,
    },
    Rotate {
        phase: u8,
        degrees: f64,
    },
}

impl MacGesture {
    pub const SIZE: usize = 16;

    pub fn to_le_bytes(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        match self {
            Self::Scroll {
                phase,
                momentum,
                x,
                y,
            } => {
                bytes[..3].copy_from_slice(&[1, phase, momentum]);
                bytes[8..12].copy_from_slice(&x.to_le_bytes());
                bytes[12..].copy_from_slice(&y.to_le_bytes());
            }
            Self::Magnify { phase, delta } => {
                bytes[..2].copy_from_slice(&[2, phase]);
                bytes[8..].copy_from_slice(&delta.to_le_bytes());
            }
            Self::Rotate { phase, degrees } => {
                bytes[..2].copy_from_slice(&[3, phase]);
                bytes[8..].copy_from_slice(&degrees.to_le_bytes());
            }
        }
        bytes
    }

    pub fn is_valid(self) -> bool {
        match self {
            // Finger and momentum phases are mutually exclusive.
            Self::Scroll {
                phase, momentum, ..
            } => {
                matches!((phase, momentum), (1 | 2 | 4 | 8 | 128, 0) | (0, 1..=3))
            }
            Self::Magnify { phase, delta }
            | Self::Rotate {
                phase,
                degrees: delta,
            } => matches!(phase, 0 | 1 | 2 | 4 | 8 | 128) && delta.is_finite(),
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().ok()?;
        let (kind, phase, momentum) = (bytes[0], bytes[1], bytes[2]);
        if bytes[3..8] != [0; 5] || (kind != 1 && momentum != 0) {
            return None;
        }
        let event = match kind {
            1 => Self::Scroll {
                phase,
                momentum,
                x: i32::from_le_bytes(bytes[8..12].try_into().ok()?),
                y: i32::from_le_bytes(bytes[12..].try_into().ok()?),
            },
            2 => Self::Magnify {
                phase,
                delta: f64::from_le_bytes(bytes[8..].try_into().ok()?),
            },
            3 => Self::Rotate {
                phase,
                degrees: f64::from_le_bytes(bytes[8..].try_into().ok()?),
            },
            _ => return None,
        };
        event.is_valid().then_some(event)
    }
}

/// A viewer can lose control without its streamer disconnecting. Track
/// outstanding phases at both boundaries so either can release the guest.
#[derive(Default)]
pub struct ActiveMacGestures {
    scroll_end: Option<MacGesture>,
    magnifying: bool,
    rotating: bool,
}

impl ActiveMacGestures {
    pub fn observe(&mut self, event: MacGesture) {
        match event {
            MacGesture::Scroll {
                phase, momentum, ..
            } => {
                self.scroll_end = match (phase, momentum) {
                    (4 | 8, _) | (_, 3) => None,
                    (_, 1 | 2) => Some(MacGesture::Scroll {
                        phase: 0,
                        momentum: 3,
                        x: 0,
                        y: 0,
                    }),
                    _ => Some(MacGesture::Scroll {
                        phase: 8,
                        momentum: 0,
                        x: 0,
                        y: 0,
                    }),
                };
            }
            MacGesture::Magnify { phase, .. } => self.magnifying = matches!(phase, 1 | 2 | 128),
            MacGesture::Rotate { phase, .. } => self.rotating = matches!(phase, 1 | 2 | 128),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.scroll_end.is_none() && !self.magnifying && !self.rotating
    }

    pub fn release(self) -> impl Iterator<Item = MacGesture> {
        [
            self.scroll_end,
            self.magnifying.then_some(MacGesture::Magnify {
                phase: 8,
                delta: 0.0,
            }),
            self.rotating.then_some(MacGesture::Rotate {
                phase: 8,
                degrees: 0.0,
            }),
        ]
        .into_iter()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::MacGesture::*;
    use super::*;

    #[test]
    fn release_only_unfinished_gestures() {
        let mut active = ActiveMacGestures::default();
        active.observe(Scroll {
            phase: 1,
            momentum: 0,
            x: 0,
            y: 3,
        });
        active.observe(Magnify {
            phase: 1,
            delta: 0.1,
        });
        active.observe(Rotate {
            phase: 1,
            degrees: -10.0,
        });
        active.observe(Magnify {
            phase: 4,
            delta: 0.0,
        });
        assert_eq!(
            active.release().collect::<Vec<_>>(),
            [
                Scroll {
                    phase: 8,
                    momentum: 0,
                    x: 0,
                    y: 0
                },
                Rotate {
                    phase: 8,
                    degrees: 0.0
                },
            ]
        );
    }

    #[test]
    fn direct_gestures_have_distinct_contact_and_momentum_phases() {
        for ev in [
            Scroll {
                phase: 128,
                momentum: 0,
                x: 0,
                y: 0,
            },
            Scroll {
                phase: 0,
                momentum: 1,
                x: -2,
                y: 3,
            },
            Magnify {
                phase: 4,
                delta: -0.01,
            },
            Rotate {
                phase: 2,
                degrees: -30.5,
            },
        ] {
            assert_eq!(MacGesture::decode(&ev.to_le_bytes()), Some(ev));
        }
        for ev in [
            Scroll {
                phase: 4,
                momentum: 1,
                x: 0,
                y: 0,
            },
            Scroll {
                phase: 0,
                momentum: 4,
                x: 0,
                y: 0,
            },
            Magnify {
                phase: 1,
                delta: f64::NAN,
            },
            Rotate {
                phase: 17,
                degrees: 0.0,
            },
        ] {
            assert_eq!(MacGesture::decode(&ev.to_le_bytes()), None);
        }
        let mut packet = Magnify {
            phase: 1,
            delta: 0.2,
        }
        .to_le_bytes();
        for offset in [0, 2, 3, 7] {
            let saved = packet[offset];
            packet[offset] = 255;
            assert!(MacGesture::decode(&packet).is_none());
            packet[offset] = saved;
        }
        assert!(MacGesture::decode(&[0; 8]).is_none());
    }
}
