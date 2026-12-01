//! Session-lifetime vhost-user-gpu, vhost-user-net, and virtio-input bridge daemon.
mod daemon;

pub use daemon::{NetBridgeConfig, run_with_options, run_with_power_button};
pub use vvv_bridge_proto::{
    BridgeClient, BridgeEvent, Dmabuf, InputDevice, InputSender, VirtioInputEvent, client, input,
    protocol,
};
