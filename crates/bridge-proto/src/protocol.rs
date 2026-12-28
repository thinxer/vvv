//! AF_UNIX frames and SCM_RIGHTS on the bridge producer and streamer sockets.
use crate::{
    Dmabuf,
    vdagent::{ClipboardFormat, MAX_CLIPBOARD_PAYLOAD},
};
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    io, mem,
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    ptr,
};

pub const HEADER_LEN: usize = 8;
pub const PROTOCOL_VERSION: u16 = 2;
pub const MIN_DISPLAY_WIDTH: u32 = 320;
pub const MAX_DISPLAY_WIDTH: u32 = 7680;
pub const MIN_DISPLAY_HEIGHT: u32 = 200;
pub const MAX_DISPLAY_HEIGHT: u32 = 4320;
pub const MAX_PAYLOAD_LEN: usize = 256 * 1024 * 1024;
pub const MAX_INPUT_PAYLOAD: usize = 4096;
pub const MAX_AUDIO_PAYLOAD: usize = 65_536;

pub const TAG_IMPORT_DMABUF: u8 = 1;
pub const IMPORT_FLAG_OPAQUE_OPTIMAL: u8 = 1;
pub const TAG_DESTROY_DMABUF: u8 = 2;
/// May carry one release FD. Retain it through the last buffer read, including
/// queued or asynchronous work. Close it to allow the producer to reuse the slot.
pub const TAG_PRESENT: u8 = 3;
pub const TAG_SCANOUT_REMOVED: u8 = 4;
pub const TAG_CURSOR_DMABUF: u8 = 5;
pub const TAG_CURSOR_SHM: u8 = 6;
pub const TAG_CURSOR_HIDE: u8 = 7;
pub const CURSOR_FLAG_HOTSPOT: u8 = 1;
pub const TAG_SHM_FRAME: u8 = 8;
pub const TAG_DISPLAY_CONFIG: u8 = 9;
/// Producer can switch the native format in response to TAG_SCANOUT_FORMAT.
pub const DISPLAY_FLAG_VIDEO: u8 = 2;
/// The display can switch between SDR and EDR while connected.
pub const DISPLAY_FLAG_EDR: u8 = 4;
/// Streamer link only. The bridge accepts absolute pinch and rotation updates.
pub const DISPLAY_FLAG_TRACKPAD: u8 = 8;
/// Send phased gestures directly, including client momentum. This is a
/// routing rule for the lifetime of the VM, independent of HID readiness.
pub const DISPLAY_FLAG_MAC_GESTURES: u8 = 16;
// Producer link only. With neither bit set the lease changes independently
// of the display profile, including while a new viewer is negotiating.
const SCANOUT_FLAG_SDR: u8 = 0x40;
const SCANOUT_FLAG_EDR: u8 = 0x80;
pub const TAG_AUDIO_PCM: u8 = 10;
pub const TAG_SEAT_STATE: u8 = 11;
pub const SEAT_FLAG_PROMOTING: u8 = 1;
pub const TAG_PRIMARY_POINTER: u8 = 12;
pub const TAG_CLIPBOARD_GRAB: u8 = 13;
pub const TAG_CLIPBOARD_REQUEST: u8 = 14;
pub const TAG_CLIPBOARD_DATA: u8 = 15;
pub const TAG_INPUT: u8 = 16;
pub const TAG_RESIZE: u8 = 17;
pub const TAG_SEAT_JOIN: u8 = 18;
pub const TAG_SEAT_LEAVE: u8 = 19;
pub const TAG_SEAT_LAYOUT: u8 = 20;
pub const TAG_SEAT_TAKE_CONTROL: u8 = 21;
pub const TAG_POINTER_POS: u8 = 22;
pub const TAG_VIEWER_CLIPBOARD_GRAB: u8 = 23;
pub const TAG_VIEWER_CLIPBOARD_REQUEST: u8 = 24;
pub const TAG_VIEWER_CLIPBOARD_DATA: u8 = 25;
pub const TAG_SUBSCRIBE: u8 = 26;
pub const TAG_SCANOUT_FORMAT: u8 = 27;
pub const TAG_NEXT_FRAME: u8 = 28;
pub const TAG_SEAT_HDR: u8 = 29;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Subscription {
    Viewer = 0,
    Preview = 1,
}

/// The bridge remembers the last delivery on each preview connection.
/// Replay also works on an idle display after the reader released its lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PreviewRequest {
    Next = 0,
    Replay = 1,
    /// Cancel demand. The bridge echoes Pause after any in-flight frame.
    Pause = 2,
}

pub fn subscribe(role: Subscription) -> OutMsg {
    OutMsg::new(TAG_SUBSCRIBE, role as u8, 0, None)
}

pub fn next_frame(request: PreviewRequest) -> OutMsg {
    OutMsg::new(TAG_NEXT_FRAME, request as u8, 0, None)
}

pub const MAX_SEAT_MEMBERS: usize = 64;
pub const SEAT_MEMBER_WIRE_LEN: usize = 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SeatProtocol {
    Apple = 1,
    Rdp = 2,
}

impl SeatProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apple => "Apple",
            Self::Rdp => "RDP",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("Apple") || name.eq_ignore_ascii_case("VNC") {
            Some(Self::Apple)
        } else if name.eq_ignore_ascii_case("RDP") {
            Some(Self::Rdp)
        } else {
            None
        }
    }

    pub fn from_u8(val: u8) -> io::Result<Self> {
        match val {
            1 => Ok(Self::Apple),
            2 => Ok(Self::Rdp),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown seat protocol {val}"),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatLayoutWire {
    pub backing: (u16, u16),
    pub logical: (u16, u16),
    pub refresh_hz: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatMemberWire {
    pub global_id: u64,
    pub conn_id: u64,
    pub client_viewer_id: u64,
    pub protocol: SeatProtocol,
    pub preferred: Option<SeatLayoutWire>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum InputDevice {
    Keyboard = 0,
    Tablet = 1,
    Mouse = 2,
    Gamepad = 3,
    Touch = 4,
    /// One TrackpadTransform instead of a raw virtio report.
    Trackpad = 5,
    /// One MacGesture sample, negotiated by DISPLAY_FLAG_MAC_GESTURES.
    MacGesture = 6,
}

impl InputDevice {
    pub fn from_flags(flags: u8) -> io::Result<Self> {
        match flags {
            0 => Ok(Self::Keyboard),
            1 => Ok(Self::Tablet),
            2 => Ok(Self::Mouse),
            3 => Ok(Self::Gamepad),
            4 => Ok(Self::Touch),
            5 => Ok(Self::Trackpad),
            6 => Ok(Self::MacGesture),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown input device flag {flags}"),
            )),
        }
    }
}

/// Outgoing framed message queued on a non-blocking socket or sans-IO queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutMsg<F = OwnedFd, B = Vec<u8>> {
    pub bytes: B,
    pub offset: usize,
    pub fd: Option<F>,
}

impl<F> From<OutMsg<F>> for OutMsg<F, std::sync::Arc<Vec<u8>>> {
    fn from(msg: OutMsg<F>) -> Self {
        Self {
            bytes: std::sync::Arc::new(msg.bytes),
            offset: msg.offset,
            fd: msg.fd,
        }
    }
}

impl<F> OutMsg<F> {
    pub fn new(tag: u8, flags: u8, payload_len: usize, fd: Option<F>) -> Self {
        let mut bytes = Vec::with_capacity(HEADER_LEN + payload_len);
        bytes.push(tag);
        bytes.push(flags);
        bytes.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        bytes.extend_from_slice(&(payload_len as u32).to_le_bytes());
        Self {
            bytes,
            offset: 0,
            fd,
        }
    }

    pub fn cast_no_fd<G>(self) -> OutMsg<G> {
        debug_assert!(self.fd.is_none());
        OutMsg {
            bytes: self.bytes,
            offset: self.offset,
            fd: None,
        }
    }
}

pub fn encode_import_dmabuf_with_fd<F>(buf_id: u64, dmabuf: &Dmabuf, fd: F) -> OutMsg<F> {
    let (flags, payload_len) = if dmabuf.opaque_size.is_some() {
        (IMPORT_FLAG_OPAQUE_OPTIMAL, 44)
    } else {
        (0, 36)
    };
    let flags = flags | ((dmabuf.color as u8) << 1);
    let mut msg = OutMsg::new(TAG_IMPORT_DMABUF, flags, payload_len, Some(fd));
    msg.bytes.extend_from_slice(&buf_id.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.width.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.height.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.fourcc.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.stride.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.offset.to_le_bytes());
    msg.bytes.extend_from_slice(&dmabuf.modifier.to_le_bytes());
    if let Some(alloc_size) = dmabuf.opaque_size {
        msg.bytes.extend_from_slice(&alloc_size.to_le_bytes());
    }
    msg
}

/// Parse the same import metadata on the producer and streamer links.
pub fn decode_import_dmabuf(flags: u8, payload: &[u8]) -> io::Result<(u64, Dmabuf)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "bad ImportDmabuf flags or payload",
        )
    };
    let color = crate::ScanoutColor::from_bits(u32::from(flags >> 1)).ok_or_else(invalid)?;
    let opaque_size = match (flags & IMPORT_FLAG_OPAQUE_OPTIMAL, payload.len()) {
        (0, 36) => None,
        (IMPORT_FLAG_OPAQUE_OPTIMAL, 44) => {
            let size = decode_u64(&payload[36..44]);
            if size == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ImportDmabuf opaque allocation size must be > 0",
                ));
            }
            Some(size)
        }
        _ => return Err(invalid()),
    };
    let fourcc = decode_u32(&payload[16..20]);
    if color != crate::ScanoutColor::Srgb
        && !matches!(&fourcc.to_le_bytes(), b"XR30" | b"AR30" | b"XR24")
    {
        return Err(invalid());
    }
    Ok((
        decode_u64(&payload[0..8]),
        Dmabuf {
            width: decode_u32(&payload[8..12]),
            height: decode_u32(&payload[12..16]),
            fourcc,
            color,
            stride: decode_u32(&payload[20..24]),
            offset: decode_u32(&payload[24..28]),
            modifier: decode_u64(&payload[28..36]),
            opaque_size,
        },
    ))
}

pub fn encode_destroy_dmabuf(buf_id: u64) -> OutMsg {
    let mut msg = OutMsg::new(TAG_DESTROY_DMABUF, 0, 8, None);
    msg.bytes.extend_from_slice(&buf_id.to_le_bytes());
    msg
}

pub fn encode_present(scanout_id: u32, buf_id: u64, timestamp_ns: u64) -> OutMsg {
    encode_present_with_white(scanout_id, buf_id, timestamp_ns, 0)
}

/// Only the bridge appends a guest's nominal SDR white to a Linux PQ present.
/// Zero retains the original 20-byte message and native luminance.
pub fn encode_present_with_white(
    scanout_id: u32,
    buf_id: u64,
    timestamp_ns: u64,
    white_nits: u16,
) -> OutMsg {
    let mut msg = OutMsg::new(TAG_PRESENT, 0, if white_nits == 0 { 20 } else { 22 }, None);
    msg.bytes.extend_from_slice(&scanout_id.to_le_bytes());
    msg.bytes.extend_from_slice(&buf_id.to_le_bytes());
    msg.bytes.extend_from_slice(&timestamp_ns.to_le_bytes());
    if white_nits != 0 {
        msg.bytes.extend_from_slice(&white_nits.to_le_bytes());
    }
    msg
}

pub fn encode_scanout_removed(scanout_id: u32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SCANOUT_REMOVED, 0, 4, None);
    msg.bytes.extend_from_slice(&scanout_id.to_le_bytes());
    msg
}

pub fn encode_cursor_dmabuf(buf_id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_CURSOR_DMABUF, CURSOR_FLAG_HOTSPOT, 24, None);
    msg.bytes.extend_from_slice(&buf_id.to_le_bytes());
    msg.bytes.extend_from_slice(&x.to_le_bytes());
    msg.bytes.extend_from_slice(&y.to_le_bytes());
    msg.bytes.extend_from_slice(&hot_x.to_le_bytes());
    msg.bytes.extend_from_slice(&hot_y.to_le_bytes());
    msg
}

pub fn encode_cursor_shm(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    hot_x: u32,
    hot_y: u32,
    pixels: &[u8],
) -> OutMsg {
    let mut msg = OutMsg::new(TAG_CURSOR_SHM, CURSOR_FLAG_HOTSPOT, 24 + pixels.len(), None);
    msg.bytes.extend_from_slice(&width.to_le_bytes());
    msg.bytes.extend_from_slice(&height.to_le_bytes());
    msg.bytes.extend_from_slice(&x.to_le_bytes());
    msg.bytes.extend_from_slice(&y.to_le_bytes());
    msg.bytes.extend_from_slice(&hot_x.to_le_bytes());
    msg.bytes.extend_from_slice(&hot_y.to_le_bytes());
    msg.bytes.extend_from_slice(pixels);
    msg
}

pub fn encode_cursor_hide() -> OutMsg {
    OutMsg::new(TAG_CURSOR_HIDE, 0, 0, None)
}

pub fn encode_video_offer(width: u32, height: u32, dpi: u32, refresh_hz: u32) -> OutMsg {
    let mut msg = encode_display_config(width, height, dpi, refresh_hz);
    msg.bytes[1] |= DISPLAY_FLAG_VIDEO;
    msg
}

pub fn request_format(format: crate::shm::Format) -> OutMsg {
    request_scanout(format, None)
}

pub fn request_scanout(format: crate::shm::Format, edr: Option<bool>) -> OutMsg {
    let range = match edr {
        Some(true) => SCANOUT_FLAG_EDR,
        Some(false) => SCANOUT_FLAG_SDR,
        None => 0,
    };
    OutMsg::new(TAG_SCANOUT_FORMAT, format as u8 | range, 0, None)
}

pub fn decode_scanout_request(flags: u8) -> Option<(crate::shm::Format, Option<bool>)> {
    const RANGE: u8 = SCANOUT_FLAG_SDR | SCANOUT_FLAG_EDR;
    let edr = match flags & RANGE {
        SCANOUT_FLAG_EDR => Some(true),
        SCANOUT_FLAG_SDR => Some(false),
        0 => None,
        _ => return None,
    };
    Some((crate::shm::Format::decode(flags & !RANGE)?, edr))
}

pub fn leased_frame(display: u32, width: u32, height: u32, ns: u64, fd: OwnedFd) -> OutMsg {
    lease_with_format(display, width, height, ns, fd, crate::shm::Format::Bgra)
}

pub fn lease_with_format<F>(
    display: u32,
    width: u32,
    height: u32,
    ns: u64,
    fd: F,
    format: crate::shm::Format,
) -> OutMsg<F> {
    let mut msg = OutMsg::new(TAG_SHM_FRAME, format as u8, 20, Some(fd));
    msg.bytes.extend_from_slice(&display.to_le_bytes());
    msg.bytes.extend_from_slice(&width.to_le_bytes());
    msg.bytes.extend_from_slice(&height.to_le_bytes());
    msg.bytes.extend_from_slice(&ns.to_le_bytes());
    msg
}

pub fn encode_display_config(width: u32, height: u32, dpi: u32, refresh_hz: u32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_DISPLAY_CONFIG, 0, 16, None);
    msg.bytes.extend_from_slice(&width.to_le_bytes());
    msg.bytes.extend_from_slice(&height.to_le_bytes());
    msg.bytes.extend_from_slice(&dpi.to_le_bytes());
    msg.bytes.extend_from_slice(&refresh_hz.to_le_bytes());
    msg
}

pub fn encode_audio_pcm(sample_rate: u32, channels: u16, pcm: &[u8]) -> OutMsg {
    let mut msg = OutMsg::new(TAG_AUDIO_PCM, 0, 8 + pcm.len(), None);
    msg.bytes.extend_from_slice(&sample_rate.to_le_bytes());
    msg.bytes.extend_from_slice(&channels.to_le_bytes());
    msg.bytes.extend_from_slice(&0u16.to_le_bytes());
    msg.bytes.extend_from_slice(pcm);
    msg
}

pub fn encode_seat_state(self_conn_id: u64, promoting: bool, members: &[SeatMemberWire]) -> OutMsg {
    let capped = &members[..members.len().min(MAX_SEAT_MEMBERS)];
    let flags = if promoting { SEAT_FLAG_PROMOTING } else { 0 };
    let payload_len = 10 + capped.len() * SEAT_MEMBER_WIRE_LEN;
    let mut msg = OutMsg::new(TAG_SEAT_STATE, flags, payload_len, None);
    msg.bytes.extend_from_slice(&self_conn_id.to_le_bytes());
    msg.bytes
        .extend_from_slice(&(capped.len() as u16).to_le_bytes());
    for m in capped {
        msg.bytes.extend_from_slice(&m.global_id.to_le_bytes());
        msg.bytes.extend_from_slice(&m.conn_id.to_le_bytes());
        msg.bytes
            .extend_from_slice(&m.client_viewer_id.to_le_bytes());
        msg.bytes.push(m.protocol as u8);
        if let Some(pref) = m.preferred {
            msg.bytes.push(1);
            msg.bytes.extend_from_slice(&pref.backing.0.to_le_bytes());
            msg.bytes.extend_from_slice(&pref.backing.1.to_le_bytes());
            msg.bytes.extend_from_slice(&pref.logical.0.to_le_bytes());
            msg.bytes.extend_from_slice(&pref.logical.1.to_le_bytes());
            msg.bytes.extend_from_slice(&pref.refresh_hz.to_le_bytes());
        } else {
            msg.bytes.push(0);
            msg.bytes.extend_from_slice(&[0u8; 10]);
        }
    }
    msg
}

pub fn encode_primary_pointer(x: i32, y: i32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_PRIMARY_POINTER, 0, 8, None);
    msg.bytes.extend_from_slice(&x.to_le_bytes());
    msg.bytes.extend_from_slice(&y.to_le_bytes());
    msg
}

pub fn encode_input(device: InputDevice, payload: &[u8]) -> OutMsg {
    let mut msg = OutMsg::new(TAG_INPUT, device as u8, payload.len(), None);
    msg.bytes.extend_from_slice(payload);
    msg
}

pub fn encode_resize(width: u32, height: u32, dpi: u32, refresh_hz: u32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_RESIZE, 0, 16, None);
    msg.bytes.extend_from_slice(&width.to_le_bytes());
    msg.bytes.extend_from_slice(&height.to_le_bytes());
    msg.bytes.extend_from_slice(&dpi.to_le_bytes());
    msg.bytes.extend_from_slice(&refresh_hz.to_le_bytes());
    msg
}

pub fn encode_seat_join(client_viewer_id: u64, protocol: SeatProtocol) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SEAT_JOIN, protocol as u8, 8, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg
}

pub fn encode_seat_hdr(client_viewer_id: u64, hdr: bool) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SEAT_HDR, u8::from(hdr), 8, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg
}

pub fn encode_seat_leave(client_viewer_id: u64) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SEAT_LEAVE, 0, 8, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg
}

pub fn encode_seat_layout(client_viewer_id: u64, layout: SeatLayoutWire) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SEAT_LAYOUT, 0, 18, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg.bytes.extend_from_slice(&layout.backing.0.to_le_bytes());
    msg.bytes.extend_from_slice(&layout.backing.1.to_le_bytes());
    msg.bytes.extend_from_slice(&layout.logical.0.to_le_bytes());
    msg.bytes.extend_from_slice(&layout.logical.1.to_le_bytes());
    msg.bytes
        .extend_from_slice(&layout.refresh_hz.to_le_bytes());
    msg
}

pub fn encode_seat_take_control(client_viewer_id: u64) -> OutMsg {
    let mut msg = OutMsg::new(TAG_SEAT_TAKE_CONTROL, 0, 8, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg
}

pub fn encode_pointer_pos(x: i32, y: i32) -> OutMsg {
    let mut msg = OutMsg::new(TAG_POINTER_POS, 0, 8, None);
    msg.bytes.extend_from_slice(&x.to_le_bytes());
    msg.bytes.extend_from_slice(&y.to_le_bytes());
    msg
}

pub fn encode_clipboard_grab(target_viewer_id: u64, formats_mask: u8) -> OutMsg {
    let mut msg = OutMsg::new(TAG_CLIPBOARD_GRAB, 0, 9, None);
    msg.bytes.extend_from_slice(&target_viewer_id.to_le_bytes());
    msg.bytes.push(formats_mask & ClipboardFormat::ALL_MASK);
    msg
}

pub fn encode_clipboard_request(
    target_viewer_id: u64,
    request_id: u32,
    format: ClipboardFormat,
) -> OutMsg {
    let mut msg = OutMsg::new(TAG_CLIPBOARD_REQUEST, 0, 13, None);
    msg.bytes.extend_from_slice(&target_viewer_id.to_le_bytes());
    msg.bytes.extend_from_slice(&request_id.to_le_bytes());
    msg.bytes.push(format as u8);
    msg
}

pub fn encode_clipboard_data(
    target_viewer_id: u64,
    request_id: u32,
    format: Option<ClipboardFormat>,
    data: &[u8],
) -> OutMsg {
    let (fmt_byte, payload_slice) = match format {
        Some(f) => (f as u8, data),
        None => (0u8, &[][..]),
    };
    let mut msg = OutMsg::new(TAG_CLIPBOARD_DATA, 0, 13 + payload_slice.len(), None);
    msg.bytes.extend_from_slice(&target_viewer_id.to_le_bytes());
    msg.bytes.extend_from_slice(&request_id.to_le_bytes());
    msg.bytes.push(fmt_byte);
    msg.bytes.extend_from_slice(payload_slice);
    msg
}

pub fn encode_viewer_clipboard_grab(client_viewer_id: u64, formats_mask: u8) -> OutMsg {
    let mut msg = OutMsg::new(TAG_VIEWER_CLIPBOARD_GRAB, 0, 9, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg.bytes.push(formats_mask & ClipboardFormat::ALL_MASK);
    msg
}

pub fn encode_viewer_clipboard_request(
    client_viewer_id: u64,
    request_id: u32,
    format: ClipboardFormat,
) -> OutMsg {
    let mut msg = OutMsg::new(TAG_VIEWER_CLIPBOARD_REQUEST, 0, 13, None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg.bytes.extend_from_slice(&request_id.to_le_bytes());
    msg.bytes.push(format as u8);
    msg
}

pub fn encode_viewer_clipboard_data(
    client_viewer_id: u64,
    request_id: u32,
    format: Option<ClipboardFormat>,
    data: &[u8],
) -> OutMsg {
    let (fmt_byte, payload_slice) = match format {
        Some(f) => (f as u8, data),
        None => (0u8, &[][..]),
    };
    let mut msg = OutMsg::new(TAG_VIEWER_CLIPBOARD_DATA, 0, 13 + payload_slice.len(), None);
    msg.bytes.extend_from_slice(&client_viewer_id.to_le_bytes());
    msg.bytes.extend_from_slice(&request_id.to_le_bytes());
    msg.bytes.push(fmt_byte);
    msg.bytes.extend_from_slice(payload_slice);
    msg
}

pub fn decode_header(hdr: &[u8; HEADER_LEN]) -> io::Result<(u8, u8, usize)> {
    let tag = hdr[0];
    let flags = hdr[1];
    let version = u16::from_le_bytes([hdr[2], hdr[3]]);
    if version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported bridge protocol version {version}"),
        ));
    }
    let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if tag == TAG_SHM_FRAME && (len != 20 || crate::shm::Format::decode(flags).is_none()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid scanout lease header",
        ));
    }
    if len > MAX_PAYLOAD_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame payload {len} exceeds maximum"),
        ));
    }
    Ok((tag, flags, len))
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamerCommand {
    Subscribe(Subscription),
    NextFrame(PreviewRequest),
    ScanoutFormat(crate::shm::Format),
    Input {
        device: InputDevice,
        events: Vec<u8>,
    },
    Resize {
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    },
    SeatJoin {
        client_viewer_id: u64,
        protocol: SeatProtocol,
    },
    SeatHdr {
        client_viewer_id: u64,
        hdr: bool,
    },
    SeatLeave {
        client_viewer_id: u64,
    },
    SeatLayout {
        client_viewer_id: u64,
        layout: SeatLayoutWire,
    },
    SeatTakeControl {
        client_viewer_id: u64,
    },
    PointerPos {
        x: i32,
        y: i32,
    },
    ClipboardGrab {
        client_viewer_id: u64,
        formats_mask: u8,
    },
    ClipboardRequest {
        client_viewer_id: u64,
        request_id: u32,
        format: ClipboardFormat,
    },
    ClipboardData {
        client_viewer_id: u64,
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: Vec<u8>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeFrame<T> {
    Incomplete,
    Complete { value: T, consumed: usize },
    Invalid(String),
}

pub fn decode_streamer_command(buf: &[u8]) -> DecodeFrame<StreamerCommand> {
    if buf.len() < HEADER_LEN {
        return DecodeFrame::Incomplete;
    }
    let hdr: [u8; HEADER_LEN] = buf[..HEADER_LEN].try_into().unwrap();
    let (tag, flags, len) = match decode_header(&hdr) {
        Ok(parts) => parts,
        Err(err) => return DecodeFrame::Invalid(err.to_string()),
    };
    match tag {
        TAG_SCANOUT_FORMAT if len == 0 => match crate::shm::Format::decode(flags) {
            Some(format) => DecodeFrame::Complete {
                value: StreamerCommand::ScanoutFormat(format),
                consumed: HEADER_LEN,
            },
            None => DecodeFrame::Invalid("invalid scanout format".into()),
        },
        TAG_SUBSCRIBE if len == 0 => DecodeFrame::Complete {
            value: StreamerCommand::Subscribe(match flags {
                0 => Subscription::Viewer,
                1 => Subscription::Preview,
                _ => return DecodeFrame::Invalid("unknown subscription".into()),
            }),
            consumed: HEADER_LEN,
        },
        TAG_NEXT_FRAME if len == 0 => DecodeFrame::Complete {
            value: StreamerCommand::NextFrame(match flags {
                0 => PreviewRequest::Next,
                1 => PreviewRequest::Replay,
                2 => PreviewRequest::Pause,
                _ => return DecodeFrame::Invalid("invalid preview request".into()),
            }),
            consumed: HEADER_LEN,
        },
        TAG_INPUT => {
            if len == 0 || len > MAX_INPUT_PAYLOAD || len % 8 != 0 {
                return DecodeFrame::Invalid(format!("invalid input payload length {len}"));
            }
            let Ok(device) = InputDevice::from_flags(flags) else {
                return DecodeFrame::Invalid(format!("unknown input device flag {flags}"));
            };
            let Some(total) = HEADER_LEN.checked_add(len) else {
                return DecodeFrame::Invalid("input length overflow".into());
            };
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            DecodeFrame::Complete {
                value: StreamerCommand::Input {
                    device,
                    events: buf[HEADER_LEN..total].to_vec(),
                },
                consumed: total,
            }
        }
        TAG_RESIZE => {
            if flags != 0 || len != 16 {
                return DecodeFrame::Invalid(format!(
                    "invalid resize frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            let width = decode_u32(&p[0..4]);
            let height = decode_u32(&p[4..8]);
            let dpi = decode_u32(&p[8..12]);
            let refresh_hz = decode_u32(&p[12..16]);
            if !(MIN_DISPLAY_WIDTH..=MAX_DISPLAY_WIDTH).contains(&width)
                || !(MIN_DISPLAY_HEIGHT..=MAX_DISPLAY_HEIGHT).contains(&height)
                || !(48..=768).contains(&dpi)
                || !(24..=240).contains(&refresh_hz)
            {
                return DecodeFrame::Invalid(format!(
                    "out-of-range resize {width}x{height}@{dpi}/{refresh_hz}Hz"
                ));
            }
            DecodeFrame::Complete {
                value: StreamerCommand::Resize {
                    width,
                    height,
                    dpi,
                    refresh_hz,
                },
                consumed: total,
            }
        }
        TAG_SEAT_JOIN => {
            if len != 8 {
                return DecodeFrame::Invalid(format!("invalid SeatJoin payload length {len}"));
            }
            let Ok(protocol) = SeatProtocol::from_u8(flags) else {
                return DecodeFrame::Invalid(format!("invalid SeatJoin protocol flag {flags}"));
            };
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let client_viewer_id = decode_u64(&buf[HEADER_LEN..total]);
            DecodeFrame::Complete {
                value: StreamerCommand::SeatJoin {
                    client_viewer_id,
                    protocol,
                },
                consumed: total,
            }
        }
        TAG_SEAT_HDR if flags <= 1 && len == 8 => {
            if buf.len() < HEADER_LEN + len {
                return DecodeFrame::Incomplete;
            }
            DecodeFrame::Complete {
                value: StreamerCommand::SeatHdr {
                    client_viewer_id: decode_u64(&buf[HEADER_LEN..HEADER_LEN + len]),
                    hdr: flags == 1,
                },
                consumed: HEADER_LEN + len,
            }
        }
        TAG_SEAT_LEAVE => {
            if flags != 0 || len != 8 {
                return DecodeFrame::Invalid(format!(
                    "invalid SeatLeave frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            DecodeFrame::Complete {
                value: StreamerCommand::SeatLeave {
                    client_viewer_id: decode_u64(&buf[HEADER_LEN..total]),
                },
                consumed: total,
            }
        }
        TAG_SEAT_LAYOUT => {
            if flags != 0 || len != 18 {
                return DecodeFrame::Invalid(format!(
                    "invalid SeatLayout frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            let client_viewer_id = decode_u64(&p[0..8]);
            let bw = decode_u16(&p[8..10]);
            let bh = decode_u16(&p[10..12]);
            let lw = decode_u16(&p[12..14]);
            let lh = decode_u16(&p[14..16]);
            let refresh_hz = decode_u16(&p[16..18]);
            if !(MIN_DISPLAY_WIDTH..=MAX_DISPLAY_WIDTH).contains(&u32::from(bw))
                || !(MIN_DISPLAY_HEIGHT..=MAX_DISPLAY_HEIGHT).contains(&u32::from(bh))
                || lw == 0
                || lh == 0
                || !(24..=240).contains(&refresh_hz)
            {
                return DecodeFrame::Invalid(format!(
                    "out-of-range SeatLayout {bw}x{bh} ({lw}x{lh}) @ {refresh_hz}Hz"
                ));
            }
            DecodeFrame::Complete {
                value: StreamerCommand::SeatLayout {
                    client_viewer_id,
                    layout: SeatLayoutWire {
                        backing: (bw, bh),
                        logical: (lw, lh),
                        refresh_hz,
                    },
                },
                consumed: total,
            }
        }
        TAG_SEAT_TAKE_CONTROL => {
            if flags != 0 || len != 8 {
                return DecodeFrame::Invalid(format!(
                    "invalid SeatTakeControl frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            DecodeFrame::Complete {
                value: StreamerCommand::SeatTakeControl {
                    client_viewer_id: decode_u64(&buf[HEADER_LEN..total]),
                },
                consumed: total,
            }
        }
        TAG_POINTER_POS => {
            if flags != 0 || len != 8 {
                return DecodeFrame::Invalid(format!(
                    "invalid PointerPos frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            DecodeFrame::Complete {
                value: StreamerCommand::PointerPos {
                    x: decode_i32(&p[0..4]),
                    y: decode_i32(&p[4..8]),
                },
                consumed: total,
            }
        }
        TAG_VIEWER_CLIPBOARD_GRAB => {
            if flags != 0 || len != 9 {
                return DecodeFrame::Invalid(format!(
                    "invalid ViewerClipboardGrab frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardGrab {
                    client_viewer_id: decode_u64(&p[0..8]),
                    formats_mask: p[8] & ClipboardFormat::ALL_MASK,
                },
                consumed: total,
            }
        }
        TAG_VIEWER_CLIPBOARD_REQUEST => {
            if flags != 0 || len != 13 {
                return DecodeFrame::Invalid(format!(
                    "invalid ViewerClipboardRequest frame flags={flags} len={len}"
                ));
            }
            let total = HEADER_LEN + len;
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            let Some(format) = ClipboardFormat::from_u8(p[12]) else {
                return DecodeFrame::Invalid(format!(
                    "unknown ViewerClipboardRequest format {}",
                    p[12]
                ));
            };
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardRequest {
                    client_viewer_id: decode_u64(&p[0..8]),
                    request_id: decode_u32(&p[8..12]),
                    format,
                },
                consumed: total,
            }
        }
        TAG_VIEWER_CLIPBOARD_DATA => {
            if flags != 0 || len < 13 || (len - 13) > MAX_CLIPBOARD_PAYLOAD {
                return DecodeFrame::Invalid(format!(
                    "invalid ViewerClipboardData frame flags={flags} len={len}"
                ));
            }
            let Some(total) = HEADER_LEN.checked_add(len) else {
                return DecodeFrame::Invalid("ViewerClipboardData length overflow".into());
            };
            if buf.len() < total {
                return DecodeFrame::Incomplete;
            }
            let p = &buf[HEADER_LEN..total];
            let format = match p[12] {
                0 => {
                    if len != 13 {
                        return DecodeFrame::Invalid(
                            "ViewerClipboardData NONE must have empty payload".into(),
                        );
                    }
                    None
                }
                raw => match ClipboardFormat::from_u8(raw) {
                    Some(f) => Some(f),
                    None => {
                        return DecodeFrame::Invalid(format!(
                            "unknown ViewerClipboardData format {raw}"
                        ));
                    }
                },
            };
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardData {
                    client_viewer_id: decode_u64(&p[0..8]),
                    request_id: decode_u32(&p[8..12]),
                    format,
                    data: p[13..].to_vec(),
                },
                consumed: total,
            }
        }
        other => DecodeFrame::Invalid(format!("unknown streamer tag {other}")),
    }
}

#[repr(C)]
union CmsgFdBuf {
    align: libc::cmsghdr,
    bytes: [u8; 64],
}

/// Send one framed message without blocking. Returns `Ok(true)` when completely sent,
/// `Ok(false)` on `WouldBlock`. Clears `msg.fd` as soon as at least 1 byte is written so
/// the FD is attached only to byte 0 of the message and never duplicated on partial writes.
pub fn send_msg_nonblocking<F: AsFd>(
    fd: BorrowedFd<'_>,
    msg: &mut OutMsg<F, impl std::borrow::Borrow<Vec<u8>>>,
) -> io::Result<bool> {
    let bytes = msg.bytes.borrow();
    while msg.offset < bytes.len() {
        let slice = &bytes[msg.offset..];
        let mut iov = libc::iovec {
            iov_base: slice.as_ptr().cast_mut().cast(),
            iov_len: slice.len(),
        };
        let mut cbuf = CmsgFdBuf { bytes: [0; 64] };
        let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;

        let raw_attach = if msg.offset == 0 {
            msg.fd.as_ref().map(|f| f.as_fd().as_raw_fd())
        } else {
            None
        };
        if let Some(attach_fd) = raw_attach {
            let space = unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as u32) as usize };
            assert!(space <= mem::size_of::<CmsgFdBuf>());
            hdr.msg_control = unsafe { cbuf.bytes.as_mut_ptr().cast() };
            hdr.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&hdr);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(mem::size_of::<RawFd>() as u32) as _;
                ptr::copy_nonoverlapping(
                    &attach_fd as *const RawFd as *const u8,
                    libc::CMSG_DATA(cmsg),
                    mem::size_of::<RawFd>(),
                );
            }
        }

        let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        msg.offset += n as usize;
        msg.fd = None;
    }
    Ok(true)
}

/// Send an entire framed message, waiting with `poll(POLLOUT)` if non-blocking.
pub fn send_msg_blocking(fd: BorrowedFd<'_>, mut msg: OutMsg) -> io::Result<()> {
    loop {
        if send_msg_nonblocking(fd, &mut msg)? {
            return Ok(());
        }
        let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
        if let Err(err) = poll(&mut fds, None)
            && err != rustix::io::Errno::INTR
        {
            return Err(err.into());
        }
    }
}

/// Read exact bytes via `recvmsg(..., MSG_CMSG_CLOEXEC)`, collecting at most one FD.
fn recv_exact_with_fd(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    allow_eof_at_zero: bool,
) -> io::Result<Option<Option<OwnedFd>>> {
    let mut read = 0;
    let mut received_fd: Option<OwnedFd> = None;
    while read < buf.len() {
        let mut iov = libc::iovec {
            iov_base: buf[read..].as_mut_ptr().cast(),
            iov_len: buf.len() - read,
        };
        let mut cbuf = CmsgFdBuf { bytes: [0; 64] };
        let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = unsafe { cbuf.bytes.as_mut_ptr().cast() };
        hdr.msg_controllen = mem::size_of::<CmsgFdBuf>() as _;

        let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }

        // Immediately wrap every received SCM_RIGHTS fd in OwnedFd so none can ever leak.
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&hdr) };
        let mut cmsg_err = false;
        while !cmsg.is_null() {
            unsafe {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let base_len = libc::CMSG_LEN(0) as usize;
                    let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(base_len);
                    let count = data_len / mem::size_of::<RawFd>();
                    let data = libc::CMSG_DATA(cmsg);
                    for i in 0..count {
                        let mut raw_fd: RawFd = -1;
                        ptr::copy_nonoverlapping(
                            data.add(i * mem::size_of::<RawFd>()),
                            (&mut raw_fd as *mut RawFd).cast(),
                            mem::size_of::<RawFd>(),
                        );
                        if raw_fd >= 0 {
                            let owned = OwnedFd::from_raw_fd(raw_fd);
                            if received_fd.is_none() {
                                received_fd = Some(owned);
                            } else {
                                cmsg_err = true;
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
            }
        }
        if (hdr.msg_flags & libc::MSG_CTRUNC) != 0 || cmsg_err {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated or extra SCM_RIGHTS descriptors",
            ));
        }

        if n == 0 {
            if allow_eof_at_zero && read == 0 {
                return Ok(None);
            }
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        read += n as usize;
    }
    Ok(Some(received_fd))
}

/// Read one framed message from a blocking (or poll-ready) stream without over-reading into
/// the next message. Returns `Ok(None)` on clean EOF at a message boundary.
pub fn read_frame(fd: BorrowedFd<'_>) -> io::Result<Option<(u8, u8, Vec<u8>, Option<OwnedFd>)>> {
    let mut hdr = [0u8; HEADER_LEN];
    let Some(attached) = recv_exact_with_fd(fd, &mut hdr, true)? else {
        return Ok(None);
    };
    let (tag, flags, len) = decode_header(&hdr)?;
    if tag == TAG_SHM_FRAME && attached.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing scanout lease",
        ));
    }
    let mut payload = vec![0; len];
    if recv_exact_with_fd(fd, &mut payload, false)?
        .flatten()
        .is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected descriptor mid-payload",
        ));
    }
    Ok(Some((tag, flags, payload, attached)))
}

pub fn decode_u16(slice: &[u8]) -> u16 {
    u16::from_le_bytes(slice[..2].try_into().unwrap())
}

pub fn decode_u32(slice: &[u8]) -> u32 {
    u32::from_le_bytes(slice[..4].try_into().unwrap())
}

pub fn decode_i32(slice: &[u8]) -> i32 {
    i32::from_le_bytes(slice[..4].try_into().unwrap())
}

pub fn decode_u64(slice: &[u8]) -> u64 {
    u64::from_le_bytes(slice[..8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    fn temp_fd(contents: &[u8]) -> io::Result<OwnedFd> {
        let name = c"vvv-bridge-test";
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(raw) };
        file.write_all(contents)?;
        file.rewind()?;
        Ok(file.into())
    }

    #[test]
    fn reject_version_one_inline_pixels_and_missing_leases_before_body() -> io::Result<()> {
        for header in [
            [TAG_SHM_FRAME, 1, 1, 0, 20, 0, 0, 0],
            [TAG_SHM_FRAME, 0, 2, 0, 24, 0, 0, 0],
            [TAG_SHM_FRAME, 1, 2, 0, 24, 0, 0, 0],
            [TAG_SHM_FRAME, 1, 2, 0, 20, 0, 0, 0],
        ] {
            let (mut tx, rx) = UnixStream::pair()?;
            tx.write_all(&header)?;
            drop(tx);
            assert_eq!(
                read_frame(rx.as_fd()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        Ok(())
    }

    #[test]
    fn import_color_is_independent_of_storage_and_fourcc() {
        use crate::ScanoutColor::*;
        for color in [Srgb, Bt2020Sdr, Bt2020Pq] {
            for opaque_size in [None, Some(8192)] {
                let info = Dmabuf {
                    color,
                    opaque_size,
                    fourcc: u32::from_le_bytes(*b"XR30"),
                    width: 32,
                    height: 16,
                    stride: 128,
                    offset: 0,
                    modifier: 0,
                };
                let msg = encode_import_dmabuf_with_fd(11, &info, ());
                let bytes = &msg.bytes[HEADER_LEN..];
                assert_eq!(
                    decode_import_dmabuf(msg.bytes[1], bytes).unwrap(),
                    (11, info)
                );
                assert!(decode_import_dmabuf(4, bytes).is_err());
                assert!(decode_import_dmabuf(8, bytes).is_err());
            }
        }
    }

    #[test]
    fn round_trip_mixed_frames_and_back_to_back_scm_rights() -> io::Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        let dmabuf1 = Dmabuf {
            width: 1280,
            height: 720,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 5120,
            offset: 0,
            modifier: 0x0300_0000_00e0_8014,
            color: Default::default(),
            opaque_size: None,
        };
        let dmabuf2 = Dmabuf {
            width: 864,
            height: 1024,
            fourcc: u32::from_le_bytes(*b"XR24"),
            stride: 3456,
            offset: 64,
            modifier: 0,
            color: Default::default(),
            opaque_size: Some(8_847_360),
        };

        send_msg_blocking(tx.as_fd(), encode_cursor_hide())?;
        send_msg_blocking(
            tx.as_fd(),
            encode_import_dmabuf_with_fd(1, &dmabuf1, temp_fd(b"fd-one")?),
        )?;
        send_msg_blocking(
            tx.as_fd(),
            encode_import_dmabuf_with_fd(2, &dmabuf2, temp_fd(b"fd-two")?),
        )?;
        send_msg_blocking(tx.as_fd(), encode_present(0, 1, 123_456_789))?;
        send_msg_blocking(tx.as_fd(), encode_destroy_dmabuf(1))?;
        send_msg_blocking(tx.as_fd(), encode_scanout_removed(0))?;
        send_msg_blocking(tx.as_fd(), encode_cursor_dmabuf(2, 10, -20, 7, 13))?;
        send_msg_blocking(
            tx.as_fd(),
            encode_cursor_shm(1, 1, 3, 4, 0, 1, &[1, 2, 3, 4]),
        )?;
        send_msg_blocking(
            tx.as_fd(),
            leased_frame(1, 1, 1, 999, temp_fd(&[9, 8, 7, 6])?),
        )?;
        send_msg_blocking(tx.as_fd(), encode_input(InputDevice::Keyboard, &[0; 8]))?;
        drop(tx);

        let (tag, _, p, fd) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, p.len(), fd.is_none()), (TAG_CURSOR_HIDE, 0, true));

        let (tag, flags, p, fd) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, flags, p.len()), (TAG_IMPORT_DMABUF, 0, 36));
        assert_eq!(decode_u64(&p[0..8]), 1);
        assert_eq!(decode_u32(&p[8..12]), 1280);
        assert_eq!(decode_u64(&p[28..36]), 0x0300_0000_00e0_8014);
        assert_eq!(decode_import_dmabuf(flags, &p)?, (1, dmabuf1));
        assert!(decode_import_dmabuf(IMPORT_FLAG_OPAQUE_OPTIMAL, &p).is_err());
        assert!(decode_import_dmabuf(0x80, &p).is_err());
        let mut buf = String::new();
        std::fs::File::from(fd.unwrap()).read_to_string(&mut buf)?;
        assert_eq!(buf, "fd-one");

        let (tag, flags, p, fd) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!(
            (tag, flags, p.len()),
            (TAG_IMPORT_DMABUF, IMPORT_FLAG_OPAQUE_OPTIMAL, 44)
        );
        assert_eq!(decode_u64(&p[0..8]), 2);
        assert_eq!(decode_u64(&p[36..44]), 8_847_360);
        assert_eq!(decode_import_dmabuf(flags, &p)?, (2, dmabuf2));
        assert!(decode_import_dmabuf(0, &p).is_err());
        assert!(decode_import_dmabuf(flags, &[0; 44]).is_err());
        let mut buf = String::new();
        std::fs::File::from(fd.unwrap()).read_to_string(&mut buf)?;
        assert_eq!(buf, "fd-two");

        let (tag, _, p, fd) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, fd.is_none()), (TAG_PRESENT, true));
        assert_eq!(decode_u32(&p[0..4]), 0);
        assert_eq!(decode_u64(&p[4..12]), 1);
        assert_eq!(decode_u64(&p[12..20]), 123_456_789);

        let (tag, _, p, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, decode_u64(&p[0..8])), (TAG_DESTROY_DMABUF, 1));

        let (tag, _, p, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, decode_u32(&p[0..4])), (TAG_SCANOUT_REMOVED, 0));

        let (tag, flags, p, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!(
            (
                tag,
                flags,
                decode_u64(&p[0..8]),
                decode_i32(&p[8..12]),
                decode_i32(&p[12..16]),
                decode_u32(&p[16..20]),
                decode_u32(&p[20..24]),
            ),
            (TAG_CURSOR_DMABUF, CURSOR_FLAG_HOTSPOT, 2, 10, -20, 7, 13)
        );

        let (tag, flags, p, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!(
            (
                tag,
                flags,
                decode_u32(&p[0..4]),
                decode_u32(&p[4..8]),
                decode_i32(&p[8..12]),
                decode_i32(&p[12..16]),
                decode_u32(&p[16..20]),
                decode_u32(&p[20..24]),
            ),
            (TAG_CURSOR_SHM, CURSOR_FLAG_HOTSPOT, 1, 1, 3, 4, 0, 1)
        );
        assert_eq!(&p[24..], &[1, 2, 3, 4]);

        let (tag, _, p, fd) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!(tag, TAG_SHM_FRAME);
        assert_eq!(p.len(), 20);
        assert!(fd.is_some());

        let (tag, flags, p, _) = read_frame(rx.as_fd())?.unwrap();
        assert_eq!((tag, flags, p.as_slice()), (TAG_INPUT, 0, &[0; 8][..]));

        assert!(read_frame(rx.as_fd())?.is_none());
        Ok(())
    }

    #[test]
    fn bt2020_scanout_rejects_the_retired_p3_code() {
        use crate::shm::Format;
        assert_eq!(Format::decode(11), Some(Format::Bt2020Pq10));
        assert_eq!(Format::decode(9), None);
        assert_eq!(decode_scanout_request(9), None);
    }

    #[test]
    fn scanout_range_is_optional_and_only_sent_to_the_producer() {
        use crate::shm::Format;
        for format in [Format::Bgra, Format::Bt2020Pq10, Format::Yuv444] {
            for edr in [None, Some(true), Some(false)] {
                let msg = request_scanout(format, edr);
                assert_eq!(decode_scanout_request(msg.bytes[1]), Some((format, edr)));
                if edr.is_some() {
                    assert!(matches!(
                        decode_streamer_command(&msg.bytes),
                        DecodeFrame::Invalid(_)
                    ));
                }
            }
        }
        assert_eq!(
            decode_scanout_request(SCANOUT_FLAG_SDR | SCANOUT_FLAG_EDR | Format::Bgra as u8),
            None
        );
    }

    #[test]
    fn decode_header_rejects_unknown_protocol_version() {
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0] = TAG_CURSOR_HIDE;
        // Only the current version is accepted.
        assert!(decode_header(&hdr).is_err());
        hdr[2..4].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        assert!(decode_header(&hdr).is_ok());
        // Unknown version is rejected.
        hdr[2..4].copy_from_slice(&1u16.to_le_bytes());
        assert!(decode_header(&hdr).is_err());
    }

    #[test]
    fn decode_streamer_command_handles_incomplete_valid_and_invalid_frames() {
        assert_eq!(
            decode_streamer_command(&[TAG_INPUT, 0, 0]),
            DecodeFrame::Incomplete
        );

        let inp = encode_input(InputDevice::Tablet, &[1, 0, 16, 1, 1, 0, 0, 0]);
        assert_eq!(
            decode_streamer_command(&inp.bytes[..HEADER_LEN + 4]),
            DecodeFrame::Incomplete
        );
        let mut concatenated = inp.bytes.clone();
        concatenated.extend_from_slice(&encode_resize(1920, 1080, 144, 120).bytes);
        assert_eq!(
            decode_streamer_command(&concatenated),
            DecodeFrame::Complete {
                value: StreamerCommand::Input {
                    device: InputDevice::Tablet,
                    events: vec![1, 0, 16, 1, 1, 0, 0, 0],
                },
                consumed: HEADER_LEN + 8,
            }
        );
        assert_eq!(
            decode_streamer_command(&concatenated[HEADER_LEN + 8..]),
            DecodeFrame::Complete {
                value: StreamerCommand::Resize {
                    width: 1920,
                    height: 1080,
                    dpi: 144,
                    refresh_hz: 120,
                },
                consumed: HEADER_LEN + 16,
            }
        );

        // Legacy 12-byte resize is rejected.
        let mut legacy = OutMsg::<()>::new(TAG_RESIZE, 0, 12, None);
        legacy.bytes.extend_from_slice(&1280u32.to_le_bytes());
        legacy.bytes.extend_from_slice(&720u32.to_le_bytes());
        legacy.bytes.extend_from_slice(&96u32.to_le_bytes());
        assert!(matches!(
            decode_streamer_command(&legacy.bytes),
            DecodeFrame::Invalid(_)
        ));

        // Reject invalid input sizes, unknown device flag, bad resize ranges/len, unknown tag.
        assert!(matches!(
            decode_streamer_command(&OutMsg::<()>::new(TAG_INPUT, 0, 0, None).bytes),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(
                &OutMsg::<()>::new(TAG_INPUT, 0, MAX_INPUT_PAYLOAD + 8, None).bytes
            ),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(&OutMsg::<()>::new(TAG_INPUT, 0, 7, None).bytes),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(&OutMsg::<()>::new(TAG_INPUT, 9, 8, None).bytes),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(&encode_resize(100, 720, 96, 60).bytes),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(&OutMsg::<()>::new(TAG_RESIZE, 1, 16, None).bytes),
            DecodeFrame::Invalid(_)
        ));
        assert!(matches!(
            decode_streamer_command(&OutMsg::<()>::new(99, 0, 0, None).bytes),
            DecodeFrame::Invalid(_)
        ));

        for dev in [InputDevice::Mouse, InputDevice::Gamepad, InputDevice::Touch] {
            let msg = encode_input(dev, &[2, 0, 0, 0, 5, 0, 0, 0]);
            assert_eq!(
                decode_streamer_command(&msg.bytes),
                DecodeFrame::Complete {
                    value: StreamerCommand::Input {
                        device: dev,
                        events: vec![2, 0, 0, 0, 5, 0, 0, 0],
                    },
                    consumed: HEADER_LEN + 8,
                }
            );
        }

        let grab = encode_viewer_clipboard_grab(42, ClipboardFormat::Utf8Text.bit());
        assert_eq!(
            decode_streamer_command(&grab.bytes),
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardGrab {
                    client_viewer_id: 42,
                    formats_mask: ClipboardFormat::Utf8Text.bit(),
                },
                consumed: HEADER_LEN + 9,
            }
        );
        let req = encode_viewer_clipboard_request(42, 7, ClipboardFormat::ImagePng);
        assert_eq!(
            decode_streamer_command(&req.bytes),
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardRequest {
                    client_viewer_id: 42,
                    request_id: 7,
                    format: ClipboardFormat::ImagePng,
                },
                consumed: HEADER_LEN + 13,
            }
        );
        let data = encode_viewer_clipboard_data(42, 7, Some(ClipboardFormat::Utf8Text), b"hello");
        assert_eq!(
            decode_streamer_command(&data.bytes),
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardData {
                    client_viewer_id: 42,
                    request_id: 7,
                    format: Some(ClipboardFormat::Utf8Text),
                    data: b"hello".to_vec(),
                },
                consumed: HEADER_LEN + 18,
            }
        );
        let nack = encode_viewer_clipboard_data(42, 7, None, b"ignored");
        assert_eq!(
            decode_streamer_command(&nack.bytes),
            DecodeFrame::Complete {
                value: StreamerCommand::ClipboardData {
                    client_viewer_id: 42,
                    request_id: 7,
                    format: None,
                    data: Vec::new(),
                },
                consumed: HEADER_LEN + 13,
            }
        );
    }
}
