//! Protocol-agnostic `streamer.sock` client, scanout state, cursor decoder, and seat sync.
pub mod capture;
pub mod cursor;
pub mod desktop;
pub mod resize;
pub mod virtio_input;

pub use capture::Capture;
pub use desktop::{DesktopOutput, Screen, start_view_updates};
pub use resize::GuestDisplay;
pub use virtio_input::VirtioInput;
