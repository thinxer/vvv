use ironrdp_pdu::input::fast_path::{self, SynchronizeFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_pdu::input::mouse_rel::PointerRelFlags;
use ironrdp_pdu::input::mouse_x::PointerXFlags;
use ironrdp_pdu::input::sync::SyncToggleFlags;
use ironrdp_pdu::input::{MousePdu, MouseRelPdu, MouseXPdu, scan_code, unicode};

/// Keyboard event decoded from an RDP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardEvent {
    Pressed { code: u8, extended: bool },
    Released { code: u8, extended: bool },
    UnicodePressed(u16),
    UnicodeReleased(u16),
    Synchronize(SynchronizeFlags),
}

/// Mouse button identity carried by pointer events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Mouse event decoded from an RDP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MouseEvent {
    Move {
        x: u16,
        y: u16,
    },
    Button {
        x: u16,
        y: u16,
        button: MouseButton,
        pressed: bool,
    },
    ButtonRel {
        x: i32,
        y: i32,
        button: MouseButton,
        pressed: bool,
    },
    VerticalScroll {
        value: i16,
    },
    HorizontalScroll {
        value: i16,
    },
    RelMove {
        x: i32,
        y: i32,
    },
}

/// Consumer callback interface for decoded RDP keyboard and mouse input.
pub trait InputHandler: Send {
    /// Has an input action requested a graceful end to this connection?
    fn disconnect_requested(&self) -> bool {
        false
    }

    fn keyboard(&mut self, event: KeyboardEvent);
    fn mouse(&mut self, event: MouseEvent);
}

impl From<(u8, fast_path::KeyboardFlags)> for KeyboardEvent {
    fn from((key, flags): (u8, fast_path::KeyboardFlags)) -> Self {
        let extended = flags.contains(fast_path::KeyboardFlags::EXTENDED);
        if flags.contains(fast_path::KeyboardFlags::RELEASE) {
            Self::Released {
                code: key,
                extended,
            }
        } else {
            Self::Pressed {
                code: key,
                extended,
            }
        }
    }
}

impl From<(u16, fast_path::KeyboardFlags)> for KeyboardEvent {
    fn from((key, flags): (u16, fast_path::KeyboardFlags)) -> Self {
        if flags.contains(fast_path::KeyboardFlags::RELEASE) {
            Self::UnicodeReleased(key)
        } else {
            Self::UnicodePressed(key)
        }
    }
}

impl From<(u16, scan_code::KeyboardFlags)> for KeyboardEvent {
    fn from((key, flags): (u16, scan_code::KeyboardFlags)) -> Self {
        let extended = flags.contains(scan_code::KeyboardFlags::EXTENDED);
        let code = key as u8;
        if flags.contains(scan_code::KeyboardFlags::RELEASE) {
            Self::Released { code, extended }
        } else {
            Self::Pressed { code, extended }
        }
    }
}

impl From<(u16, unicode::KeyboardFlags)> for KeyboardEvent {
    fn from((key, flags): (u16, unicode::KeyboardFlags)) -> Self {
        if flags.contains(unicode::KeyboardFlags::RELEASE) {
            Self::UnicodeReleased(key)
        } else {
            Self::UnicodePressed(key)
        }
    }
}

impl From<SynchronizeFlags> for KeyboardEvent {
    fn from(value: SynchronizeFlags) -> Self {
        Self::Synchronize(value)
    }
}

impl From<SyncToggleFlags> for KeyboardEvent {
    fn from(value: SyncToggleFlags) -> Self {
        Self::Synchronize(SynchronizeFlags::from_bits_retain(value.bits() as u8))
    }
}

impl From<MousePdu> for MouseEvent {
    fn from(value: MousePdu) -> Self {
        let x = value.x_position;
        let y = value.y_position;
        let pressed = value.flags.contains(PointerFlags::DOWN);

        if value.flags.contains(PointerFlags::VERTICAL_WHEEL) {
            Self::VerticalScroll {
                value: value.number_of_wheel_rotation_units,
            }
        } else if value.flags.contains(PointerFlags::HORIZONTAL_WHEEL) {
            Self::HorizontalScroll {
                value: value.number_of_wheel_rotation_units,
            }
        } else if value.flags.contains(PointerFlags::LEFT_BUTTON) {
            Self::Button {
                x,
                y,
                button: MouseButton::Left,
                pressed,
            }
        } else if value.flags.contains(PointerFlags::RIGHT_BUTTON) {
            Self::Button {
                x,
                y,
                button: MouseButton::Right,
                pressed,
            }
        } else if value.flags.contains(PointerFlags::MIDDLE_BUTTON_OR_WHEEL) {
            Self::Button {
                x,
                y,
                button: MouseButton::Middle,
                pressed,
            }
        } else {
            Self::Move { x, y }
        }
    }
}

impl From<MouseXPdu> for MouseEvent {
    fn from(value: MouseXPdu) -> Self {
        let x = value.x_position;
        let y = value.y_position;
        let pressed = value.flags.contains(PointerXFlags::DOWN);

        if value.flags.contains(PointerXFlags::BUTTON1) {
            Self::Button {
                x,
                y,
                button: MouseButton::X1,
                pressed,
            }
        } else if value.flags.contains(PointerXFlags::BUTTON2) {
            Self::Button {
                x,
                y,
                button: MouseButton::X2,
                pressed,
            }
        } else {
            Self::Move { x, y }
        }
    }
}

impl From<MouseRelPdu> for MouseEvent {
    fn from(value: MouseRelPdu) -> Self {
        let x = value.x_delta.into();
        let y = value.y_delta.into();
        let pressed = value.flags.contains(PointerRelFlags::DOWN);

        if value.flags.contains(PointerRelFlags::BUTTON1) {
            Self::ButtonRel {
                x,
                y,
                button: MouseButton::Left,
                pressed,
            }
        } else if value.flags.contains(PointerRelFlags::BUTTON2) {
            Self::ButtonRel {
                x,
                y,
                button: MouseButton::Right,
                pressed,
            }
        } else if value.flags.contains(PointerRelFlags::BUTTON3) {
            Self::ButtonRel {
                x,
                y,
                button: MouseButton::Middle,
                pressed,
            }
        } else if value.flags.contains(PointerRelFlags::XBUTTON1) {
            Self::ButtonRel {
                x,
                y,
                button: MouseButton::X1,
                pressed,
            }
        } else if value.flags.contains(PointerRelFlags::XBUTTON2) {
            Self::ButtonRel {
                x,
                y,
                button: MouseButton::X2,
                pressed,
            }
        } else {
            Self::RelMove { x, y }
        }
    }
}
