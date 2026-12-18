//! MS-RDPECLIP (`cliprdr`) static virtual channel server supporting on-demand UTF-8 text and PNG/DIB images.
use crate::png_dib::{
    cf_dib_to_png, cf_text_to_utf8, cf_unicodetext_to_utf8, png_to_cf_dib, utf8_to_cf_unicodetext,
};
use crate::session::Session;
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use rdp_server::{
    ChannelFlags, ChannelName, ChannelSender, SvcEncode, SvcMessage, SvcProcessor,
    SvcServerProcessor,
};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tracing::{debug, info, warn};
use vvv_bridge_client::{ClipboardEvent, ClipboardFormat, MAX_CLIPBOARD_PAYLOAD};

pub const CHANNEL_NAME: ChannelName = ChannelName::from_static(b"cliprdr\0");

const CB_MONITOR_READY: u16 = 0x0001;
const CB_FORMAT_LIST: u16 = 0x0002;
const CB_FORMAT_LIST_RESPONSE: u16 = 0x0003;
const CB_FORMAT_DATA_REQUEST: u16 = 0x0004;
const CB_FORMAT_DATA_RESPONSE: u16 = 0x0005;
const CB_CLIP_CAPS: u16 = 0x0007;

const CB_RESPONSE_OK: u16 = 0x0001;
const CB_RESPONSE_FAIL: u16 = 0x0002;
const CB_ASCII_NAMES: u16 = 0x0004;

const CB_CAPSTYPE_GENERAL: u16 = 0x0001;
const CB_CAPS_VERSION_2: u32 = 0x0000_0002;
const CB_USE_LONG_FORMAT_NAMES: u32 = 0x0000_0002;

const CF_TEXT: u32 = 1;
const CF_OEMTEXT: u32 = 7;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;

// Server-assigned registered format IDs (>= 0xC000) advertised in server `CB_FORMAT_LIST`.
const SERVER_FMT_PNG: u32 = 0xC001;
const SERVER_FMT_IMAGE_PNG: u32 = 0xC002;
const SERVER_FMT_IMAGE_JPEG: u32 = 0xC003;
const SERVER_FMT_IMAGE_TIFF: u32 = 0xC004;
const SERVER_FMT_IMAGE_BMP: u32 = 0xC005;

#[derive(Debug)]
struct CliprdrPduBytes(Vec<u8>);

impl ironrdp_core::Encode for CliprdrPduBytes {
    fn encode(&self, dst: &mut ironrdp_core::WriteCursor<'_>) -> ironrdp_core::EncodeResult<()> {
        ironrdp_core::ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "CliprdrPdu"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl SvcEncode for CliprdrPduBytes {}

fn svc_pdu(bytes: Vec<u8>) -> SvcMessage {
    SvcMessage::from(CliprdrPduBytes(bytes)).with_flags(ChannelFlags::SHOW_PROTOCOL)
}

fn encode_header(msg_type: u16, msg_flags: u16, data_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data_len);
    out.extend_from_slice(&msg_type.to_le_bytes());
    out.extend_from_slice(&msg_flags.to_le_bytes());
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    out
}

fn encode_server_capabilities() -> Vec<u8> {
    let mut out = encode_header(CB_CLIP_CAPS, 0, 16);
    out.extend_from_slice(&1u16.to_le_bytes()); // cCapabilitiesSets
    out.extend_from_slice(&0u16.to_le_bytes()); // pad1
    out.extend_from_slice(&CB_CAPSTYPE_GENERAL.to_le_bytes());
    out.extend_from_slice(&12u16.to_le_bytes()); // lengthCapability
    out.extend_from_slice(&CB_CAPS_VERSION_2.to_le_bytes());
    out.extend_from_slice(&CB_USE_LONG_FORMAT_NAMES.to_le_bytes());
    out
}

fn encode_monitor_ready() -> Vec<u8> {
    encode_header(CB_MONITOR_READY, 0, 0)
}

fn encode_format_list_response(ok: bool) -> Vec<u8> {
    encode_header(
        CB_FORMAT_LIST_RESPONSE,
        if ok { CB_RESPONSE_OK } else { CB_RESPONSE_FAIL },
        0,
    )
}

fn encode_format_data_request(format_id: u32) -> Vec<u8> {
    let mut out = encode_header(CB_FORMAT_DATA_REQUEST, 0, 4);
    out.extend_from_slice(&format_id.to_le_bytes());
    out
}

fn encode_format_data_response(ok: bool, data: &[u8]) -> Vec<u8> {
    let payload = if ok { data } else { &[][..] };
    let mut out = encode_header(
        CB_FORMAT_DATA_RESPONSE,
        if ok { CB_RESPONSE_OK } else { CB_RESPONSE_FAIL },
        payload.len(),
    );
    out.extend_from_slice(payload);
    out
}

fn encode_format_list(entries: &[(u32, &str)], use_long_names: bool) -> Vec<u8> {
    let mut body = Vec::new();
    if use_long_names {
        for &(id, name) in entries {
            body.extend_from_slice(&id.to_le_bytes());
            for u in name.encode_utf16() {
                body.extend_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&0u16.to_le_bytes());
        }
    } else {
        for &(id, name) in entries {
            body.extend_from_slice(&id.to_le_bytes());
            let mut fixed = [0u8; 32];
            for (idx, u) in name.encode_utf16().take(15).enumerate() {
                fixed[idx * 2..idx * 2 + 2].copy_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&fixed);
        }
    }
    let mut out = encode_header(CB_FORMAT_LIST, 0, body.len());
    out.extend_from_slice(&body);
    out
}

fn parse_client_caps_long_names(body: &[u8]) -> bool {
    if body.len() < 4 {
        return false;
    }
    let count = u16::from_le_bytes([body[0], body[1]]) as usize;
    let mut pos = 4;
    for _ in 0..count {
        if pos + 4 > body.len() {
            break;
        }
        let set_type = u16::from_le_bytes([body[pos], body[pos + 1]]);
        let set_len = u16::from_le_bytes([body[pos + 2], body[pos + 3]]) as usize;
        if set_len < 4 || pos + set_len > body.len() {
            break;
        }
        if set_type == CB_CAPSTYPE_GENERAL && set_len >= 12 {
            let flags = u32::from_le_bytes(body[pos + 8..pos + 12].try_into().unwrap());
            return (flags & CB_USE_LONG_FORMAT_NAMES) != 0;
        }
        pos += set_len;
    }
    false
}

fn parse_format_list(
    body: &[u8],
    msg_flags: u16,
    use_long_names: bool,
) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    if use_long_names {
        let mut pos = 0;
        while pos + 4 <= body.len() {
            let id = u32::from_le_bytes(body[pos..pos + 4].try_into().unwrap());
            pos += 4;
            let mut units = Vec::new();
            while pos + 2 <= body.len() {
                let u = u16::from_le_bytes([body[pos], body[pos + 1]]);
                pos += 2;
                if u == 0 {
                    break;
                }
                units.push(u);
            }
            out.push((id, String::from_utf16_lossy(&units)));
        }
    } else if (msg_flags & CB_ASCII_NAMES) != 0 {
        for entry in body.chunks_exact(36) {
            let id = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let name_bytes = &entry[4..36];
            let end = name_bytes.iter().position(|&b| b == 0).unwrap_or(32);
            out.push((id, String::from_utf8_lossy(&name_bytes[..end]).into_owned()));
        }
    } else {
        for entry in body.chunks_exact(36) {
            let id = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            let mut units = Vec::with_capacity(16);
            for c in entry[4..36].chunks_exact(2) {
                let u = u16::from_le_bytes([c[0], c[1]]);
                if u == 0 {
                    break;
                }
                units.push(u);
            }
            out.push((id, String::from_utf16_lossy(&units)));
        }
    }
    out
}

#[derive(Clone, Copy, Debug)]
enum ClientTextSource {
    Unicode(u32),
    Ansi(u32),
}

#[derive(Clone, Copy, Debug)]
enum ClientPngSource {
    RawPng(u32),
    Dib(u32),
}

#[derive(Clone, Debug, Default)]
struct ClientOffer {
    text: Option<ClientTextSource>,
    png: Option<ClientPngSource>,
    bmp_id: Option<u32>,
    tiff_id: Option<u32>,
    jpeg_id: Option<u32>,
}

impl ClientOffer {
    fn from_formats(formats: &[(u32, String)]) -> Self {
        let mut offer = Self::default();
        for (id, name) in formats {
            let n = name.trim();
            match *id {
                CF_UNICODETEXT => offer.text = Some(ClientTextSource::Unicode(CF_UNICODETEXT)),
                CF_TEXT | CF_OEMTEXT if offer.text.is_none() => {
                    offer.text = Some(ClientTextSource::Ansi(*id));
                }
                CF_DIB => {
                    if !matches!(offer.png, Some(ClientPngSource::RawPng(_))) {
                        offer.png = Some(ClientPngSource::Dib(CF_DIB));
                    }
                }
                CF_DIBV5 if offer.png.is_none() => {
                    offer.png = Some(ClientPngSource::Dib(CF_DIBV5));
                }
                custom => {
                    if n.eq_ignore_ascii_case("PNG") || n.eq_ignore_ascii_case("image/png") {
                        offer.png = Some(ClientPngSource::RawPng(custom));
                    } else if n.eq_ignore_ascii_case("image/bmp") || n.eq_ignore_ascii_case("BMP")
                    {
                        offer.bmp_id.get_or_insert(custom);
                    } else if n.eq_ignore_ascii_case("image/tiff")
                        || n.eq_ignore_ascii_case("TIFF")
                    {
                        offer.tiff_id.get_or_insert(custom);
                    } else if n.eq_ignore_ascii_case("image/jpeg")
                        || n.eq_ignore_ascii_case("JFIF")
                    {
                        offer.jpeg_id.get_or_insert(custom);
                    }
                }
            }
        }
        offer
    }

    fn formats_mask(&self) -> u8 {
        let mut mask = 0u8;
        if self.text.is_some() {
            mask |= ClipboardFormat::Utf8Text.bit();
        }
        if self.png.is_some() {
            mask |= ClipboardFormat::ImagePng.bit();
        }
        if self.bmp_id.is_some() {
            mask |= ClipboardFormat::ImageBmp.bit();
        }
        if self.tiff_id.is_some() {
            mask |= ClipboardFormat::ImageTiff.bit();
        }
        if self.jpeg_id.is_some() {
            mask |= ClipboardFormat::ImageJpeg.bit();
        }
        mask
    }
}

#[derive(Clone, Copy, Debug)]
enum FetchTransform {
    TextUnicode,
    TextAnsi,
    Raw(ClipboardFormat),
    DibToPng,
}

#[derive(Clone, Copy, Debug)]
struct PendingClientDataReq {
    bridge_req_id: u32,
    rdp_format_id: u32,
    transform: FetchTransform,
    sent: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplyTransform {
    TextToUnicode,
    Raw,
    PngToDib,
}

#[derive(Clone, Copy, Debug)]
struct PendingGuestDataReq {
    bridge_req_id: u32,
    transform: ReplyTransform,
}

#[derive(Debug, Default)]
struct CliprdrState {
    use_long_names: bool,
    ready: bool,
    guest_formats_mask: u8,
    client_offer: ClientOffer,
    next_bridge_req_id: u32,
    /// FIFO of bridge->client `CB_FORMAT_DATA_REQUEST`s (MS-RDPECLIP allows 1 in-flight request).
    client_data_queue: VecDeque<PendingClientDataReq>,
    /// FIFO of client->bridge `ClipboardHub::request`s awaiting `ClipboardEvent::Data`.
    guest_data_queue: VecDeque<PendingGuestDataReq>,
}

impl CliprdrState {
    fn build_server_format_list_pdu(&self) -> Vec<u8> {
        let mut entries = Vec::new();
        let m = self.guest_formats_mask;
        if (m & ClipboardFormat::Utf8Text.bit()) != 0 {
            entries.push((CF_UNICODETEXT, ""));
        }
        if (m & ClipboardFormat::ImagePng.bit()) != 0 {
            if self.use_long_names {
                entries.push((SERVER_FMT_PNG, "PNG"));
                entries.push((SERVER_FMT_IMAGE_PNG, "image/png"));
            }
            entries.push((CF_DIB, ""));
        }
        if (m & ClipboardFormat::ImageJpeg.bit()) != 0 && self.use_long_names {
            entries.push((SERVER_FMT_IMAGE_JPEG, "image/jpeg"));
        }
        if (m & ClipboardFormat::ImageTiff.bit()) != 0 && self.use_long_names {
            entries.push((SERVER_FMT_IMAGE_TIFF, "image/tiff"));
        }
        if (m & ClipboardFormat::ImageBmp.bit()) != 0 && self.use_long_names {
            entries.push((SERVER_FMT_IMAGE_BMP, "image/bmp"));
        }
        encode_format_list(&entries, self.use_long_names)
    }
}

pub struct CliprdrServer {
    channels: ChannelSender,
    session: Session,
    state: Arc<Mutex<CliprdrState>>,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for CliprdrServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliprdrServer")
            .field("state", &self.state)
            .finish()
    }
}

impl_as_any!(CliprdrServer);

impl Drop for CliprdrServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl CliprdrServer {
    pub fn new(channels: ChannelSender, session: Session) -> Self {
        Self {
            channels,
            session,
            state: Arc::new(Mutex::new(CliprdrState::default())),
            stop: Arc::new(AtomicBool::new(false)),
            task: None,
        }
    }

    fn viewer_id(&self) -> Option<u64> {
        self.session.viewer.get().map(|v| v.id())
    }

    fn spawn_bridge_listener(&mut self) {
        if self.task.is_some() {
            return;
        }
        let Some(seat) = self.session.seat.clone() else {
            return;
        };
        let Some(viewer_id) = self.viewer_id() else {
            return;
        };
        let mut rx = seat.clipboard.subscribe(viewer_id);
        let channels = self.channels.clone();
        let state = self.state.clone();
        let stop = self.stop.clone();

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(async move {
                while !stop.load(Ordering::Acquire) {
                    let Some(ev) = rx.recv().await else {
                        break;
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match ev {
                        ClipboardEvent::Detached => {
                            let mut st = state.lock().unwrap();
                            st.client_offer = ClientOffer::default();
                            st.client_data_queue.clear();
                            st.guest_formats_mask = 0;
                            let mut replies: Vec<_> = st
                                .guest_data_queue
                                .drain(..)
                                .map(|_| svc_pdu(encode_format_data_response(false, &[])))
                                .collect();
                            if st.ready {
                                replies.push(svc_pdu(st.build_server_format_list_pdu()));
                            }
                            drop(st);
                            if !replies.is_empty() {
                                let _ = channels.send_svc(CHANNEL_NAME, replies);
                            }
                        }
                        ClipboardEvent::Grab { formats_mask } => {
                            let pdu = {
                                let mut st = state.lock().unwrap();
                                st.guest_formats_mask = formats_mask;
                                st.ready.then(|| st.build_server_format_list_pdu())
                            };
                            if let Some(bytes) = pdu {
                                let _ = channels.send_svc(CHANNEL_NAME, vec![svc_pdu(bytes)]);
                            }
                        }
                        ClipboardEvent::Request { request_id, format } => {
                            let resolved = {
                                let st = state.lock().unwrap();
                                match format {
                                    ClipboardFormat::Utf8Text => match st.client_offer.text {
                                        Some(ClientTextSource::Unicode(id)) => {
                                            Some((id, FetchTransform::TextUnicode))
                                        }
                                        Some(ClientTextSource::Ansi(id)) => {
                                            Some((id, FetchTransform::TextAnsi))
                                        }
                                        None => None,
                                    },
                                    ClipboardFormat::ImagePng => match st.client_offer.png {
                                        Some(ClientPngSource::RawPng(id)) => {
                                            Some((id, FetchTransform::Raw(ClipboardFormat::ImagePng)))
                                        }
                                        Some(ClientPngSource::Dib(id)) => {
                                            Some((id, FetchTransform::DibToPng))
                                        }
                                        None => None,
                                    },
                                    ClipboardFormat::ImageBmp => st
                                        .client_offer
                                        .bmp_id
                                        .map(|id| (id, FetchTransform::Raw(ClipboardFormat::ImageBmp))),
                                    ClipboardFormat::ImageTiff => st
                                        .client_offer
                                        .tiff_id
                                        .map(|id| (id, FetchTransform::Raw(ClipboardFormat::ImageTiff))),
                                    ClipboardFormat::ImageJpeg => st
                                        .client_offer
                                        .jpeg_id
                                        .map(|id| (id, FetchTransform::Raw(ClipboardFormat::ImageJpeg))),
                                }
                            };
                            let Some((rdp_fmt_id, transform)) = resolved else {
                                seat.clipboard.send_data(viewer_id, request_id, None, &[]);
                                continue;
                            };
                            let send_now = {
                                let mut st = state.lock().unwrap();
                                if !st.ready {
                                    None
                                } else {
                                    let should_send = st.client_data_queue.is_empty();
                                    st.client_data_queue.push_back(PendingClientDataReq {
                                        bridge_req_id: request_id,
                                        rdp_format_id: rdp_fmt_id,
                                        transform,
                                        sent: should_send,
                                    });
                                    should_send.then_some(rdp_fmt_id)
                                }
                            };
                            match send_now {
                                Some(id) => {
                                    if channels
                                        .send_svc(
                                            CHANNEL_NAME,
                                            vec![svc_pdu(encode_format_data_request(id))],
                                        )
                                        .is_err()
                                    {
                                        seat.clipboard.send_data(viewer_id, request_id, None, &[]);
                                    }
                                }
                                None => {
                                    if !state.lock().unwrap().ready {
                                        seat.clipboard.send_data(viewer_id, request_id, None, &[]);
                                    }
                                }
                            }
                        }
                        ClipboardEvent::Data {
                            request_id,
                            format,
                            data,
                        } => {
                            let pending = {
                                let mut st = state.lock().unwrap();
                                st.guest_data_queue
                                    .iter()
                                    .position(|q| q.bridge_req_id == request_id)
                                    .and_then(|idx| st.guest_data_queue.remove(idx))
                            };
                            let Some(pending) = pending else {
                                continue;
                            };
                            let reply_pdu = match (format, pending.transform) {
                                (Some(ClipboardFormat::Utf8Text), ReplyTransform::TextToUnicode) => {
                                    let s = String::from_utf8_lossy(&data);
                                    let utf16 = utf8_to_cf_unicodetext(&s);
                                    encode_format_data_response(true, &utf16)
                                }
                                (Some(_), ReplyTransform::Raw) => {
                                    encode_format_data_response(true, &data)
                                }
                                (Some(ClipboardFormat::ImagePng), ReplyTransform::PngToDib) => {
                                    match png_to_cf_dib(&data) {
                                        Ok(dib) => encode_format_data_response(true, &dib),
                                        Err(err) => {
                                            warn!("cliprdr: PNG->CF_DIB failed: {err:#}");
                                            encode_format_data_response(false, &[])
                                        }
                                    }
                                }
                                _ => encode_format_data_response(false, &[]),
                            };
                            let _ = channels.send_svc(CHANNEL_NAME, vec![svc_pdu(reply_pdu)]);
                        }
                    }
                }
            });
            self.task = Some(task);
        }
    }
}

impl SvcProcessor for CliprdrServer {
    fn channel_name(&self) -> ChannelName {
        CHANNEL_NAME
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.session.activate();
        self.spawn_bridge_listener();
        Ok(vec![
            svc_pdu(encode_server_capabilities()),
            svc_pdu(encode_monitor_ready()),
        ])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        if payload.len() < 8 {
            return Ok(Vec::new());
        }
        let msg_type = u16::from_le_bytes([payload[0], payload[1]]);
        let msg_flags = u16::from_le_bytes([payload[2], payload[3]]);
        let data_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
        let body = payload.get(8..8 + data_len).unwrap_or(&payload[8..]);

        match msg_type {
            CB_CLIP_CAPS => {
                let long_names = parse_client_caps_long_names(body);
                self.state.lock().unwrap().use_long_names = long_names;
                info!(long_names, "cliprdr: received client capabilities");
                Ok(Vec::new())
            }
            CB_FORMAT_LIST => {
                let (mask, initial_guest_pdu) = {
                    let mut st = self.state.lock().unwrap();
                    let was_ready = st.ready;
                    st.ready = true;
                    let formats = parse_format_list(body, msg_flags, st.use_long_names);
                    let offer = ClientOffer::from_formats(&formats);
                    let mask = offer.formats_mask();
                    st.client_offer = offer;
                    // Cancel any stale unread client requests from the previous clipboard state.
                    if let (Some(seat), Some(vid)) = (&self.session.seat, self.viewer_id()) {
                        while let Some(abandoned) = st.client_data_queue.pop_front() {
                            seat.clipboard
                                .send_data(vid, abandoned.bridge_req_id, None, &[]);
                        }
                    } else {
                        st.client_data_queue.clear();
                    }
                    let sync_guest =
                        (!was_ready && st.guest_formats_mask != 0).then(|| st.build_server_format_list_pdu());
                    (mask, sync_guest)
                };

                // Do not let an RDP client's automatic initial FormatList during handshake
                // overwrite an existing guest clipboard grab; only grab when non-empty and
                // either guest doesn't already have a pending initial sync or client actually copied.
                if let (Some(seat), Some(vid)) = (&self.session.seat, self.viewer_id()) {
                    if initial_guest_pdu.is_none() {
                        seat.clipboard.grab(vid, mask);
                    }
                }

                let mut replies = vec![svc_pdu(encode_format_list_response(true))];
                if let Some(guest_list) = initial_guest_pdu {
                    replies.push(svc_pdu(guest_list));
                }
                Ok(replies)
            }
            CB_FORMAT_LIST_RESPONSE => {
                debug!(msg_flags, "cliprdr: client acknowledged FormatList");
                Ok(Vec::new())
            }
            CB_FORMAT_DATA_REQUEST => {
                if body.len() < 4 {
                    return Ok(vec![svc_pdu(encode_format_data_response(false, &[]))]);
                }
                let requested_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let mapped = {
                    let st = self.state.lock().unwrap();
                    let m = st.guest_formats_mask;
                    match requested_id {
                        CF_UNICODETEXT if (m & ClipboardFormat::Utf8Text.bit()) != 0 => {
                            Some((ClipboardFormat::Utf8Text, ReplyTransform::TextToUnicode))
                        }
                        SERVER_FMT_PNG | SERVER_FMT_IMAGE_PNG
                            if (m & ClipboardFormat::ImagePng.bit()) != 0 =>
                        {
                            Some((ClipboardFormat::ImagePng, ReplyTransform::Raw))
                        }
                        CF_DIB if (m & ClipboardFormat::ImagePng.bit()) != 0 => {
                            Some((ClipboardFormat::ImagePng, ReplyTransform::PngToDib))
                        }
                        SERVER_FMT_IMAGE_JPEG if (m & ClipboardFormat::ImageJpeg.bit()) != 0 => {
                            Some((ClipboardFormat::ImageJpeg, ReplyTransform::Raw))
                        }
                        SERVER_FMT_IMAGE_TIFF if (m & ClipboardFormat::ImageTiff.bit()) != 0 => {
                            Some((ClipboardFormat::ImageTiff, ReplyTransform::Raw))
                        }
                        SERVER_FMT_IMAGE_BMP if (m & ClipboardFormat::ImageBmp.bit()) != 0 => {
                            Some((ClipboardFormat::ImageBmp, ReplyTransform::Raw))
                        }
                        _ => None,
                    }
                };
                let (Some((format, transform)), Some(seat), Some(vid)) =
                    (mapped, &self.session.seat, self.viewer_id())
                else {
                    return Ok(vec![svc_pdu(encode_format_data_response(false, &[]))]);
                };
                let req_id = {
                    let mut st = self.state.lock().unwrap();
                    st.next_bridge_req_id = st.next_bridge_req_id.wrapping_add(1).max(1);
                    let id = st.next_bridge_req_id;
                    st.guest_data_queue.push_back(PendingGuestDataReq {
                        bridge_req_id: id,
                        transform,
                    });
                    id
                };
                if !seat.clipboard.request(vid, req_id, format) {
                    self.state
                        .lock()
                        .unwrap()
                        .guest_data_queue
                        .retain(|q| q.bridge_req_id != req_id);
                    return Ok(vec![svc_pdu(encode_format_data_response(false, &[]))]);
                }
                Ok(Vec::new())
            }
            CB_FORMAT_DATA_RESPONSE => {
                let (front, next_to_send) = {
                    let mut st = self.state.lock().unwrap();
                    let popped = st.client_data_queue.pop_front();
                    let next = st.client_data_queue.front_mut().map(|n| {
                        n.sent = true;
                        n.rdp_format_id
                    });
                    (popped, next)
                };
                if let (Some(req), Some(seat), Some(vid)) =
                    (front, &self.session.seat, self.viewer_id())
                {
                    let ok = (msg_flags & CB_RESPONSE_OK) != 0
                        && (msg_flags & CB_RESPONSE_FAIL) == 0
                        && body.len() <= MAX_CLIPBOARD_PAYLOAD * 2;
                    if ok {
                        match req.transform {
                            FetchTransform::TextUnicode => {
                                let utf8 = cf_unicodetext_to_utf8(body);
                                seat.clipboard.send_data(
                                    vid,
                                    req.bridge_req_id,
                                    Some(ClipboardFormat::Utf8Text),
                                    utf8.as_bytes(),
                                );
                            }
                            FetchTransform::TextAnsi => {
                                let utf8 = cf_text_to_utf8(body);
                                seat.clipboard.send_data(
                                    vid,
                                    req.bridge_req_id,
                                    Some(ClipboardFormat::Utf8Text),
                                    utf8.as_bytes(),
                                );
                            }
                            FetchTransform::Raw(fmt) if body.len() <= MAX_CLIPBOARD_PAYLOAD => {
                                seat.clipboard
                                    .send_data(vid, req.bridge_req_id, Some(fmt), body);
                            }
                            FetchTransform::DibToPng => match cf_dib_to_png(body) {
                                Ok(png) if png.len() <= MAX_CLIPBOARD_PAYLOAD => {
                                    seat.clipboard.send_data(
                                        vid,
                                        req.bridge_req_id,
                                        Some(ClipboardFormat::ImagePng),
                                        &png,
                                    );
                                }
                                Ok(_) => {
                                    seat.clipboard.send_data(vid, req.bridge_req_id, None, &[]);
                                }
                                Err(err) => {
                                    warn!("cliprdr: CF_DIB->PNG failed: {err:#}");
                                    seat.clipboard.send_data(vid, req.bridge_req_id, None, &[]);
                                }
                            },
                            _ => seat.clipboard.send_data(vid, req.bridge_req_id, None, &[]),
                        }
                    } else {
                        seat.clipboard.send_data(vid, req.bridge_req_id, None, &[]);
                    }
                }
                if let Some(next_id) = next_to_send {
                    return Ok(vec![svc_pdu(encode_format_data_request(next_id))]);
                }
                Ok(Vec::new())
            }
            other => {
                debug!(msg_type = other, len = payload.len(), "cliprdr: ignoring PDU");
                Ok(Vec::new())
            }
        }
    }
}

impl SvcServerProcessor for CliprdrServer {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_long_and_short_format_lists_and_capabilities() {
        let caps = encode_server_capabilities();
        assert!(parse_client_caps_long_names(&caps[8..]));

        let long_pdu = encode_format_list(
            &[(CF_UNICODETEXT, ""), (0xC010, "PNG"), (CF_DIB, "")],
            true,
        );
        let parsed_long = parse_format_list(&long_pdu[8..], 0, true);
        assert_eq!(
            parsed_long,
            vec![
                (CF_UNICODETEXT, String::new()),
                (0xC010, "PNG".to_owned()),
                (CF_DIB, String::new()),
            ]
        );
        let offer = ClientOffer::from_formats(&parsed_long);
        assert_eq!(
            offer.formats_mask(),
            ClipboardFormat::Utf8Text.bit() | ClipboardFormat::ImagePng.bit()
        );
        // Prefer lossless raw PNG over CF_DIB when both are offered.
        assert!(matches!(offer.png, Some(ClientPngSource::RawPng(0xC010))));

        let short_pdu = encode_format_list(&[(CF_DIB, ""), (0xC099, "image/png")], false);
        let parsed_short = parse_format_list(&short_pdu[8..], 0, false);
        assert_eq!(parsed_short.len(), 2);
        assert_eq!(parsed_short[1], (0xC099, "image/png".to_owned()));
    }
}
