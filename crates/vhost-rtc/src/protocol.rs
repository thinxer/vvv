//! VirtIO RTC wire constants and POD request/response structs (`uapi/linux/virtio_rtc.h`).

use std::mem::size_of;
use vhost_gpu::protocol::Pod;
use vhost_gpu::vhost::{PROTO_MQ, PROTO_REPLY_ACK, PROTO_RESET_DEVICE};

pub const REQUEST_QUEUE: usize = 0;
pub const NUM_QUEUES: usize = 1;

pub const RTC_PROTOCOL_FEATURES: u64 = PROTO_MQ | PROTO_REPLY_ACK | PROTO_RESET_DEVICE;

// Virtio feature bits (VIRTIO_RTC_F_ALARM = 0, not advertised)
pub const VIRTIO_RTC_F_ALARM: u32 = 0;

// Read request message types
pub const VIRTIO_RTC_REQ_READ: u16 = 0x0001;
pub const VIRTIO_RTC_REQ_READ_CROSS: u16 = 0x0002;

// Control request message types
pub const VIRTIO_RTC_REQ_CFG: u16 = 0x1000;
pub const VIRTIO_RTC_REQ_CLOCK_CAP: u16 = 0x1001;
pub const VIRTIO_RTC_REQ_CROSS_CAP: u16 = 0x1002;
pub const VIRTIO_RTC_REQ_READ_ALARM: u16 = 0x1003;
pub const VIRTIO_RTC_REQ_SET_ALARM: u16 = 0x1004;
pub const VIRTIO_RTC_REQ_SET_ALARM_ENABLED: u16 = 0x1005;

// Status codes
pub const VIRTIO_RTC_S_OK: u8 = 0;
pub const VIRTIO_RTC_S_EOPNOTSUPP: u8 = 2;
pub const VIRTIO_RTC_S_ENODEV: u8 = 3;
pub const VIRTIO_RTC_S_EINVAL: u8 = 4;
pub const VIRTIO_RTC_S_EIO: u8 = 5;

// Clock types
pub const VIRTIO_RTC_CLOCK_UTC: u8 = 0;
pub const VIRTIO_RTC_CLOCK_TAI: u8 = 1;
pub const VIRTIO_RTC_CLOCK_MONOTONIC: u8 = 2;
pub const VIRTIO_RTC_CLOCK_UTC_SMEARED: u8 = 3;
pub const VIRTIO_RTC_CLOCK_UTC_MAYBE_SMEARED: u8 = 4;

// Leap-second smearing variants
pub const VIRTIO_RTC_SMEAR_UNSPECIFIED: u8 = 0;

// Cross-timestamp capability flag
pub const VIRTIO_RTC_FLAG_CROSS_CAP: u8 = 1 << 0;

// Hardware counter identifiers
pub const VIRTIO_RTC_COUNTER_ARM_VCT: u8 = 0;
pub const VIRTIO_RTC_COUNTER_X86_TSC: u8 = 1;
pub const VIRTIO_RTC_COUNTER_INVALID: u8 = 0xff;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcReqHead {
    pub msg_type: u16,
    pub reserved: [u8; 6],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespHead {
    pub status: u8,
    pub reserved: [u8; 7],
}

impl VirtioRtcRespHead {
    pub const fn with_status(status: u8) -> Self {
        Self {
            status,
            reserved: [0; 7],
        }
    }
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcReqRead {
    pub head: VirtioRtcReqHead,
    pub clock_id: u16,
    pub reserved: [u8; 6],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespRead {
    pub head: VirtioRtcRespHead,
    pub clock_reading: u64,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcReqReadCross {
    pub head: VirtioRtcReqHead,
    pub clock_id: u16,
    pub hw_counter: u8,
    pub reserved: [u8; 5],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespReadCross {
    pub head: VirtioRtcRespHead,
    pub clock_reading: u64,
    pub counter_cycles: u64,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespCfg {
    pub head: VirtioRtcRespHead,
    pub num_clocks: u16,
    pub reserved: [u8; 6],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcReqClockCap {
    pub head: VirtioRtcReqHead,
    pub clock_id: u16,
    pub reserved: [u8; 6],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespClockCap {
    pub head: VirtioRtcRespHead,
    pub clock_type: u8,
    pub leap_second_smearing: u8,
    pub flags: u8,
    pub reserved: [u8; 5],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcReqCrossCap {
    pub head: VirtioRtcReqHead,
    pub clock_id: u16,
    pub hw_counter: u8,
    pub reserved: [u8; 5],
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VirtioRtcRespCrossCap {
    pub head: VirtioRtcRespHead,
    pub flags: u8,
    pub reserved: [u8; 7],
}

unsafe impl Pod for VirtioRtcReqHead {}
unsafe impl Pod for VirtioRtcRespHead {}
unsafe impl Pod for VirtioRtcReqRead {}
unsafe impl Pod for VirtioRtcRespRead {}
unsafe impl Pod for VirtioRtcReqReadCross {}
unsafe impl Pod for VirtioRtcRespReadCross {}
unsafe impl Pod for VirtioRtcRespCfg {}
unsafe impl Pod for VirtioRtcReqClockCap {}
unsafe impl Pod for VirtioRtcRespClockCap {}
unsafe impl Pod for VirtioRtcReqCrossCap {}
unsafe impl Pod for VirtioRtcRespCrossCap {}

const _: () = {
    assert!(size_of::<VirtioRtcReqHead>() == 8);
    assert!(size_of::<VirtioRtcRespHead>() == 8);
    assert!(size_of::<VirtioRtcReqRead>() == 16);
    assert!(size_of::<VirtioRtcRespRead>() == 16);
    assert!(size_of::<VirtioRtcReqReadCross>() == 16);
    assert!(size_of::<VirtioRtcRespReadCross>() == 24);
    assert!(size_of::<VirtioRtcRespCfg>() == 16);
    assert!(size_of::<VirtioRtcReqClockCap>() == 16);
    assert!(size_of::<VirtioRtcRespClockCap>() == 16);
    assert!(size_of::<VirtioRtcReqCrossCap>() == 16);
    assert!(size_of::<VirtioRtcRespCrossCap>() == 16);
};
