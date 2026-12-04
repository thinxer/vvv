//! Shared Linux virtio-input 8-byte wire event encoding and evdev constants.

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;

pub const SYN_REPORT: u16 = 0;
pub const REL_X: u16 = 0;
pub const REL_Y: u16 = 1;
pub const REL_HWHEEL: u16 = 6;
pub const REL_WHEEL: u16 = 8;
pub const REL_WHEEL_HI_RES: u16 = 11;
pub const REL_HWHEEL_HI_RES: u16 = 12;

pub const ABS_X: u16 = 0;
pub const ABS_Y: u16 = 1;
pub const ABS_Z: u16 = 2;
pub const ABS_RX: u16 = 3;
pub const ABS_RY: u16 = 4;
pub const ABS_RZ: u16 = 5;

pub const KEY_POWER: u16 = 116;

pub const BTN_SOUTH: u16 = 304;
pub const BTN_EAST: u16 = 305;
pub const BTN_NORTH: u16 = 307;
pub const BTN_WEST: u16 = 308;
pub const BTN_TL: u16 = 310;
pub const BTN_TR: u16 = 311;
pub const BTN_SELECT: u16 = 314;
pub const BTN_START: u16 = 315;
pub const BTN_MODE: u16 = 316;
pub const BTN_THUMBL: u16 = 317;
pub const BTN_THUMBR: u16 = 318;
pub const BTN_DPAD_UP: u16 = 544;
pub const BTN_DPAD_DOWN: u16 = 545;
pub const BTN_DPAD_LEFT: u16 = 546;
pub const BTN_DPAD_RIGHT: u16 = 547;

/// One 8-byte little-endian `virtio_input_event` (`type`, `code`, `value`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtioInputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

impl VirtioInputEvent {
    pub const WIRE_SIZE: usize = 8;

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
