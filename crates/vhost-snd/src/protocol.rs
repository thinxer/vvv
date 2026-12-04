//! VirtIO 1.2 Sound wire constants and POD request/response structs.

use std::mem::size_of;
use vhost_gpu::protocol::Pod;
use vhost_gpu::vhost::{PROTO_CONFIG, PROTO_MQ, PROTO_REPLY_ACK, PROTO_RESET_DEVICE};

pub const NUM_QUEUES: usize = 4;
pub const CTRL_QUEUE: usize = 0;
pub const EVENT_QUEUE: usize = 1;
pub const TX_QUEUE: usize = 2;
pub const RX_QUEUE: usize = 3;

pub const SND_PROTOCOL_FEATURES: u64 =
    PROTO_MQ | PROTO_REPLY_ACK | PROTO_CONFIG | PROTO_RESET_DEVICE;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

// Control request codes
pub const VIRTIO_SND_R_JACK_INFO: u32 = 0x0001;
pub const VIRTIO_SND_R_JACK_REMAP: u32 = 0x0002;
pub const VIRTIO_SND_R_PCM_INFO: u32 = 0x0100;
pub const VIRTIO_SND_R_PCM_SET_PARAMS: u32 = 0x0101;
pub const VIRTIO_SND_R_PCM_PREPARE: u32 = 0x0102;
pub const VIRTIO_SND_R_PCM_RELEASE: u32 = 0x0103;
pub const VIRTIO_SND_R_PCM_START: u32 = 0x0104;
pub const VIRTIO_SND_R_PCM_STOP: u32 = 0x0105;
pub const VIRTIO_SND_R_CHMAP_INFO: u32 = 0x0200;

// Common status codes
pub const VIRTIO_SND_S_OK: u32 = 0x8000;
pub const VIRTIO_SND_S_BAD_MSG: u32 = 0x8001;
pub const VIRTIO_SND_S_NOT_SUPP: u32 = 0x8002;
pub const VIRTIO_SND_S_IO_ERR: u32 = 0x8003;

// Stream direction, PCM sample format, frame rate, and channel positions
pub const VIRTIO_SND_D_OUTPUT: u8 = 0;
pub const VIRTIO_SND_PCM_FMT_S16: u8 = 5;
pub const VIRTIO_SND_PCM_RATE_48000: u8 = 7;

pub const VIRTIO_SND_CHMAP_FL: u8 = 3;
pub const VIRTIO_SND_CHMAP_FR: u8 = 4;
pub const VIRTIO_SND_CHMAP_MAX_SIZE: usize = 18;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndConfig {
    pub jacks: u32,
    pub streams: u32,
    pub chmaps: u32,
    pub controls: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndHdr {
    pub code: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndQueryInfo {
    pub hdr: VirtioSndHdr,
    pub start_id: u32,
    pub count: u32,
    pub size: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndInfo {
    pub hda_fn_nid: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndPcmInfo {
    pub hdr: VirtioSndInfo,
    pub features: u32,
    pub formats: u64,
    pub rates: u64,
    pub direction: u8,
    pub channels_min: u8,
    pub channels_max: u8,
    pub padding: [u8; 5],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndPcmHdr {
    pub hdr: VirtioSndHdr,
    pub stream_id: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndPcmSetParams {
    pub hdr: VirtioSndPcmHdr,
    pub buffer_bytes: u32,
    pub period_bytes: u32,
    pub features: u32,
    pub channels: u8,
    pub format: u8,
    pub rate: u8,
    pub padding: u8,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndPcmXfer {
    pub stream_id: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndPcmStatus {
    pub status: u32,
    pub latency_bytes: u32,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioSndChmapInfo {
    pub hdr: VirtioSndInfo,
    pub direction: u8,
    pub channels: u8,
    pub positions: [u8; VIRTIO_SND_CHMAP_MAX_SIZE],
}

unsafe impl Pod for VirtioSndConfig {}
unsafe impl Pod for VirtioSndHdr {}
unsafe impl Pod for VirtioSndQueryInfo {}
unsafe impl Pod for VirtioSndInfo {}
unsafe impl Pod for VirtioSndPcmInfo {}
unsafe impl Pod for VirtioSndPcmHdr {}
unsafe impl Pod for VirtioSndPcmSetParams {}
unsafe impl Pod for VirtioSndPcmXfer {}
unsafe impl Pod for VirtioSndPcmStatus {}
unsafe impl Pod for VirtioSndChmapInfo {}

const _: () = {
    assert!(size_of::<VirtioSndConfig>() == 16);
    assert!(size_of::<VirtioSndHdr>() == 4);
    assert!(size_of::<VirtioSndQueryInfo>() == 16);
    assert!(size_of::<VirtioSndInfo>() == 4);
    assert!(size_of::<VirtioSndPcmInfo>() == 32);
    assert!(size_of::<VirtioSndPcmHdr>() == 8);
    assert!(size_of::<VirtioSndPcmSetParams>() == 24);
    assert!(size_of::<VirtioSndPcmXfer>() == 4);
    assert!(size_of::<VirtioSndPcmStatus>() == 8);
    assert!(size_of::<VirtioSndChmapInfo>() == 24);
};
