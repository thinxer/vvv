//! Reusable pure-Rust TLS-only RDP server built over IronRDP's sans-IO crates.
pub mod acceptor;
pub mod capabilities;
pub mod display;
mod encoder;
pub mod error;
mod framing;
pub mod input;
pub mod server;

pub use acceptor::{AcceptedSession, Acceptor, ConnectionInfo, DesktopSize, StepOutcome};
pub use capabilities::DEFAULT_MAX_REQUEST_SIZE;
pub use display::{
    BitmapUpdate, ColorPointer, DisplayHandler, DisplayUpdate, DisplayUpdates, LargePointer,
    PixelFormat, PointerPositionAttribute, RgbaPointer,
};
pub use error::{Error, Result};
pub use input::{InputHandler, KeyboardEvent, MouseButton, MouseEvent};
pub use ironrdp_dvc::{DvcMessage, DvcServerProcessor};
pub use ironrdp_pdu::gcc::ChannelName;
pub use ironrdp_pdu::input::fast_path::SynchronizeFlags;
pub use ironrdp_svc::{SvcEncode, SvcMessage, SvcProcessor, SvcServerProcessor};
pub use server::{ChannelRegistry, ChannelSender, ServerConfig, SessionContext, serve_connection};

#[cfg(test)]
mod tests;
