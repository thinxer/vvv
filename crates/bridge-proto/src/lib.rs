//! Framed `streamer.sock` IPC protocol, DMA-BUF metadata, virtio-input encoding, and client.
pub mod client;
pub mod input;
pub mod protocol;

pub use client::{BridgeClient, BridgeEvent, InputSender};
pub use input::VirtioInputEvent;
pub use protocol::{InputDevice, PROTOCOL_VERSION};

/// Metadata for a single-plane DMA-BUF shared between `vvv-bridge` and `vvv-remote`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dmabuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
}
