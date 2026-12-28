//! Streamer-side client for `vvv-bridge`'s `streamer.sock`.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io,
    os::fd::{AsFd, OwnedFd},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
};
use vvv_bridge_proto::{
    ClipboardFormat, Dmabuf, MAX_CLIPBOARD_PAYLOAD,
    protocol::{
        self, CURSOR_FLAG_HOTSPOT, InputDevice, MAX_AUDIO_PAYLOAD, MAX_SEAT_MEMBERS,
        SEAT_FLAG_PROMOTING, SEAT_MEMBER_WIRE_LEN, SeatLayoutWire, SeatMemberWire, SeatProtocol,
        TAG_AUDIO_PCM, TAG_CLIPBOARD_DATA, TAG_CLIPBOARD_GRAB, TAG_CLIPBOARD_REQUEST,
        TAG_CURSOR_DMABUF, TAG_CURSOR_HIDE, TAG_CURSOR_SHM, TAG_DESTROY_DMABUF, TAG_DISPLAY_CONFIG,
        TAG_IMPORT_DMABUF, TAG_PRESENT, TAG_PRIMARY_POINTER, TAG_SCANOUT_REMOVED, TAG_SEAT_STATE,
        TAG_SHM_FRAME, decode_i32, decode_u16, decode_u32, decode_u64,
    },
    shm::{Format, Preference},
};

/// Select one gesture protocol per display configuration. Input may attach
/// before the first config arrives, especially when the mux switches guests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GestureRoute {
    #[default]
    Pending,
    Wheel,
    Contacts,
    Mac,
}

#[derive(Debug)]
pub enum BridgeEvent {
    PreviewPaused,
    ImportDmabuf {
        buf_id: u64,
        dmabuf: Dmabuf,
        fd: OwnedFd,
    },
    DestroyDmabuf {
        buf_id: u64,
    },
    Present {
        /// Keep this descriptor open until the last reader releases the frame.
        lease: Option<OwnedFd>,
        scanout_id: u32,
        buf_id: u64,
        timestamp_ns: u64,
        white_nits: u16,
    },
    ScanoutRemoved {
        scanout_id: u32,
    },
    CursorDmabuf {
        buf_id: u64,
        x: i32,
        y: i32,
        hotspot: Option<(u32, u32)>,
    },
    CursorShm {
        width: u32,
        height: u32,
        x: i32,
        y: i32,
        hotspot: Option<(u32, u32)>,
        pixels: Vec<u8>,
    },
    CursorHide,
    LeasedFrame {
        format: Format,
        preference: Option<Arc<Preference>>,
        scanout_id: u32,
        width: u32,
        height: u32,
        timestamp_ns: u64,
        lease: OwnedFd,
    },
    DisplayConfig {
        gestures: GestureRoute,
        edr_capable: bool,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    },
    AudioPcm {
        sample_rate: u32,
        channels: u16,
        pcm: Vec<u8>,
    },
    SeatState {
        self_conn_id: u64,
        promoting: bool,
        members: Vec<SeatMemberWire>,
    },
    PrimaryPointer {
        x: i32,
        y: i32,
    },
    ClipboardGrab {
        target_viewer_id: u64,
        formats_mask: u8,
    },
    ClipboardRequest {
        target_viewer_id: u64,
        request_id: u32,
        format: ClipboardFormat,
    },
    ClipboardData {
        target_viewer_id: u64,
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: Vec<u8>,
    },
}

/// Thread-safe sender for forwarding keyboard and tablet input events to `vvv-bridge`.
#[derive(Clone, Default)]
pub struct InputSender {
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl InputSender {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, stream: UnixStream) {
        *self.stream.lock().unwrap() = Some(stream);
    }

    pub fn detach(&self) {
        *self.stream.lock().unwrap() = None;
    }

    pub fn send(&self, device: InputDevice, payload: &[u8]) -> io::Result<()> {
        if payload.is_empty()
            || payload.len() % 8 != 0
            || payload.len() > protocol::MAX_INPUT_PAYLOAD
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid virtio-input payload length",
            ));
        }
        let mut guard = self.stream.lock().unwrap();
        let Some(stream) = guard.as_ref() else {
            return Ok(());
        };
        let msg = protocol::encode_input(device, payload);
        if let Err(err) = protocol::send_msg_blocking(stream.as_fd(), msg) {
            *guard = None;
            return Err(err);
        }
        Ok(())
    }

    pub fn resize(&self, width: u32, height: u32, dpi: u32, refresh_hz: u32) -> io::Result<()> {
        let mut guard = self.stream.lock().unwrap();
        let stream = guard
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "bridge disconnected"))?;
        let msg = protocol::encode_resize(width, height, dpi, refresh_hz);
        if let Err(err) = protocol::send_msg_blocking(stream.as_fd(), msg) {
            *guard = None;
            return Err(err);
        }
        Ok(())
    }

    fn send_best_effort(&self, msg: protocol::OutMsg) -> io::Result<()> {
        let mut guard = self.stream.lock().unwrap();
        let Some(stream) = guard.as_ref() else {
            return Ok(());
        };
        if let Err(err) = protocol::send_msg_blocking(stream.as_fd(), msg) {
            *guard = None;
            return Err(err);
        }
        Ok(())
    }

    pub fn seat_join(&self, client_viewer_id: u64, protocol: SeatProtocol) -> io::Result<()> {
        self.send_best_effort(protocol::encode_seat_join(client_viewer_id, protocol))
    }

    pub(crate) fn seat_hdr(&self, client_viewer_id: u64, hdr: bool) -> io::Result<()> {
        self.send_best_effort(protocol::encode_seat_hdr(client_viewer_id, hdr))
    }

    pub fn seat_leave(&self, client_viewer_id: u64) -> io::Result<()> {
        self.send_best_effort(protocol::encode_seat_leave(client_viewer_id))
    }

    pub fn seat_layout(&self, client_viewer_id: u64, layout: SeatLayoutWire) -> io::Result<()> {
        self.send_best_effort(protocol::encode_seat_layout(client_viewer_id, layout))
    }

    pub fn seat_take_control(&self, client_viewer_id: u64) -> io::Result<()> {
        self.send_best_effort(protocol::encode_seat_take_control(client_viewer_id))
    }

    pub fn pointer_pos(&self, x: i32, y: i32) -> io::Result<()> {
        self.send_best_effort(protocol::encode_pointer_pos(x, y))
    }

    pub fn clipboard_grab(&self, client_viewer_id: u64, formats_mask: u8) -> io::Result<()> {
        self.send_best_effort(protocol::encode_viewer_clipboard_grab(
            client_viewer_id,
            formats_mask,
        ))
    }

    pub fn clipboard_request(
        &self,
        client_viewer_id: u64,
        request_id: u32,
        format: ClipboardFormat,
    ) -> io::Result<()> {
        let mut guard = self.stream.lock().unwrap();
        let stream = guard
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "bridge disconnected"))?;
        let msg = protocol::encode_viewer_clipboard_request(client_viewer_id, request_id, format);
        if let Err(err) = protocol::send_msg_blocking(stream.as_fd(), msg) {
            *guard = None;
            return Err(err);
        }
        Ok(())
    }

    pub fn clipboard_data(
        &self,
        client_viewer_id: u64,
        request_id: u32,
        format: Option<ClipboardFormat>,
        data: &[u8],
    ) -> io::Result<()> {
        if data.len() > MAX_CLIPBOARD_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard payload exceeds maximum",
            ));
        }
        self.send_best_effort(protocol::encode_viewer_clipboard_data(
            client_viewer_id,
            request_id,
            format,
            data,
        ))
    }
}

pub struct BridgeClient {
    stream: UnixStream,
    video: Option<(InputSender, Arc<Preference>, Format)>,
    edr_capable: bool,
}

impl BridgeClient {
    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::subscribe(UnixStream::connect(path)?, protocol::Subscription::Viewer)
    }

    pub(crate) fn subscribe(stream: UnixStream, role: protocol::Subscription) -> io::Result<Self> {
        protocol::send_msg_blocking(stream.as_fd(), protocol::subscribe(role))?;
        Ok(Self {
            stream,
            video: None,
            edr_capable: false,
        })
    }

    pub(crate) fn enable_video(&mut self, sender: InputSender) {
        if std::env::var_os("VVV_C1_BGRA").is_none() {
            self.video = Some((sender, Arc::default(), Format::Bgra));
        }
    }

    pub fn try_clone_stream(&self) -> io::Result<UnixStream> {
        self.stream.try_clone()
    }

    /// Wait up to `timeout_ms` for the next bridge event.
    /// Returns `Ok(None)` on timeout, `Err(UnexpectedEof)` when the bridge closes.
    pub fn recv_timeout(&mut self, timeout_ms: i32) -> io::Result<Option<BridgeEvent>> {
        let ts = (timeout_ms >= 0).then(|| Timespec {
            tv_sec: i64::from(timeout_ms) / 1000,
            tv_nsec: (i64::from(timeout_ms) % 1000) * 1_000_000,
        });
        let mut fds = [PollFd::new(&self.stream, PollFlags::IN)];
        match poll(&mut fds, ts.as_ref()) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let Some((tag, flags, payload, fd)) = protocol::read_frame(self.stream.as_fd())? else {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        };
        let mut event = decode_event(tag, flags, payload, fd)?;
        if let BridgeEvent::DisplayConfig { edr_capable, .. } = &event {
            self.edr_capable = *edr_capable;
        }
        if let BridgeEvent::LeasedFrame { preference, .. } = &mut event
            && let Some((sender, wanted, sent)) = &mut self.video
        {
            let next = match wanted.get() {
                Format::Bt2020Pq10 if !self.edr_capable => Format::Bgra,
                format => format,
            };
            if next != *sent {
                sender.send_best_effort(protocol::request_format(next))?;
                *sent = next;
            }
            *preference = Some(wanted.clone());
        }
        Ok(Some(event))
    }
}

fn decode_event(
    tag: u8,
    flags: u8,
    payload: Vec<u8>,
    fd: Option<OwnedFd>,
) -> io::Result<BridgeEvent> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
    match tag {
        protocol::TAG_NEXT_FRAME
            if flags == protocol::PreviewRequest::Pause as u8
                && payload.is_empty()
                && fd.is_none() =>
        {
            Ok(BridgeEvent::PreviewPaused)
        }
        TAG_IMPORT_DMABUF => {
            let (buf_id, dmabuf) = protocol::decode_import_dmabuf(flags, &payload)?;
            let fd = fd.ok_or_else(|| invalid("ImportDmabuf missing FD"))?;
            Ok(BridgeEvent::ImportDmabuf { buf_id, dmabuf, fd })
        }
        TAG_DESTROY_DMABUF => {
            if payload.len() != 8 {
                return Err(invalid("bad DestroyDmabuf payload size"));
            }
            Ok(BridgeEvent::DestroyDmabuf {
                buf_id: decode_u64(&payload[0..8]),
            })
        }
        TAG_PRESENT => {
            let white_nits = match payload.len() {
                20 => 0,
                22 => decode_u16(&payload[20..22]),
                _ => return Err(invalid("bad Present payload size")),
            };
            if white_nits > 10_000 {
                return Err(invalid("bad Present nominal white"));
            }
            Ok(BridgeEvent::Present {
                white_nits,
                lease: fd,
                scanout_id: decode_u32(&payload[0..4]),
                buf_id: decode_u64(&payload[4..12]),
                timestamp_ns: decode_u64(&payload[12..20]),
            })
        }
        TAG_SCANOUT_REMOVED => {
            if payload.len() != 4 {
                return Err(invalid("bad ScanoutRemoved payload size"));
            }
            Ok(BridgeEvent::ScanoutRemoved {
                scanout_id: decode_u32(&payload[0..4]),
            })
        }
        TAG_CURSOR_DMABUF => {
            if flags != CURSOR_FLAG_HOTSPOT || payload.len() != 24 {
                return Err(invalid("bad CursorDmabuf flags or payload size"));
            }
            let hotspot = Some((decode_u32(&payload[16..20]), decode_u32(&payload[20..24])));
            Ok(BridgeEvent::CursorDmabuf {
                buf_id: decode_u64(&payload[0..8]),
                x: decode_i32(&payload[8..12]),
                y: decode_i32(&payload[12..16]),
                hotspot,
            })
        }
        TAG_CURSOR_SHM => {
            if flags != CURSOR_FLAG_HOTSPOT || payload.len() < 24 {
                return Err(invalid("bad CursorShm flags or header"));
            }
            let hotspot = Some((decode_u32(&payload[16..20]), decode_u32(&payload[20..24])));
            let width = decode_u32(&payload[0..4]);
            let height = decode_u32(&payload[4..8]);
            let x = decode_i32(&payload[8..12]);
            let y = decode_i32(&payload[12..16]);
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| invalid("CursorShm overflow"))?;
            let pixels = payload[24..].to_vec();
            if pixels.len() != expected {
                return Err(invalid("CursorShm pixel length mismatch"));
            }
            Ok(BridgeEvent::CursorShm {
                width,
                height,
                x,
                y,
                hotspot,
                pixels,
            })
        }
        TAG_CURSOR_HIDE => Ok(BridgeEvent::CursorHide),
        TAG_SHM_FRAME if payload.len() == 20 => {
            let format = Format::decode(flags).ok_or_else(|| invalid("unknown scanout format"))?;
            let lease = fd.ok_or_else(|| invalid("missing scanout lease"))?;
            let width = decode_u32(&payload[4..8]);
            let height = decode_u32(&payload[8..12]);
            vvv_bridge_proto::shm::validate_format(lease.as_fd(), width, height, format)?;
            Ok(BridgeEvent::LeasedFrame {
                format,
                preference: None,
                scanout_id: decode_u32(&payload[0..4]),
                width,
                height,
                timestamp_ns: decode_u64(&payload[12..20]),
                lease,
            })
        }
        TAG_DISPLAY_CONFIG => {
            if payload.len() != 16 {
                return Err(invalid("bad DisplayConfig payload size"));
            }
            Ok(BridgeEvent::DisplayConfig {
                gestures: if flags & protocol::DISPLAY_FLAG_MAC_GESTURES != 0 {
                    GestureRoute::Mac
                } else if flags & protocol::DISPLAY_FLAG_TRACKPAD != 0 {
                    GestureRoute::Contacts
                } else {
                    GestureRoute::Wheel
                },
                edr_capable: flags & protocol::DISPLAY_FLAG_EDR != 0,
                width: decode_u32(&payload[0..4]),
                height: decode_u32(&payload[4..8]),
                dpi: decode_u32(&payload[8..12]),
                refresh_hz: decode_u32(&payload[12..16]),
            })
        }
        TAG_AUDIO_PCM => {
            if payload.len() < 8 || payload.len() > MAX_AUDIO_PAYLOAD + 8 {
                return Err(invalid("bad AudioPcm payload size"));
            }
            let sample_rate = decode_u32(&payload[0..4]);
            let channels = decode_u16(&payload[4..6]);
            let format = decode_u16(&payload[6..8]);
            if sample_rate == 0 || channels == 0 || format != 0 {
                return Err(invalid("bad AudioPcm metadata"));
            }
            let pcm = payload[8..].to_vec();
            let frame_bytes = usize::from(channels) * 2;
            if pcm.len() % frame_bytes != 0 {
                return Err(invalid("unaligned AudioPcm payload"));
            }
            Ok(BridgeEvent::AudioPcm {
                sample_rate,
                channels,
                pcm,
            })
        }
        TAG_SEAT_STATE => {
            if flags & !SEAT_FLAG_PROMOTING != 0 || payload.len() < 10 {
                return Err(invalid("bad SeatState flags or header"));
            }
            let self_conn_id = decode_u64(&payload[0..8]);
            let count = usize::from(decode_u16(&payload[8..10]));
            if count > MAX_SEAT_MEMBERS || payload.len() != 10 + count * SEAT_MEMBER_WIRE_LEN {
                return Err(invalid("bad SeatState payload length"));
            }
            let mut members = Vec::with_capacity(count);
            for idx in 0..count {
                let s = &payload[10 + idx * SEAT_MEMBER_WIRE_LEN..][..SEAT_MEMBER_WIRE_LEN];
                let protocol = SeatProtocol::from_u8(s[24])?;
                let preferred = match s[25] {
                    0 => None,
                    1 => {
                        let bw = decode_u16(&s[26..28]);
                        let bh = decode_u16(&s[28..30]);
                        let lw = decode_u16(&s[30..32]);
                        let lh = decode_u16(&s[32..34]);
                        let refresh_hz = decode_u16(&s[34..36]);
                        if bw == 0 || bh == 0 || lw == 0 || lh == 0 || refresh_hz == 0 {
                            return Err(invalid("bad SeatState member layout"));
                        }
                        Some(SeatLayoutWire {
                            backing: (bw, bh),
                            logical: (lw, lh),
                            refresh_hz,
                        })
                    }
                    _ => return Err(invalid("bad SeatState has_preferred byte")),
                };
                members.push(SeatMemberWire {
                    global_id: decode_u64(&s[0..8]),
                    conn_id: decode_u64(&s[8..16]),
                    client_viewer_id: decode_u64(&s[16..24]),
                    protocol,
                    preferred,
                });
            }
            Ok(BridgeEvent::SeatState {
                self_conn_id,
                promoting: flags & SEAT_FLAG_PROMOTING != 0,
                members,
            })
        }
        TAG_PRIMARY_POINTER => {
            if flags != 0 || payload.len() != 8 {
                return Err(invalid("bad PrimaryPointer frame"));
            }
            Ok(BridgeEvent::PrimaryPointer {
                x: decode_i32(&payload[0..4]),
                y: decode_i32(&payload[4..8]),
            })
        }
        TAG_CLIPBOARD_GRAB => {
            if flags != 0 || payload.len() != 9 {
                return Err(invalid("bad ClipboardGrab frame"));
            }
            Ok(BridgeEvent::ClipboardGrab {
                target_viewer_id: decode_u64(&payload[0..8]),
                formats_mask: payload[8] & ClipboardFormat::ALL_MASK,
            })
        }
        TAG_CLIPBOARD_REQUEST => {
            if flags != 0 || payload.len() != 13 {
                return Err(invalid("bad ClipboardRequest frame"));
            }
            let format = ClipboardFormat::from_u8(payload[12])
                .ok_or_else(|| invalid("unknown ClipboardRequest format"))?;
            Ok(BridgeEvent::ClipboardRequest {
                target_viewer_id: decode_u64(&payload[0..8]),
                request_id: decode_u32(&payload[8..12]),
                format,
            })
        }
        TAG_CLIPBOARD_DATA => {
            if flags != 0 || payload.len() < 13 || (payload.len() - 13) > MAX_CLIPBOARD_PAYLOAD {
                return Err(invalid("bad ClipboardData frame"));
            }
            let format = match payload[12] {
                0 => {
                    if payload.len() != 13 {
                        return Err(invalid("ClipboardData NONE must have empty payload"));
                    }
                    None
                }
                raw => Some(
                    ClipboardFormat::from_u8(raw)
                        .ok_or_else(|| invalid("unknown ClipboardData format"))?,
                ),
            };
            Ok(BridgeEvent::ClipboardData {
                target_viewer_id: decode_u64(&payload[0..8]),
                request_id: decode_u32(&payload[8..12]),
                format,
                data: payload[13..].to_vec(),
            })
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected bridge tag {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a single isolated Linux desktop with white reporting and an idle seat"]
    fn live_linux_hdr_white_after_idle_sdr() -> anyhow::Result<()> {
        use std::{
            collections::HashMap,
            time::{Duration, Instant},
        };
        use vvv_bridge_proto::{
            ScanoutColor, VirtioInputEvent,
            input::{REL_X, encode_report},
        };

        let socket = std::env::var("VVV_BENCH_SCANOUT")?;
        let mut client = BridgeClient::connect(Path::new(&socket))?;
        let input = InputSender::new();
        input.attach(client.try_clone_stream()?);
        input.seat_join(1, SeatProtocol::Apple)?;
        let mut colors = HashMap::new();
        let mut reference = 0;
        for (hdr, movement) in [(true, 16), (false, -16), (true, 0)] {
            input.seat_hdr(1, hdr)?;
            if movement != 0 {
                input.send(
                    InputDevice::Mouse,
                    &encode_report(&[VirtioInputEvent::rel(REL_X, movement)]),
                )?;
            }
            let start = Instant::now();
            let mut sdr_seen = false;
            loop {
                // Drain SDR frames for longer than Mutter's eight-second
                // sampling window, then return to HDR without waking it.
                if sdr_seen && start.elapsed() >= Duration::from_secs(10) {
                    break;
                }
                anyhow::ensure!(
                    start.elapsed() < Duration::from_secs(15),
                    "missing calibrated display state for HDR={hdr}"
                );
                match client.recv_timeout(100)? {
                    Some(BridgeEvent::ImportDmabuf { buf_id, dmabuf, .. }) => {
                        colors.insert(buf_id, dmabuf.color);
                    }
                    Some(BridgeEvent::DestroyDmabuf { buf_id }) => {
                        colors.remove(&buf_id);
                    }
                    Some(BridgeEvent::Present {
                        buf_id, white_nits, ..
                    }) => {
                        if colors[&buf_id] != ScanoutColor::Bt2020Pq {
                            assert_eq!(white_nits, 0);
                            sdr_seen = !hdr;
                        } else if hdr && reference != 0 {
                            assert_eq!(white_nits, reference, "first PQ frame after SDR");
                            break;
                        } else if hdr && white_nits != 0 {
                            reference = white_nits;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    #[test]
    fn present_accepts_only_bounded_optional_white() {
        for nits in [0, 203, 10_000] {
            let msg = protocol::encode_present_with_white(1, 2, 3, nits);
            let payload = msg.bytes[protocol::HEADER_LEN..].to_vec();
            assert!(matches!(
                decode_event(TAG_PRESENT, 0, payload, None).unwrap(),
                BridgeEvent::Present { scanout_id: 1, buf_id: 2, timestamp_ns: 3, white_nits, .. } if white_nits == nits
            ));
        }
        for len in [19, 21, 22, 23] {
            assert!(decode_event(TAG_PRESENT, 0, vec![0xff; len], None).is_err());
        }
    }

    #[test]
    fn preview_accepts_native_video_without_a_format_preference() -> io::Result<()> {
        let (server, socket) = UnixStream::pair()?;
        let mut client = BridgeClient::subscribe(socket, protocol::Subscription::Preview)?;
        let (tag, flags, _, _) = protocol::read_frame(server.as_fd())?.unwrap();
        assert_eq!(
            (tag, flags),
            (
                protocol::TAG_SUBSCRIBE,
                protocol::Subscription::Preview as u8
            )
        );
        let fd = vvv_bridge_proto::shm::LeasePool::default()
            .publish(&[128; 12])?
            .unwrap();
        protocol::send_msg_blocking(
            server.as_fd(),
            protocol::lease_with_format(0, 4, 2, 42, fd, Format::Nv12),
        )?;
        assert!(matches!(
            client.recv_timeout(200)?,
            Some(BridgeEvent::LeasedFrame {
                format: Format::Nv12,
                preference: None,
                ..
            })
        ));
        assert!(decode_event(TAG_SHM_FRAME, Format::Bgra as u8, vec![0; 20], None).is_err());
        assert!(decode_event(TAG_SHM_FRAME, 0, vec![0; 24], None).is_err());
        Ok(())
    }

    #[test]
    fn decodes_display_config_with_and_without_refresh_hz() {
        let mut v16 = Vec::new();
        for n in [1920u32, 1080, 144, 120] {
            v16.extend_from_slice(&n.to_le_bytes());
        }
        assert!(matches!(
            decode_event(
                TAG_DISPLAY_CONFIG,
                protocol::DISPLAY_FLAG_MAC_GESTURES,
                v16.clone(),
                None
            )
            .unwrap(),
            BridgeEvent::DisplayConfig {
                gestures: GestureRoute::Mac,
                edr_capable: false,
                ..
            }
        ));
        let flags = protocol::DISPLAY_FLAG_TRACKPAD | protocol::DISPLAY_FLAG_EDR;
        assert!(matches!(
            decode_event(TAG_DISPLAY_CONFIG, flags, v16.clone(), None).unwrap(),
            BridgeEvent::DisplayConfig {
                gestures: GestureRoute::Contacts,
                edr_capable: true,
                ..
            }
        ));
        assert!(matches!(
            decode_event(TAG_DISPLAY_CONFIG, 0, v16, None).unwrap(),
            BridgeEvent::DisplayConfig {
                gestures: GestureRoute::Wheel,
                edr_capable: false,
                width: 1920,
                height: 1080,
                dpi: 144,
                refresh_hz: 120,
            }
        ));
        let mut v12 = Vec::new();
        for n in [1280u32, 720, 96] {
            v12.extend_from_slice(&n.to_le_bytes());
        }
        assert!(decode_event(TAG_DISPLAY_CONFIG, 0, v12, None).is_err());
    }

    #[test]
    fn roundtrips_audio_pcm_frame() {
        let pcm = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let msg = protocol::encode_audio_pcm(48_000, 2, &pcm);
        let payload = &msg.bytes[protocol::HEADER_LEN..];
        assert!(matches!(
            decode_event(TAG_AUDIO_PCM, 0, payload.to_vec(), None).unwrap(),
            BridgeEvent::AudioPcm {
                sample_rate: 48_000,
                channels: 2,
                pcm: got,
            } if got == pcm
        ));
        // Unaligned 5-byte stereo S16LE payload must be rejected.
        let bad = protocol::encode_audio_pcm(48_000, 2, &[1, 2, 3, 4, 5]);
        assert!(
            decode_event(
                TAG_AUDIO_PCM,
                0,
                bad.bytes[protocol::HEADER_LEN..].to_vec(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn decodes_cursor_frames_with_and_without_hotspot() {
        let dmabuf_hot = protocol::encode_cursor_dmabuf(9, -12, 34, 15, 22);
        assert!(matches!(
            decode_event(
                TAG_CURSOR_DMABUF,
                CURSOR_FLAG_HOTSPOT,
                dmabuf_hot.bytes[protocol::HEADER_LEN..].to_vec(),
                None,
            )
            .unwrap(),
            BridgeEvent::CursorDmabuf {
                buf_id: 9,
                x: -12,
                y: 34,
                hotspot: Some((15, 22)),
            }
        ));

        let mut dmabuf_legacy = Vec::new();
        dmabuf_legacy.extend_from_slice(&9u64.to_le_bytes());
        dmabuf_legacy.extend_from_slice(&(-12i32).to_le_bytes());
        dmabuf_legacy.extend_from_slice(&34i32.to_le_bytes());
        assert!(decode_event(TAG_CURSOR_DMABUF, 0, dmabuf_legacy.clone(), None).is_err());
        assert!(decode_event(TAG_CURSOR_DMABUF, CURSOR_FLAG_HOTSPOT, dmabuf_legacy, None).is_err());
        assert!(decode_event(TAG_CURSOR_DMABUF, 2, vec![0; 24], None).is_err());

        let px = [1u8, 2, 3, 4];
        let shm_hot = protocol::encode_cursor_shm(1, 1, 5, 6, 0, 1, &px);
        assert!(matches!(
            decode_event(
                TAG_CURSOR_SHM,
                CURSOR_FLAG_HOTSPOT,
                shm_hot.bytes[protocol::HEADER_LEN..].to_vec(),
                None,
            )
            .unwrap(),
            BridgeEvent::CursorShm {
                width: 1,
                height: 1,
                x: 5,
                y: 6,
                hotspot: Some((0, 1)),
                pixels,
            } if pixels == px
        ));

        let mut shm_legacy = Vec::new();
        shm_legacy.extend_from_slice(&1u32.to_le_bytes());
        shm_legacy.extend_from_slice(&1u32.to_le_bytes());
        shm_legacy.extend_from_slice(&5i32.to_le_bytes());
        shm_legacy.extend_from_slice(&6i32.to_le_bytes());
        shm_legacy.extend_from_slice(&px);
        assert!(decode_event(TAG_CURSOR_SHM, 0, shm_legacy.clone(), None).is_err());
        assert!(decode_event(TAG_CURSOR_SHM, CURSOR_FLAG_HOTSPOT, shm_legacy, None).is_err());
        assert!(decode_event(TAG_CURSOR_SHM, 2, vec![0; 28], None).is_err());
    }
}
