//! Protocol-agnostic `streamer.sock` client, scanout state, cursor decoder, clipboard, and seat sync.
pub mod capture;
pub mod client;
pub mod clipboard;
mod compositor;
pub mod cursor;
pub mod desktop;
pub mod resize;
pub mod session;
mod touch;
pub mod virtio_input;

pub use capture::Capture;
pub use client::{BridgeClient, BridgeEvent, GestureRoute, InputSender};
pub use clipboard::{ClipboardEvent, ClipboardHub};
pub use compositor::Viewport;
pub use desktop::{DesktopOutput, Screen, start_view_updates};
pub use resize::GuestDisplay;
pub use session::{Viewer, ViewerSeat, Views};
pub use touch::{TouchContact, TouchDevice};
pub use virtio_input::VirtioInput;
pub use vvv_bridge_proto::mac_gesture::{ActiveMacGestures, MacGesture};
pub use vvv_bridge_proto::{
    ClipboardFormat, InputDevice, MAX_CLIPBOARD_PAYLOAD, VirtioInputEvent,
    input::{
        ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, ABS_X, ABS_Y,
        BTN_TOUCH, ScrollPhase, TrackpadTransform,
    },
};
