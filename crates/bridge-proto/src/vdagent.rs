//! SPICE `vdagent` wire protocol (`spice/vd_agent.h`) over `com.redhat.spice.0`
//! and shared `ClipboardFormat` definitions.

pub const VDP_CLIENT_PORT: u32 = 1;
pub const VDP_SERVER_PORT: u32 = 2;

pub const VD_AGENT_PROTOCOL: u32 = 1;
pub const VD_AGENT_MAX_DATA_SIZE: usize = 2048;
pub const VDI_CHUNK_HEADER_LEN: usize = 8;
pub const VD_AGENT_MSG_HEADER_LEN: usize = 20;
/// Maximum payload bytes per `VDIChunkHeader` so each chunk stays `<= VD_AGENT_MAX_DATA_SIZE`.
pub const MAX_VDI_CHUNK_PAYLOAD: usize = VD_AGENT_MAX_DATA_SIZE - VDI_CHUNK_HEADER_LEN;
/// Maximum accepted single `VDIChunkHeader` size from peer implementations.
pub const MAX_PEER_VDI_CHUNK_PAYLOAD: usize = 1024 * 1024;
/// Maximum clipboard payload transferred across guest, bridge, and streamers (16 MiB).
pub const MAX_CLIPBOARD_PAYLOAD: usize = 16 * 1024 * 1024;

// Message types (`spice/vd_agent.h`)
pub const VD_AGENT_MOUSE_STATE: u32 = 1;
pub const VD_AGENT_MONITORS_CONFIG: u32 = 2;
pub const VD_AGENT_REPLY: u32 = 3;
pub const VD_AGENT_CLIPBOARD: u32 = 4;
pub const VD_AGENT_DISPLAY_CONFIG: u32 = 5;
pub const VD_AGENT_ANNOUNCE_CAPABILITIES: u32 = 6;
pub const VD_AGENT_CLIPBOARD_GRAB: u32 = 7;
pub const VD_AGENT_CLIPBOARD_REQUEST: u32 = 8;
pub const VD_AGENT_CLIPBOARD_RELEASE: u32 = 9;
pub const VD_AGENT_CLIENT_DISCONNECTED: u32 = 13;
pub const VD_AGENT_MAX_CLIPBOARD: u32 = 14;

// Clipboard data types (`spice/vd_agent.h`)
pub const VD_AGENT_CLIPBOARD_NONE: u32 = 0;
pub const VD_AGENT_CLIPBOARD_UTF8_TEXT: u32 = 1;
pub const VD_AGENT_CLIPBOARD_IMAGE_PNG: u32 = 2;
pub const VD_AGENT_CLIPBOARD_IMAGE_BMP: u32 = 3;
pub const VD_AGENT_CLIPBOARD_IMAGE_TIFF: u32 = 4;
pub const VD_AGENT_CLIPBOARD_IMAGE_JPG: u32 = 5;

// Clipboard selection IDs (`spice/vd_agent.h`)
pub const VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD: u8 = 0;
pub const VD_AGENT_CLIPBOARD_SELECTION_PRIMARY: u8 = 1;
pub const VD_AGENT_CLIPBOARD_SELECTION_SECONDARY: u8 = 2;

// Capability bit indices (`spice/vd_agent.h`)
pub const VD_AGENT_CAP_CLIPBOARD: usize = 3;
pub const VD_AGENT_CAP_CLIPBOARD_BY_DEMAND: usize = 5;
pub const VD_AGENT_CAP_CLIPBOARD_SELECTION: usize = 6;
pub const VD_AGENT_CAP_GUEST_LINEEND_LF: usize = 8;
pub const VD_AGENT_CAP_GUEST_LINEEND_CRLF: usize = 9;
pub const VD_AGENT_CAP_MAX_CLIPBOARD: usize = 10;
pub const VD_AGENT_CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB: usize = 16;
pub const VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL: usize = 17;

/// Canonical clipboard formats bridged between guest (`vdagent`) and remote viewers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ClipboardFormat {
    Utf8Text = 1,
    ImagePng = 2,
    ImageBmp = 3,
    ImageTiff = 4,
    ImageJpeg = 5,
}

impl ClipboardFormat {
    pub const ALL: [Self; 5] = [
        Self::Utf8Text,
        Self::ImagePng,
        Self::ImageBmp,
        Self::ImageTiff,
        Self::ImageJpeg,
    ];

    pub const ALL_MASK: u8 = 0x1f;

    #[inline]
    pub const fn bit(self) -> u8 {
        1u8 << (self as u8 - 1)
    }

    #[inline]
    pub const fn vdagent_type(self) -> u32 {
        self as u32
    }

    pub const fn from_u8(val: u8) -> Option<Self> {
        match val {
            1 => Some(Self::Utf8Text),
            2 => Some(Self::ImagePng),
            3 => Some(Self::ImageBmp),
            4 => Some(Self::ImageTiff),
            5 => Some(Self::ImageJpeg),
            _ => None,
        }
    }

    pub const fn from_vdagent_type(val: u32) -> Option<Self> {
        match val {
            VD_AGENT_CLIPBOARD_UTF8_TEXT => Some(Self::Utf8Text),
            VD_AGENT_CLIPBOARD_IMAGE_PNG => Some(Self::ImagePng),
            VD_AGENT_CLIPBOARD_IMAGE_BMP => Some(Self::ImageBmp),
            VD_AGENT_CLIPBOARD_IMAGE_TIFF => Some(Self::ImageTiff),
            VD_AGENT_CLIPBOARD_IMAGE_JPG => Some(Self::ImageJpeg),
            _ => None,
        }
    }

    pub const fn canonical_mime(self) -> &'static str {
        match self {
            Self::Utf8Text => "text/plain;charset=utf-8",
            Self::ImagePng => "image/png",
            Self::ImageBmp => "image/bmp",
            Self::ImageTiff => "image/tiff",
            Self::ImageJpeg => "image/jpeg",
        }
    }

    /// MIME names to advertise to Wayland / XDG Desktop Portal for this format.
    pub const fn offered_mimes(self) -> &'static [&'static str] {
        match self {
            Self::Utf8Text => &[
                "text/plain;charset=utf-8",
                "text/plain",
                "UTF8_STRING",
                "STRING",
                "TEXT",
            ],
            Self::ImagePng => &["image/png"],
            Self::ImageBmp => &["image/bmp", "image/x-bmp", "image/x-ms-bmp"],
            Self::ImageTiff => &["image/tiff"],
            Self::ImageJpeg => &["image/jpeg"],
        }
    }

    /// Map a Wayland / portal MIME string to a bridged [`ClipboardFormat`].
    pub fn from_mime(mime: &str) -> Option<Self> {
        let trimmed = mime.trim();
        if trimmed.eq_ignore_ascii_case("text/plain;charset=utf-8")
            || trimmed.eq_ignore_ascii_case("text/plain;charset=utf8")
            || trimmed.eq_ignore_ascii_case("text/plain")
            || trimmed.eq_ignore_ascii_case("UTF8_STRING")
            || trimmed.eq_ignore_ascii_case("STRING")
            || trimmed.eq_ignore_ascii_case("TEXT")
        {
            Some(Self::Utf8Text)
        } else if trimmed.eq_ignore_ascii_case("image/png")
            || trimmed.eq_ignore_ascii_case("image/x-png")
        {
            Some(Self::ImagePng)
        } else if trimmed.eq_ignore_ascii_case("image/bmp")
            || trimmed.eq_ignore_ascii_case("image/x-bmp")
            || trimmed.eq_ignore_ascii_case("image/x-ms-bmp")
        {
            Some(Self::ImageBmp)
        } else if trimmed.eq_ignore_ascii_case("image/tiff") {
            Some(Self::ImageTiff)
        } else if trimmed.eq_ignore_ascii_case("image/jpeg")
            || trimmed.eq_ignore_ascii_case("image/jpg")
        {
            Some(Self::ImageJpeg)
        } else {
            None
        }
    }

    pub fn formats_from_mask(mask: u8) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|f| (mask & f.bit()) != 0)
            .collect()
    }

    pub fn mask_from_formats(formats: &[Self]) -> u8 {
        formats.iter().fold(0u8, |acc, f| acc | f.bit())
    }

    pub fn mask_from_vdagent_types(types: &[u32]) -> u8 {
        types
            .iter()
            .filter_map(|&t| Self::from_vdagent_type(t))
            .fold(0u8, |acc, f| acc | f.bit())
    }
}

pub fn set_cap(caps: &mut Vec<u32>, cap: usize) {
    let word = cap / 32;
    if caps.len() <= word {
        caps.resize(word + 1, 0);
    }
    caps[word] |= 1u32 << (cap % 32);
}

pub fn has_cap(caps: &[u32], cap: usize) -> bool {
    let word = cap / 32;
    caps.get(word)
        .is_some_and(|w| (*w & (1u32 << (cap % 32))) != 0)
}

pub fn default_host_caps() -> Vec<u32> {
    let mut caps = Vec::new();
    set_cap(&mut caps, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND);
    set_cap(&mut caps, VD_AGENT_CAP_CLIPBOARD_SELECTION);
    set_cap(&mut caps, VD_AGENT_CAP_MAX_CLIPBOARD);
    caps
}

pub fn default_linux_guest_caps() -> Vec<u32> {
    let mut caps = default_host_caps();
    set_cap(&mut caps, VD_AGENT_CAP_GUEST_LINEEND_LF);
    caps
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VdagentMessage {
    AnnounceCapabilities {
        request: bool,
        caps: Vec<u32>,
    },
    ClipboardGrab {
        selection: u8,
        types: Vec<u32>,
    },
    ClipboardRequest {
        selection: u8,
        data_type: u32,
    },
    ClipboardData {
        selection: u8,
        data_type: u32,
        data: Vec<u8>,
    },
    ClipboardRelease {
        selection: u8,
    },
    ClientDisconnected,
    MaxClipboard {
        max: i32,
    },
    Unknown {
        msg_type: u32,
        data: Vec<u8>,
    },
}

/// Frame an encoded `VDAgentMessage` body into `<= 2048`-byte `VDIChunkHeader` packets.
pub fn encode_vdi_message(port: u32, msg_type: u32, opaque: u64, body: &[u8]) -> Vec<u8> {
    let total_inner = VD_AGENT_MSG_HEADER_LEN + body.len();
    let num_chunks = total_inner.div_ceil(MAX_VDI_CHUNK_PAYLOAD).max(1);
    let mut inner = Vec::with_capacity(total_inner);
    inner.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
    inner.extend_from_slice(&msg_type.to_le_bytes());
    inner.extend_from_slice(&opaque.to_le_bytes());
    inner.extend_from_slice(&(body.len() as u32).to_le_bytes());
    inner.extend_from_slice(body);

    let mut out = Vec::with_capacity(total_inner + num_chunks * VDI_CHUNK_HEADER_LEN);
    for chunk in inner.chunks(MAX_VDI_CHUNK_PAYLOAD) {
        out.extend_from_slice(&port.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

pub fn encode_vdagent_message(port: u32, msg: &VdagentMessage, use_selection: bool) -> Vec<u8> {
    match msg {
        VdagentMessage::AnnounceCapabilities { request, caps } => {
            let mut body = Vec::with_capacity(4 + caps.len() * 4);
            body.extend_from_slice(&u32::from(*request).to_le_bytes());
            for &word in caps {
                body.extend_from_slice(&word.to_le_bytes());
            }
            encode_vdi_message(port, VD_AGENT_ANNOUNCE_CAPABILITIES, 0, &body)
        }
        VdagentMessage::ClipboardGrab { selection, types } => {
            let prefix = if use_selection { 4 } else { 0 };
            let mut body = Vec::with_capacity(prefix + types.len() * 4);
            if use_selection {
                body.extend_from_slice(&[*selection, 0, 0, 0]);
            }
            for &t in types {
                body.extend_from_slice(&t.to_le_bytes());
            }
            encode_vdi_message(port, VD_AGENT_CLIPBOARD_GRAB, 0, &body)
        }
        VdagentMessage::ClipboardRequest {
            selection,
            data_type,
        } => {
            let mut body = Vec::with_capacity(if use_selection { 8 } else { 4 });
            if use_selection {
                body.extend_from_slice(&[*selection, 0, 0, 0]);
            }
            body.extend_from_slice(&data_type.to_le_bytes());
            encode_vdi_message(port, VD_AGENT_CLIPBOARD_REQUEST, 0, &body)
        }
        VdagentMessage::ClipboardData {
            selection,
            data_type,
            data,
        } => {
            let prefix = if use_selection { 8 } else { 4 };
            let mut body = Vec::with_capacity(prefix + data.len());
            if use_selection {
                body.extend_from_slice(&[*selection, 0, 0, 0]);
            }
            body.extend_from_slice(&data_type.to_le_bytes());
            body.extend_from_slice(data);
            encode_vdi_message(port, VD_AGENT_CLIPBOARD, 0, &body)
        }
        VdagentMessage::ClipboardRelease { selection } => {
            let body: &[u8] = if use_selection {
                &[*selection, 0, 0, 0]
            } else {
                &[]
            };
            encode_vdi_message(port, VD_AGENT_CLIPBOARD_RELEASE, 0, body)
        }
        VdagentMessage::ClientDisconnected => {
            encode_vdi_message(port, VD_AGENT_CLIENT_DISCONNECTED, 0, &[])
        }
        VdagentMessage::MaxClipboard { max } => {
            encode_vdi_message(port, VD_AGENT_MAX_CLIPBOARD, 0, &max.to_le_bytes())
        }
        VdagentMessage::Unknown { msg_type, data } => encode_vdi_message(port, *msg_type, 0, data),
    }
}

pub fn decode_vdagent_body(
    msg_type: u32,
    body: Vec<u8>,
    use_selection: bool,
    use_grab_serial: bool,
) -> Result<VdagentMessage, String> {
    let read_u32 = |s: &[u8]| u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
    match msg_type {
        VD_AGENT_ANNOUNCE_CAPABILITIES => {
            if body.len() < 4 || body.len() % 4 != 0 {
                return Err(format!("invalid AnnounceCapabilities length {}", body.len()));
            }
            let request = read_u32(&body[0..4]) != 0;
            let caps = body[4..].chunks_exact(4).map(read_u32).collect();
            Ok(VdagentMessage::AnnounceCapabilities { request, caps })
        }
        VD_AGENT_CLIPBOARD_GRAB => {
            let (selection, mut rest) = if use_selection {
                if body.len() < 4 {
                    return Err("ClipboardGrab missing selection header".into());
                }
                (body[0], &body[4..])
            } else {
                (VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, body.as_slice())
            };
            if use_grab_serial {
                if rest.len() < 4 {
                    return Err("ClipboardGrab missing grab serial".into());
                }
                rest = &rest[4..];
            }
            if rest.len() % 4 != 0 {
                return Err(format!("ClipboardGrab unaligned types length {}", rest.len()));
            }
            let types = rest.chunks_exact(4).map(read_u32).collect();
            Ok(VdagentMessage::ClipboardGrab { selection, types })
        }
        VD_AGENT_CLIPBOARD_REQUEST => {
            let (selection, rest) = if use_selection {
                if body.len() != 8 {
                    return Err(format!(
                        "ClipboardRequest with selection expected 8 bytes, got {}",
                        body.len()
                    ));
                }
                (body[0], &body[4..8])
            } else {
                if body.len() != 4 {
                    return Err(format!(
                        "ClipboardRequest expected 4 bytes, got {}",
                        body.len()
                    ));
                }
                (VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, &body[0..4])
            };
            Ok(VdagentMessage::ClipboardRequest {
                selection,
                data_type: read_u32(rest),
            })
        }
        VD_AGENT_CLIPBOARD => {
            let (selection, type_slice, data_offset) = if use_selection {
                if body.len() < 8 {
                    return Err(format!(
                        "ClipboardData with selection too short ({})",
                        body.len()
                    ));
                }
                (body[0], &body[4..8], 8)
            } else {
                if body.len() < 4 {
                    return Err(format!("ClipboardData too short ({})", body.len()));
                }
                (VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, &body[0..4], 4)
            };
            let data_type = read_u32(type_slice);
            let mut data = body;
            data.drain(..data_offset);
            if data.len() > MAX_CLIPBOARD_PAYLOAD {
                return Err(format!(
                    "ClipboardData payload {} exceeds max {}",
                    data.len(),
                    MAX_CLIPBOARD_PAYLOAD
                ));
            }
            Ok(VdagentMessage::ClipboardData {
                selection,
                data_type,
                data,
            })
        }
        VD_AGENT_CLIPBOARD_RELEASE => {
            let selection = if use_selection {
                if body.len() < 4 {
                    return Err("ClipboardRelease missing selection header".into());
                }
                body[0]
            } else {
                VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD
            };
            Ok(VdagentMessage::ClipboardRelease { selection })
        }
        VD_AGENT_CLIENT_DISCONNECTED => Ok(VdagentMessage::ClientDisconnected),
        VD_AGENT_MAX_CLIPBOARD => {
            if body.len() != 4 {
                return Err(format!("MaxClipboard expected 4 bytes, got {}", body.len()));
            }
            let max = i32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            Ok(VdagentMessage::MaxClipboard { max })
        }
        other => Ok(VdagentMessage::Unknown {
            msg_type: other,
            data: body,
        }),
    }
}

/// Sans-IO `VDIChunkHeader` + `VDAgentMessage` stream state tracking capability negotiation.
#[derive(Debug)]
pub struct VdagentCodec {
    local_caps: Vec<u32>,
    peer_caps: Vec<u32>,
    peer_announced: bool,
    raw_buf: Vec<u8>,
    msg_buf: Vec<u8>,
}

impl VdagentCodec {
    pub fn new(local_caps: Vec<u32>) -> Self {
        Self {
            local_caps,
            peer_caps: Vec::new(),
            peer_announced: false,
            raw_buf: Vec::new(),
            msg_buf: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.peer_caps.clear();
        self.peer_announced = false;
        self.raw_buf.clear();
        self.msg_buf.clear();
    }

    pub fn peer_announced(&self) -> bool {
        self.peer_announced
    }

    pub fn local_caps(&self) -> &[u32] {
        &self.local_caps
    }

    pub fn peer_has_cap(&self, cap: usize) -> bool {
        has_cap(&self.peer_caps, cap)
    }

    pub fn negotiated_cap(&self, cap: usize) -> bool {
        has_cap(&self.local_caps, cap) && has_cap(&self.peer_caps, cap)
    }

    pub fn use_selection(&self) -> bool {
        self.negotiated_cap(VD_AGENT_CAP_CLIPBOARD_SELECTION)
    }

    pub fn use_grab_serial(&self) -> bool {
        self.negotiated_cap(VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL)
    }

    pub fn encode(&self, port: u32, msg: &VdagentMessage) -> Vec<u8> {
        encode_vdagent_message(port, msg, self.use_selection())
    }

    pub fn encode_announce(&self, port: u32, request: bool) -> Vec<u8> {
        self.encode(
            port,
            &VdagentMessage::AnnounceCapabilities {
                request,
                caps: self.local_caps.clone(),
            },
        )
    }

    /// Feed raw bytes from the virtio-serial port and decode all complete messages.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<VdagentMessage>, String> {
        self.raw_buf.extend_from_slice(bytes);
        let mut out = Vec::new();

        loop {
            // 1. Drain any complete VDI chunks into `msg_buf`.
            while self.raw_buf.len() >= VDI_CHUNK_HEADER_LEN {
                let _port = u32::from_le_bytes(self.raw_buf[0..4].try_into().unwrap());
                let size = u32::from_le_bytes(self.raw_buf[4..8].try_into().unwrap()) as usize;
                if size > MAX_PEER_VDI_CHUNK_PAYLOAD {
                    self.reset();
                    return Err(format!("VDI chunk size {size} exceeds limit"));
                }
                let total = VDI_CHUNK_HEADER_LEN + size;
                if self.raw_buf.len() < total {
                    break;
                }
                if self.msg_buf.len() + size > MAX_CLIPBOARD_PAYLOAD + 4096 {
                    self.reset();
                    return Err("reassembled VDAgentMessage exceeds maximum size".into());
                }
                self.msg_buf
                    .extend_from_slice(&self.raw_buf[VDI_CHUNK_HEADER_LEN..total]);
                self.raw_buf.drain(..total);
            }

            // 2. Decode any complete `VDAgentMessage` frames from `msg_buf`.
            let mut progressed = false;
            while self.msg_buf.len() >= VD_AGENT_MSG_HEADER_LEN {
                let proto = u32::from_le_bytes(self.msg_buf[0..4].try_into().unwrap());
                if proto != VD_AGENT_PROTOCOL {
                    self.reset();
                    return Err(format!("unsupported VDAgentMessage protocol {proto}"));
                }
                let msg_type = u32::from_le_bytes(self.msg_buf[4..8].try_into().unwrap());
                let _opaque = u64::from_le_bytes(self.msg_buf[8..16].try_into().unwrap());
                let size = u32::from_le_bytes(self.msg_buf[16..20].try_into().unwrap()) as usize;
                if size > MAX_CLIPBOARD_PAYLOAD + 64 {
                    self.reset();
                    return Err(format!("VDAgentMessage body {size} exceeds maximum"));
                }
                let total = VD_AGENT_MSG_HEADER_LEN + size;
                if self.msg_buf.len() < total {
                    break;
                }
                let body = self.msg_buf[VD_AGENT_MSG_HEADER_LEN..total].to_vec();
                self.msg_buf.drain(..total);
                progressed = true;

                let decoded = decode_vdagent_body(
                    msg_type,
                    body,
                    self.use_selection(),
                    self.use_grab_serial(),
                )?;
                if let VdagentMessage::AnnounceCapabilities { caps, .. } = &decoded {
                    self.peer_caps = caps.clone();
                    self.peer_announced = true;
                } else if matches!(decoded, VdagentMessage::ClientDisconnected) {
                    self.peer_caps.clear();
                    self.peer_announced = false;
                }
                out.push(decoded);
            }

            if !progressed {
                break;
            }
        }

        Ok(out)
    }
}

/// Normalize UTF-8 text received from `vdagent` (strip defensive trailing NULs and `\r\n` -> `\n`).
pub fn normalize_utf8_lf(raw: &[u8]) -> Vec<u8> {
    let mut slice = raw;
    while let Some((&0, rest)) = slice.split_last() {
        slice = rest;
    }
    if !slice.contains(&b'\r') {
        return slice.to_vec();
    }
    let mut out = Vec::with_capacity(slice.len());
    let mut i = 0;
    while i < slice.len() {
        if slice[i] == b'\r' && slice.get(i + 1) == Some(&b'\n') {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(slice[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_negotiation_and_chunked_clipboard_roundtrip() {
        let mut host = VdagentCodec::new(default_host_caps());
        let mut guest = VdagentCodec::new(default_linux_guest_caps());

        let guest_hello = guest.encode_announce(VDP_CLIENT_PORT, true);
        let msgs = host.feed(&guest_hello).unwrap();
        assert_eq!(
            msgs,
            vec![VdagentMessage::AnnounceCapabilities {
                request: true,
                caps: default_linux_guest_caps(),
            }]
        );
        assert!(host.use_selection());
        assert!(host.negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND));

        let host_reply = host.encode_announce(VDP_SERVER_PORT, false);
        let g_msgs = guest.feed(&host_reply).unwrap();
        assert_eq!(g_msgs.len(), 1);
        assert!(guest.use_selection());

        // Large payload (> 2048 bytes) splits across multiple VDI chunks and reassembles cleanly,
        // even when fed 17 bytes at a time.
        let png: Vec<u8> = (0..9500).map(|i| (i % 251) as u8).collect();
        let wire = guest.encode(
            VDP_CLIENT_PORT,
            &VdagentMessage::ClipboardData {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                data_type: VD_AGENT_CLIPBOARD_IMAGE_PNG,
                data: png.clone(),
            },
        );
        // Verify every VDI chunk is <= VD_AGENT_MAX_DATA_SIZE.
        let mut pos = 0;
        let mut chunks = 0;
        while pos < wire.len() {
            let sz = u32::from_le_bytes(wire[pos + 4..pos + 8].try_into().unwrap()) as usize;
            assert!(VDI_CHUNK_HEADER_LEN + sz <= VD_AGENT_MAX_DATA_SIZE);
            pos += VDI_CHUNK_HEADER_LEN + sz;
            chunks += 1;
        }
        assert!(chunks >= 5);

        let mut received = Vec::new();
        for piece in wire.chunks(17) {
            received.extend(host.feed(piece).unwrap());
        }
        assert_eq!(
            received,
            vec![VdagentMessage::ClipboardData {
                selection: 0,
                data_type: VD_AGENT_CLIPBOARD_IMAGE_PNG,
                data: png,
            }]
        );
    }

    #[test]
    fn non_selection_peer_omits_selection_header() {
        let mut legacy_caps = Vec::new();
        set_cap(&mut legacy_caps, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND);
        let mut host = VdagentCodec::new(default_host_caps());
        let mut legacy = VdagentCodec::new(legacy_caps.clone());

        host.feed(&legacy.encode_announce(VDP_CLIENT_PORT, true))
            .unwrap();
        legacy
            .feed(&host.encode_announce(VDP_SERVER_PORT, false))
            .unwrap();
        assert!(!host.use_selection());
        assert!(!legacy.use_selection());

        let grab = legacy.encode(
            VDP_CLIENT_PORT,
            &VdagentMessage::ClipboardGrab {
                selection: 0,
                types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_CLIPBOARD_IMAGE_PNG],
            },
        );
        assert_eq!(
            host.feed(&grab).unwrap(),
            vec![VdagentMessage::ClipboardGrab {
                selection: 0,
                types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_CLIPBOARD_IMAGE_PNG],
            }]
        );
    }

    #[test]
    fn mime_and_mask_helpers() {
        assert_eq!(
            ClipboardFormat::from_mime("text/plain;charset=UTF-8"),
            Some(ClipboardFormat::Utf8Text)
        );
        assert_eq!(
            ClipboardFormat::from_mime("UTF8_STRING"),
            Some(ClipboardFormat::Utf8Text)
        );
        assert_eq!(
            ClipboardFormat::from_mime("image/png"),
            Some(ClipboardFormat::ImagePng)
        );
        let mask = ClipboardFormat::mask_from_formats(&[
            ClipboardFormat::Utf8Text,
            ClipboardFormat::ImagePng,
        ]);
        assert_eq!(
            ClipboardFormat::formats_from_mask(mask),
            vec![ClipboardFormat::Utf8Text, ClipboardFormat::ImagePng]
        );
        assert_eq!(normalize_utf8_lf(b"a\r\nb\r\n\0"), b"a\nb\n");
    }
}
