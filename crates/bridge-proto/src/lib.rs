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

/// A buffer ID names both its storage and its color interpretation.
/// Reimport under a new ID on a connector-only color change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ScanoutColor {
    #[default]
    Srgb = 0,
    Bt2020Sdr = 1,
    Bt2020Pq = 3,
}

impl ScanoutColor {
    pub fn from_bits(bits: u32) -> Option<Self> {
        match bits {
            0 => Some(Self::Srgb),
            1 => Some(Self::Bt2020Sdr),
            3 => Some(Self::Bt2020Pq),
            _ => None,
        }
    }
}

/// Single-plane GPU scanout metadata shared by the GPU, bridge and streamers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dmabuf {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub color: ScanoutColor,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
    /// When `Some(alloc_size)`, the attached fd is a dedicated Vulkan `OPAQUE_FD` backing
    /// a `VK_IMAGE_TILING_OPTIMAL` 2D image of exact allocation size `alloc_size` rather than
    /// a linear Linux DMA-BUF.
    pub opaque_size: Option<u64>,
}
