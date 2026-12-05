//! Shared pure-Rust `vhost-user` transport, guest memory mapping, split virtqueues, and POD helpers.

pub mod pod;
pub mod vhost;
pub mod vring;

pub use pod::{Pod, as_pod_bytes, read_pod};
pub use vhost::{VHOST_USER_F_PROTOCOL_FEATURES, VIRTIO_F_VERSION_1};
