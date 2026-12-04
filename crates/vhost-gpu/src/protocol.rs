//! VirtIO-GPU wire protocol definitions and helpers.

use std::mem::{size_of, size_of_val};
use std::ptr;

pub const NUM_QUEUES: usize = 2;

// VirtIO feature bits
pub const VIRTIO_GPU_F_VIRGL: u32 = 0;
pub const VIRTIO_GPU_F_EDID: u32 = 1;
pub const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 2;
pub const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 3;
pub const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 4;
pub const VHOST_USER_F_PROTOCOL_FEATURES: u32 = 30;
pub const VIRTIO_F_VERSION_1: u32 = 32;

pub const VIRTIO_GPU_SHM_ID_HOST_VISIBLE: u8 = 1;
pub const HOST_VISIBLE_BAR_SIZE: u64 = 1u64 << 33; // 8 GiB
pub const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;
pub const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;
pub const VIRTIO_GPU_CAPSET_VENUS: u32 = venus_backend::CAPSET_VENUS;

// Control queue commands
pub const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x100;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x101;
pub const VIRTIO_GPU_CMD_RESOURCE_UNREF: u32 = 0x102;
pub const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x103;
pub const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x104;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x105;
pub const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x106;
pub const VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING: u32 = 0x107;
pub const VIRTIO_GPU_CMD_GET_CAPSET_INFO: u32 = 0x108;
pub const VIRTIO_GPU_CMD_GET_CAPSET: u32 = 0x109;
pub const VIRTIO_GPU_CMD_GET_EDID: u32 = 0x10a;
pub const VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID: u32 = 0x10b;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB: u32 = 0x10c;
pub const VIRTIO_GPU_CMD_SET_SCANOUT_BLOB: u32 = 0x10d;

pub const VIRTIO_GPU_CMD_CTX_CREATE: u32 = 0x200;
pub const VIRTIO_GPU_CMD_CTX_DESTROY: u32 = 0x201;
pub const VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE: u32 = 0x202;
pub const VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE: u32 = 0x203;
pub const VIRTIO_GPU_CMD_RESOURCE_CREATE_3D: u32 = 0x204;
pub const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D: u32 = 0x205;
pub const VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D: u32 = 0x206;
pub const VIRTIO_GPU_CMD_SUBMIT_3D: u32 = 0x207;
pub const VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB: u32 = 0x208;
pub const VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB: u32 = 0x209;

pub const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x300;
pub const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x301;

// Responses
pub const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
pub const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;
pub const VIRTIO_GPU_RESP_OK_CAPSET_INFO: u32 = 0x1102;
pub const VIRTIO_GPU_RESP_OK_CAPSET: u32 = 0x1103;
pub const VIRTIO_GPU_RESP_OK_EDID: u32 = 0x1104;
pub const VIRTIO_GPU_RESP_OK_RESOURCE_UUID: u32 = 0x1105;
pub const VIRTIO_GPU_RESP_OK_MAP_INFO: u32 = 0x1106;

pub const VIRTIO_GPU_RESP_ERR_UNSPEC: u32 = 0x1200;
pub const VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
pub const VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
pub const VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
pub const VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
pub const VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

// Header flags
pub const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
pub const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;

// Blob constants (shared with venus-backend)
pub const VIRTIO_GPU_BLOB_MEM_GUEST: u32 = venus_backend::BLOB_MEM_GUEST;
pub const VIRTIO_GPU_BLOB_MEM_HOST3D: u32 = venus_backend::BLOB_MEM_HOST3D;
pub const VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE: u32 = venus_backend::BLOB_FLAG_USE_MAPPABLE;
pub const VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE: u32 = venus_backend::BLOB_FLAG_USE_SHAREABLE;

// Formats
pub const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
pub const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;
pub const VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM: u32 = 67;
pub const VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM: u32 = 134;

pub const FOURCC_AB24: u32 = u32::from_le_bytes(*b"AB24");
pub const FOURCC_XB24: u32 = u32::from_le_bytes(*b"XB24");
pub const FOURCC_AR24: u32 = u32::from_le_bytes(*b"AR24");
pub const FOURCC_XR24: u32 = u32::from_le_bytes(*b"XR24");

pub fn format_to_fourcc(fmt: u32) -> Option<u32> {
    match fmt {
        VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM => Some(FOURCC_AR24),
        VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => Some(FOURCC_XR24),
        VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM => Some(FOURCC_AB24),
        VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM => Some(FOURCC_XB24),
        _ => None,
    }
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuConfig {
    pub events_read: u32,
    pub events_clear: u32,
    pub num_scanouts: u32,
    pub num_capsets: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuCtrlHdr {
    pub type_: u32,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
    pub padding: [u8; 3],
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuCursorPos {
    pub scanout_id: u32,
    pub x: u32,
    pub y: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuUpdateCursor {
    pub hdr: VirtioGpuCtrlHdr,
    pub pos: VirtioGpuCursorPos,
    pub resource_id: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceUnref {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceCreate2d {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuSetScanout {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub scanout_id: u32,
    pub resource_id: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceFlush {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuTransferToHost2d {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub offset: u64,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuMemEntry {
    pub addr: u64,
    pub length: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceAttachBacking {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub nr_entries: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceDetachBacking {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuDisplayOne {
    pub r: VirtioGpuRect,
    pub enabled: u32,
    pub flags: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuRespDisplayInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub pmodes: [VirtioGpuDisplayOne; VIRTIO_GPU_MAX_SCANOUTS],
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuTransferHost3d {
    pub hdr: VirtioGpuCtrlHdr,
    pub box_: VirtioGpuBox,
    pub offset: u64,
    pub resource_id: u32,
    pub level: u32,
    pub stride: u32,
    pub layer_stride: u32,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct VirtioGpuCtxCreate {
    pub hdr: VirtioGpuCtrlHdr,
    pub nlen: u32,
    pub context_init: u32,
    pub debug_name: [u8; 64],
}

impl Default for VirtioGpuCtxCreate {
    fn default() -> Self {
        Self {
            hdr: Default::default(),
            nlen: 0,
            context_init: 0,
            debug_name: [0; 64],
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuCtxResource {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuCmdSubmit {
    pub hdr: VirtioGpuCtrlHdr,
    pub size: u32,
    pub num_in_fences: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuGetCapsetInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_index: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuRespCapsetInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_id: u32,
    pub capset_max_version: u32,
    pub capset_max_size: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuGetCapset {
    pub hdr: VirtioGpuCtrlHdr,
    pub capset_id: u32,
    pub capset_version: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuGetEdid {
    pub hdr: VirtioGpuCtrlHdr,
    pub scanout: u32,
    pub padding: u32,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct VirtioGpuRespGetEdid {
    pub hdr: VirtioGpuCtrlHdr,
    pub size: u32,
    pub padding: u32,
    pub edid: [u8; 1024],
}

impl Default for VirtioGpuRespGetEdid {
    fn default() -> Self {
        Self {
            hdr: Default::default(),
            size: 0,
            padding: 0,
            edid: [0; 1024],
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceCreateBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub nr_entries: u32,
    pub blob_id: u64,
    pub size: u64,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceMapBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
    pub offset: u64,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceUnmapBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuRespMapInfo {
    pub hdr: VirtioGpuCtrlHdr,
    pub map_info: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuResourceAssignUuid {
    pub hdr: VirtioGpuCtrlHdr,
    pub resource_id: u32,
    pub padding: u32,
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuRespResourceUuid {
    pub hdr: VirtioGpuCtrlHdr,
    pub uuid: [u8; 16],
}

#[derive(Copy, Clone, Debug, Default)]
#[repr(C)]
pub struct VirtioGpuSetScanoutBlob {
    pub hdr: VirtioGpuCtrlHdr,
    pub r: VirtioGpuRect,
    pub scanout_id: u32,
    pub resource_id: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub padding: u32,
    pub strides: [u32; 4],
    pub offsets: [u32; 4],
}

/// Marker trait for `#[repr(C)]` plain-old-data wire types with no padding bytes
/// and where every bit pattern is valid.
///
/// # Safety
/// Implementors must be `#[repr(C)]` (or primitive integers/arrays thereof), have no
/// uninitialized padding bytes, and accept every bit pattern as a valid value.
pub unsafe trait Pod: Copy {}

macro_rules! impl_pod {
    ($($t:ty),* $(,)?) => {
        $(unsafe impl Pod for $t {})*
    };
}

impl_pod!(
    u8,
    u16,
    u32,
    u64,
    VirtioGpuConfig,
    VirtioGpuCtrlHdr,
    VirtioGpuRect,
    VirtioGpuCursorPos,
    VirtioGpuUpdateCursor,
    VirtioGpuResourceUnref,
    VirtioGpuResourceCreate2d,
    VirtioGpuSetScanout,
    VirtioGpuResourceFlush,
    VirtioGpuTransferToHost2d,
    VirtioGpuMemEntry,
    VirtioGpuResourceAttachBacking,
    VirtioGpuResourceDetachBacking,
    VirtioGpuDisplayOne,
    VirtioGpuRespDisplayInfo,
    VirtioGpuBox,
    VirtioGpuTransferHost3d,
    VirtioGpuCtxCreate,
    VirtioGpuCtxResource,
    VirtioGpuCmdSubmit,
    VirtioGpuGetCapsetInfo,
    VirtioGpuRespCapsetInfo,
    VirtioGpuGetCapset,
    VirtioGpuGetEdid,
    VirtioGpuRespGetEdid,
    VirtioGpuResourceCreateBlob,
    VirtioGpuResourceMapBlob,
    VirtioGpuResourceUnmapBlob,
    VirtioGpuRespMapInfo,
    VirtioGpuResourceAssignUuid,
    VirtioGpuRespResourceUuid,
    VirtioGpuSetScanoutBlob,
);

/// Safely read a `Pod` `#[repr(C)]` struct from raw bytes (unaligned-safe).
pub fn read_pod<T: Pod>(bytes: &[u8]) -> Option<T> {
    if bytes.len() < size_of::<T>() {
        return None;
    }
    Some(unsafe { ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

/// View a `Pod` `#[repr(C)]` value with no uninitialized padding as raw bytes.
pub fn as_pod_bytes<T: Pod>(val: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((val as *const T).cast::<u8>(), size_of_val(val)) }
}

const _: () = {
    assert!(size_of::<VirtioGpuConfig>() == 16);
    assert!(size_of::<VirtioGpuCtrlHdr>() == 24);
    assert!(size_of::<VirtioGpuUpdateCursor>() == 56);
    assert!(size_of::<VirtioGpuTransferToHost2d>() == 56);
    assert!(size_of::<VirtioGpuTransferHost3d>() == 72);
    assert!(size_of::<VirtioGpuCtxCreate>() == 96);
    assert!(size_of::<VirtioGpuSetScanoutBlob>() == 96);
    assert!(size_of::<VirtioGpuRespDisplayInfo>() == 408);
    assert!(size_of::<VirtioGpuRespGetEdid>() == 1056);
};
