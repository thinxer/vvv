//! Shared Linux virtio-input 8-byte wire event encoding and evdev constants.

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;

pub const SYN_REPORT: u16 = 0;
pub const REL_X: u16 = 0;
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;

pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

/// Number of protocol B contact slots on the bridge touchscreen.
pub const MT_SLOTS: usize = 11;

pub const KEY_POWER: u16 = 116;

pub const BTN_SOUTH: u16 = 304;
pub const BTN_TOUCH: u16 = 0x14a;

/// One absolute trackpad update since gesture start, in little-endian floats.
/// A zero scale releases the pair. Never send this payload to a virtio device.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackpadTransform {
    pub scale: f32,
    pub rotation_degrees: f32,
}

impl TrackpadTransform {
    pub const END: Self = Self {
        scale: 0.0,
        rotation_degrees: 0.0,
    };

    pub fn to_le_bytes(self) -> [u8; 8] {
        let mut out = [0; 8];
        out[..4].copy_from_slice(&self.scale.to_le_bytes());
        out[4..].copy_from_slice(&self.rotation_degrees.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let scale = f32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
        let rotation_degrees = f32::from_le_bytes(bytes[4..].try_into().ok()?);
        (scale.is_finite() && scale >= 0.0 && rotation_degrees.is_finite()).then_some(Self {
            scale,
            rotation_degrees,
        })
    }
}

/// Optional second MSC_GESTURE after SCROLL_GESTURE. The wheel payload
/// remains usable by bridges and devices that do not understand phases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum ScrollPhase {
    Begin = 2,
    Update = 3,
    End = 4,
    Cancel = 5,
    Momentum = 6,
    MomentumEnd = 7,
}

impl ScrollPhase {
    pub const fn marker(self) -> VirtioInputEvent {
        VirtioInputEvent::new(4, 2, self as i32)
    }

    pub fn split(report: &[u8]) -> (Option<Self>, &[u8]) {
        let Some(first) = iter_events(report).next() else {
            return (None, report);
        };
        for phase in [
            Self::Begin,
            Self::Update,
            Self::End,
            Self::Cancel,
            Self::Momentum,
            Self::MomentumEnd,
        ] {
            if first == phase.marker() {
                return (Some(phase), &report[VirtioInputEvent::WIRE_SIZE..]);
            }
        }
        (None, report)
    }
}

/// One 8-byte little-endian `virtio_input_event` (`type`, `code`, `value`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub const WIRE_SIZE: usize = 8;

    /// EV_MSC / MSC_GESTURE prefix for a continuous scroll report on the tablet.
    /// A 15-point sample and a physical wheel click can have identical REL events.
    /// Linux consumes the wheel events directly. VMApple uses the hint to
    /// select the virtual trackpad for unphased precision scrolling.
    pub const SCROLL_GESTURE: Self = Self::new(4, 2, 1);

    pub const SYN: Self = Self {
        kind: EV_SYN,
        code: SYN_REPORT,
        value: 0,
    };

    pub const fn new(kind: u16, code: u16, value: i32) -> Self {
        Self { kind, code, value }
    }

    pub const fn key(code: u16, down: bool) -> Self {
        Self {
            kind: EV_KEY,
            code,
            value: if down { 1 } else { 0 },
        }
    }

    pub const fn abs(code: u16, value: i32) -> Self {
        Self {
            kind: EV_ABS,
            code,
            value,
        }
    }

    pub const fn rel(code: u16, value: i32) -> Self {
        Self {
            kind: EV_REL,
            code,
            value,
        }
    }

    pub fn to_le_bytes(self) -> [u8; Self::WIRE_SIZE] {
        let mut out = [0u8; Self::WIRE_SIZE];
        out[0..2].copy_from_slice(&self.kind.to_le_bytes());
        out[2..4].copy_from_slice(&self.code.to_le_bytes());
        out[4..8].copy_from_slice(&self.value.to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: [u8; Self::WIRE_SIZE]) -> Self {
        Self {
            kind: u16::from_le_bytes([bytes[0], bytes[1]]),
            code: u16::from_le_bytes([bytes[2], bytes[3]]),
            value: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }
}

/// Encode events followed by a trailing `SYN_REPORT` into a virtio-input packet.
pub fn encode_report(events: &[VirtioInputEvent]) -> Vec<u8> {
    let mut out = Vec::with_capacity((events.len() + 1) * VirtioInputEvent::WIRE_SIZE);
    for event in events {
        out.extend_from_slice(&event.to_le_bytes());
    }
    out.extend_from_slice(&VirtioInputEvent::SYN.to_le_bytes());
    out
}

/// Iterate over 8-byte little-endian `VirtioInputEvent` records in `payload`.
pub fn iter_events(payload: &[u8]) -> impl Iterator<Item = VirtioInputEvent> + '_ {
    payload
        .chunks_exact(VirtioInputEvent::WIRE_SIZE)
        .map(|chunk| VirtioInputEvent::from_le_bytes(chunk.try_into().unwrap()))
}
