//! Session-lifetime vhost-user-gpu and virtio-input bridge daemon and streamer client.
pub mod client;
mod daemon;
pub mod protocol;

pub use client::{BridgeClient, BridgeEvent, InputSender};
pub use daemon::run;
pub use protocol::InputDevice;
pub use vhost_gpu::DmabufInfo as Dmabuf;
