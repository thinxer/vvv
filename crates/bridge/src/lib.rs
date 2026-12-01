//! Session-lifetime vhost-user-gpu and virtio-input bridge daemon.
mod daemon;

pub use daemon::run_with_power_button;
pub use vvv_bridge_proto::{
    BridgeClient, BridgeEvent, Dmabuf, InputDevice, InputSender, VirtioInputEvent, client, input,
    protocol,
};
