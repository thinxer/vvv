//! Framed `streamer.sock` IPC protocol, DMA-BUF metadata, virtio-input, and SPICE `vdagent` encoding.
pub mod gmem;
pub mod hdr;
pub mod input;
pub mod mac_gesture;
pub mod protocol;
pub mod shm;
pub mod vdagent;

pub use input::VirtioInputEvent;
pub use protocol::{
    InputDevice, PROTOCOL_VERSION, SeatLayoutWire, SeatMemberWire, SeatProtocol,
};
pub use vdagent::{ClipboardFormat, MAX_CLIPBOARD_PAYLOAD};

/// Metadata for a single-plane GPU scanout buffer shared between `vvv-bridge` and `vvv-remote`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dmabuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
    /// When `Some(alloc_size)`, the attached fd is a dedicated Vulkan `OPAQUE_FD` backing
    /// a `VK_IMAGE_TILING_OPTIMAL` 2D image of exact allocation size `alloc_size` rather than
    /// a linear Linux DMA-BUF.
    pub opaque_size: Option<u64>,
}
