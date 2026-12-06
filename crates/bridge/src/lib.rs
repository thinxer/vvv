//! Session-lifetime vhost-user-gpu and virtio-input bridge daemon.
mod daemon;

pub use daemon::{run_with_options, run_with_power_button};
pub use vvv_bridge_proto::{
    BridgeClient, BridgeEvent, Dmabuf, InputDevice, InputSender, SeatLayoutWire, SeatMemberWire,
    SeatProtocol, VirtioInputEvent, client, input, protocol,
};
