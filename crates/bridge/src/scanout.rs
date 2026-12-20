//! Session-lifetime `scanout.sock` listener ingesting DMA-BUF / SHM scanouts and cursor updates
//! from external GPU producers (such as `vvv-gpu`).
use crate::daemon::{BridgeState, SharedFd, bind_unix};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    net::{SendFlags, send},
};
use std::{
    collections::BTreeSet,
    io,
    os::fd::{AsFd, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::Arc,
    time::Duration,
};
use vvv_bridge_proto::{
    shm::Format,
    Dmabuf,
    protocol::{
        self as wire, CURSOR_FLAG_HOTSPOT, IMPORT_FLAG_OPAQUE_OPTIMAL, OutMsg, TAG_CURSOR_DMABUF,
        TAG_CURSOR_HIDE, TAG_CURSOR_SHM, TAG_DESTROY_DMABUF, TAG_DISPLAY_CONFIG, TAG_IMPORT_DMABUF,
        TAG_PRESENT, TAG_SCANOUT_REMOVED, TAG_SHM_FRAME, decode_i32, decode_u32, decode_u64,
    },
};

const MAX_EVENTS_PER_POLL: usize = 64;

enum ScanoutEvent {
    DisplayConfig {
        offer: u8,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    },
    ImportDmabuf {
        buf_id: u64,
        dmabuf: Dmabuf,
        fd: OwnedFd,
    },
    DestroyDmabuf {
        buf_id: u64,
    },
    Present {
        lease: Option<OwnedFd>,
        scanout_id: u32,
        buf_id: u64,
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
    ShmFrame {
        scanout_id: u32,
        width: u32,
        height: u32,
        frame: Vec<u8>,
        lease: Option<OwnedFd>,
    },
}

fn decode_scanout_event(
    tag: u8,
    flags: u8,
    frame: &mut Vec<u8>,
    fd: Option<OwnedFd>,
) -> io::Result<ScanoutEvent> {
    let payload = &frame[wire::HEADER_LEN..];
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg);
    match tag {
        TAG_DISPLAY_CONFIG => match payload.len() {
            12 => Ok(ScanoutEvent::DisplayConfig {
                offer: 0,
                width: decode_u32(&payload[0..4]),
                height: decode_u32(&payload[4..8]),
                dpi: decode_u32(&payload[8..12]),
                refresh_hz: 60,
            }),
            16 => Ok(ScanoutEvent::DisplayConfig {
                offer: flags,
                width: decode_u32(&payload[0..4]),
                height: decode_u32(&payload[4..8]),
                dpi: decode_u32(&payload[8..12]),
                refresh_hz: decode_u32(&payload[12..16]),
            }),
            _ => Err(invalid("bad DisplayConfig payload size")),
        },
        TAG_IMPORT_DMABUF => {
            let opaque_size = match (flags, payload.len()) {
                (0, 36) => None,
                (IMPORT_FLAG_OPAQUE_OPTIMAL, 44) => {
                    let sz = decode_u64(&payload[36..44]);
                    if sz == 0 {
                        return Err(invalid("ImportDmabuf opaque allocation size must be > 0"));
                    }
                    Some(sz)
                }
                _ => return Err(invalid("bad ImportDmabuf flags or payload size")),
            };
            let fd = fd.ok_or_else(|| invalid("ImportDmabuf missing FD"))?;
            Ok(ScanoutEvent::ImportDmabuf {
                buf_id: decode_u64(&payload[0..8]),
                dmabuf: Dmabuf {
                    width: decode_u32(&payload[8..12]),
                    height: decode_u32(&payload[12..16]),
                    fourcc: decode_u32(&payload[16..20]),
                    stride: decode_u32(&payload[20..24]),
                    offset: decode_u32(&payload[24..28]),
                    modifier: decode_u64(&payload[28..36]),
                    opaque_size,
                },
                fd,
            })
        }
        TAG_DESTROY_DMABUF => {
            if payload.len() != 8 {
                return Err(invalid("bad DestroyDmabuf payload size"));
            }
            Ok(ScanoutEvent::DestroyDmabuf {
                buf_id: decode_u64(&payload[0..8]),
            })
        }
        TAG_PRESENT => {
            if payload.len() != 20 {
                return Err(invalid("bad Present payload size"));
            }
            Ok(ScanoutEvent::Present {
                lease: fd,
                scanout_id: decode_u32(&payload[0..4]),
                buf_id: decode_u64(&payload[4..12]),
            })
        }
        TAG_SCANOUT_REMOVED => {
            if payload.len() != 4 {
                return Err(invalid("bad ScanoutRemoved payload size"));
            }
            Ok(ScanoutEvent::ScanoutRemoved {
                scanout_id: decode_u32(&payload[0..4]),
            })
        }
        TAG_CURSOR_DMABUF => {
            if flags != CURSOR_FLAG_HOTSPOT || payload.len() != 24 {
                return Err(invalid("bad CursorDmabuf flags or payload size"));
            }
            Ok(ScanoutEvent::CursorDmabuf {
                buf_id: decode_u64(&payload[0..8]),
                x: decode_i32(&payload[8..12]),
                y: decode_i32(&payload[12..16]),
                hotspot: Some((decode_u32(&payload[16..20]), decode_u32(&payload[20..24]))),
            })
        }
        TAG_CURSOR_SHM => {
            if flags != CURSOR_FLAG_HOTSPOT || payload.len() < 24 {
                return Err(invalid("bad CursorShm flags or payload size"));
            }
            let width = decode_u32(&payload[0..4]);
            let height = decode_u32(&payload[4..8]);
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| invalid("CursorShm pixel overflow"))?;
            if payload.len() != 24 + expected {
                return Err(invalid("CursorShm byte count mismatch"));
            }
            Ok(ScanoutEvent::CursorShm {
                width,
                height,
                x: decode_i32(&payload[8..12]),
                y: decode_i32(&payload[12..16]),
                hotspot: Some((decode_u32(&payload[16..20]), decode_u32(&payload[20..24]))),
                pixels: payload[24..].to_vec(),
            })
        }
        TAG_CURSOR_HIDE => {
            if !payload.is_empty() {
                return Err(invalid("bad CursorHide payload size"));
            }
            Ok(ScanoutEvent::CursorHide)
        }
        TAG_SHM_FRAME => {
            if payload.len() < 20 {
                return Err(invalid("bad ShmFrame payload size"));
            }
            let scanout_id = decode_u32(&payload[0..4]);
            let width = decode_u32(&payload[4..8]);
            let height = decode_u32(&payload[8..12]);
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| invalid("ShmFrame pixel overflow"))?;
            match (flags, fd.as_ref()) {
                (0, None) if payload.len() - 20 == expected => {}
                (flags, Some(lease)) if payload.len() == 20 => {
                    let format =
                        Format::decode(flags).ok_or_else(|| invalid("unknown frame format"))?;
                    vvv_bridge_proto::shm::validate_format(lease.as_fd(), width, height, format)?;
                }
                _ => return Err(invalid("invalid ShmFrame pixels or lease")),
            }
            Ok(ScanoutEvent::ShmFrame {
                scanout_id,
                width,
                height,
                frame: std::mem::take(frame),
                lease: fd,
            })
        }
        _ => Err(invalid("unexpected tag from scanout producer")),
    }
}

fn recv_scanout_nonblocking(
    stream: &UnixStream,
    frame: &mut Vec<u8>,
    progress: impl FnMut(),
) -> io::Result<Option<ScanoutEvent>> {
    let ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut fds = [PollFd::new(stream, PollFlags::IN)];
    match poll(&mut fds, Some(&ts)) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(rustix::io::Errno::INTR) => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let Some((tag, flags, fd)) = wire::read_frame_into(stream.as_fd(), frame, progress)? else {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    };
    decode_scanout_event(tag, flags, frame, fd).map(Some)
}

struct ProducerConn {
    stream: UnixStream,
    pending_out: Option<OutMsg>,
    accept_lease: bool,
    offered: bool,
    video: bool,
    format: Format,
    spare: Vec<u8>,
    buffers: BTreeSet<u64>,
    scanouts: BTreeSet<u32>,
}

pub(crate) struct ScanoutServer {
    listener: UnixListener,
    conn: Option<ProducerConn>,
    producer_mode: Option<(u32, u32, u32, u32)>,
    requested_mode: Option<(u32, u32, u32, u32)>,
    producer_exited: bool,
}

impl ScanoutServer {
    pub(crate) fn bind(path: &Path) -> io::Result<Self> {
        Ok(Self {
            listener: bind_unix(path)?,
            conn: None,
            producer_mode: None,
            requested_mode: None,
            producer_exited: false,
        })
    }

    pub(crate) fn producer_exited(&self) -> bool {
        self.producer_exited
    }

    pub(crate) fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.listener, PollFlags::IN));
        if let Some(conn) = &self.conn {
            let mut flags = PollFlags::IN;
            if conn.pending_out.is_some() || conn.accept_lease {
                flags |= PollFlags::OUT;
            }
            out.push(PollFd::new(&conn.stream, flags));
        }
    }

    pub(crate) fn request_resize(&mut self, width: u32, height: u32, dpi: u32, refresh_hz: u32) {
        let mode = (width, height, dpi, refresh_hz);
        self.requested_mode = Some(mode);
        if let Some(conn) = &mut self.conn {
            if conn
                .pending_out
                .as_ref()
                .is_none_or(|m| m.offset == 0 && m.bytes[0] == wire::TAG_RESIZE)
            {
                conn.pending_out = Some(wire::encode_resize(width, height, dpi, refresh_hz));
            }
            let _ = Self::flush_pending_out(conn, self.requested_mode);
        }
    }

    /// Cap idle sessions at `idle_hz` while preserving the active dimensions across viewer
    /// leaves and same-size reconnects.
    pub(crate) fn update_idle_refresh(
        &mut self,
        resize: Option<(u32, u32, u32, u32)>,
        primary_hz: Option<u32>,
        idle_hz: u32,
    ) {
        let Some((w, h, dpi)) = resize
            .or(self.requested_mode)
            .or(self.producer_mode)
            .map(|(w, h, dpi, _)| (w, h, dpi))
        else {
            return;
        };
        let mode = (w, h, dpi, primary_hz.unwrap_or(idle_hz));
        if self.requested_mode != Some(mode)
            && !(self.requested_mode.is_none() && self.producer_mode == Some(mode))
        {
            self.request_resize(mode.0, mode.1, mode.2, mode.3);
        }
    }

    fn flush_pending_out(
        conn: &mut ProducerConn,
        requested_mode: Option<(u32, u32, u32, u32)>,
    ) -> io::Result<()> {
        // Never interleave the acknowledgement with a partial resize.
        if conn.pending_out.is_none() && conn.accept_lease {
            conn.accept_lease = false;
            conn.pending_out = Some(wire::accept_shm_lease());
        }
        if let Some(msg) = &mut conn.pending_out {
            match send(
                &conn.stream,
                &msg.bytes[msg.offset..],
                SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
            ) {
                Ok(n) => msg.offset += n,
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            if msg.offset == msg.bytes.len() {
                conn.pending_out = requested_mode.and_then(|(w, h, dpi, hz)| {
                    let latest = wire::encode_resize(w, h, dpi, hz);
                    (msg.bytes != latest.bytes).then_some(latest)
                });
            }
        }
        Ok(())
    }

    fn detach_producer(&mut self, st: &mut BridgeState) {
        self.producer_mode = None;
        if let Some(old) = self.conn.take() {
            for scanout_id in old.scanouts {
                st.scanout_removed(scanout_id);
            }
            for buf_id in old.buffers {
                st.destroy_dmabuf(buf_id);
            }
            st.core.clear_held_inputs();
            st.flush_all_streamers();
        }
    }

    fn accept_latest(&mut self, st: &mut BridgeState) -> io::Result<()> {
        let mut accepted: Option<UnixStream> = None;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => accepted = Some(stream),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if let Some(stream) = accepted {
            self.detach_producer(st);
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let pending_out = self
                .requested_mode
                .map(|(w, h, dpi, hz)| wire::encode_resize(w, h, dpi, hz));
            let mut conn = ProducerConn {
                stream,
                pending_out,
                accept_lease: false,
                offered: false,
                video: false,
                format: Format::Bgra,
                spare: Vec::new(),
                buffers: BTreeSet::new(),
                scanouts: BTreeSet::new(),
            };
            let _ = Self::flush_pending_out(&mut conn, self.requested_mode);
            self.conn = Some(conn);
            self.producer_exited = false;
        }
        Ok(())
    }

    pub(crate) fn poll_once(&mut self, st: &mut BridgeState) -> io::Result<()> {
        self.accept_latest(st)?;
        let Some(conn) = &mut self.conn else {
            return Ok(());
        };
        // Serialize changes behind partial commands and the initial ack.
        if conn.video && !conn.accept_lease && conn.pending_out.is_none() {
            let wanted = st.core.scanout_format();
            if conn.format != wanted {
                conn.pending_out = Some(wire::request_format(wanted));
                conn.format = wanted;
            }
        }
        if let Err(err) = Self::flush_pending_out(conn, self.requested_mode) {
            eprintln!("vvv-bridge: scanout producer disconnected on write: {err}");
            self.detach_producer(st);
            self.producer_exited = true;
            return Ok(());
        }

        for _ in 0..MAX_EVENTS_PER_POLL {
            let Some(conn) = &mut self.conn else {
                break;
            };
            let event = match recv_scanout_nonblocking(&conn.stream, &mut conn.spare, || {
                if st.core.has_any_pending_output() {
                    st.flush_all_streamers();
                }
            }) {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(err) => {
                    if err.kind() != io::ErrorKind::UnexpectedEof {
                        eprintln!("vvv-bridge: scanout producer disconnected: {err}");
                    }
                    self.detach_producer(st);
                    self.producer_exited = true;
                    break;
                }
            };
            match event {
                ScanoutEvent::DisplayConfig {
                    offer,
                    width,
                    height,
                    dpi,
                    refresh_hz,
                } => {
                    if offer & wire::DISPLAY_FLAG_SHM_LEASE != 0 && !conn.offered {
                        conn.video = offer & wire::DISPLAY_FLAG_VIDEO != 0;
                        conn.offered = true;
                        conn.accept_lease = true;
                    }
                    self.producer_mode = Some((width, height, dpi, refresh_hz));
                    st.set_display_config(width, height, dpi, refresh_hz);
                }
                ScanoutEvent::ImportDmabuf { buf_id, dmabuf, fd } => {
                    if let Some(c) = &mut self.conn {
                        c.buffers.insert(buf_id);
                    }
                    st.import_dmabuf(buf_id, &dmabuf, fd.as_fd())?;
                }
                ScanoutEvent::DestroyDmabuf { buf_id } => {
                    if let Some(c) = &mut self.conn {
                        c.buffers.remove(&buf_id);
                    }
                    st.destroy_dmabuf(buf_id);
                }
                ScanoutEvent::Present {
                    lease,
                    scanout_id,
                    buf_id,
                } => {
                    if let Some(c) = &mut self.conn {
                        c.scanouts.insert(scanout_id);
                    }
                    let shared_lease = lease.map(|fd| SharedFd(Arc::new(fd)));
                    st.present_with_lease(scanout_id, buf_id, shared_lease)?;
                }
                ScanoutEvent::ShmFrame {
                    scanout_id,
                    width,
                    height,
                    frame,
                    lease,
                } => {
                    conn.scanouts.insert(scanout_id);
                    let lease = lease.map(|fd| SharedFd(Arc::new(fd)));
                    conn.spare = st.frame_shm(scanout_id, width, height, frame, lease);
                }
                ScanoutEvent::ScanoutRemoved { scanout_id } => {
                    if let Some(c) = &mut self.conn {
                        c.scanouts.remove(&scanout_id);
                    }
                    st.scanout_removed(scanout_id);
                }
                ScanoutEvent::CursorDmabuf {
                    buf_id,
                    x,
                    y,
                    hotspot,
                } => {
                    let (hx, hy) = hotspot.unwrap_or_default();
                    st.cursor_dmabuf(buf_id, x, y, hx, hy)?;
                }
                ScanoutEvent::CursorShm {
                    width,
                    height,
                    x,
                    y,
                    hotspot,
                    pixels,
                } => {
                    let (hx, hy) = hotspot.unwrap_or_default();
                    st.cursor_shm(width, height, &pixels, x, y, hx, hy);
                }
                ScanoutEvent::CursorHide => st.cursor_shm(0, 0, &[], 0, 0, 0, 0),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env, fs,
        io::{Read, Write},
        os::fd::FromRawFd,
    };

    fn temp_fd(contents: &[u8]) -> io::Result<OwnedFd> {
        let raw = unsafe { libc::memfd_create(c"vvv-scanout-test".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { fs::File::from_raw_fd(raw) };
        file.write_all(contents)?;
        Ok(file.into())
    }

    type DecodedFrame = (u8, u8, Vec<u8>, Option<OwnedFd>);

    fn drain_available(rx: &UnixStream) -> io::Result<Vec<DecodedFrame>> {
        let mut out = Vec::new();
        loop {
            let mut fds = [PollFd::new(rx, PollFlags::IN)];
            let n = poll(
                &mut fds,
                Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                }),
            )?;
            if n == 0 {
                break;
            }
            match wire::read_frame(rx.as_fd())? {
                Some(item) => out.push(item),
                None => break,
            }
        }
        Ok(out)
    }

    #[test]
    fn relays_leased_presents_replays_resize_on_reconnect_and_cleans_up_on_disconnect()
    -> io::Result<()> {
        let dir = env::temp_dir().join(format!("vvv-scanout-srv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let sock_path = dir.join("scanout.sock");

        let mut server = ScanoutServer::bind(&sock_path)?;
        let mut st = BridgeState::new();
        let (streamer_tx, streamer_rx) = UnixStream::pair()?;
        st.connect_streamer(streamer_tx)?;
        let _ = drain_available(&streamer_rx)?;

        // Viewer requests a mode before any producer attaches.
        server.request_resize(2560, 1440, 144, 120);

        // Producer 1 connects, receives replayed Resize, imports DMA-BUF, and presents with lease.
        let mut prod1 = UnixStream::connect(&sock_path)?;
        server.poll_once(&mut st)?;
        assert!(!server.producer_exited());

        let mut resize_raw = [0u8; wire::HEADER_LEN + 16];
        prod1.read_exact(&mut resize_raw)?;
        assert_eq!(
            wire::decode_streamer_command(&resize_raw),
            wire::DecodeFrame::Complete {
                value: wire::StreamerCommand::Resize {
                    width: 2560,
                    height: 1440,
                    dpi: 144,
                    refresh_hz: 120,
                },
                consumed: wire::HEADER_LEN + 16,
            }
        );

        let info = Dmabuf {
            width: 2560,
            height: 1440,
            fourcc: u32::from_le_bytes(*b"XR24"),
            stride: 2560 * 4,
            offset: 0,
            modifier: 0,
            opaque_size: None,
        };
        wire::send_msg_blocking(
            prod1.as_fd(),
            wire::encode_import_dmabuf_with_fd(7, &info, temp_fd(b"buf7")?),
        )?;
        let (lease_rd, lease_wr) = io::pipe()?;
        let mut present = wire::encode_present(0, 7, 42);
        present.fd = Some(lease_wr.into());
        wire::send_msg_blocking(prod1.as_fd(), present)?;

        server.poll_once(&mut st)?;
        let frames = drain_available(&streamer_rx)?;
        let tags: Vec<u8> = frames.iter().map(|m| m.0).collect();
        assert_eq!(tags, vec![wire::TAG_IMPORT_DMABUF, wire::TAG_PRESENT]);
        assert!(
            frames[1].3.is_some(),
            "streamer must receive cloned lease FD"
        );
        drop(frames);

        // Producer 1 disconnects: bridge emits ScanoutRemoved + DestroyDmabuf and releases cached lease.
        drop(prod1);
        server.poll_once(&mut st)?;
        assert!(server.producer_exited());
        let teardown = drain_available(&streamer_rx)?;
        let teardown_tags: Vec<u8> = teardown.iter().map(|m| m.0).collect();
        assert_eq!(
            teardown_tags,
            vec![wire::TAG_SCANOUT_REMOVED, wire::TAG_DESTROY_DMABUF]
        );
        let mut buf = [0u8; 1];
        assert_eq!(
            (&lease_rd).read(&mut buf)?,
            0,
            "lease must reach EOF once streamer and bridge drop it"
        );

        // Producer 2 reconnects (e.g. respawned vvv-gpu) and immediately gets the active viewer mode.
        let mut prod2 = UnixStream::connect(&sock_path)?;
        server.poll_once(&mut st)?;
        assert!(!server.producer_exited());
        prod2.read_exact(&mut resize_raw)?;
        assert!(matches!(
            wire::decode_streamer_command(&resize_raw),
            wire::DecodeFrame::Complete {
                value: wire::StreamerCommand::Resize {
                    width: 2560,
                    height: 1440,
                    ..
                },
                ..
            }
        ));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn video_requires_agreement_and_late_bitmap_readers_get_bgra() -> io::Result<()> {
        use vvv_bridge_proto::shm;
        let dir = env::temp_dir().join(format!("vvv-video-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("scanout.sock");
        let mut server = ScanoutServer::bind(&path)?;
        let mut st = BridgeState::new();
        let producer = UnixStream::connect(&path)?;
        producer.set_read_timeout(Some(Duration::from_secs(2)))?;
        wire::send_msg_blocking(producer.as_fd(), wire::encode_video_offer(4, 2, 96, 60))?;
        server.poll_once(&mut st)?;
        server.poll_once(&mut st)?;
        assert_eq!(
            wire::read_frame(producer.as_fd())?.unwrap().0,
            wire::TAG_ACCEPT_SHM_LEASE
        );
        let (tx, video) = UnixStream::pair()?;
        let id = st.connect_streamer(tx)?;
        drain_available(&video)?;
        let request = wire::request_format(Format::Nv12);
        st.core.feed_streamer_bytes(id, &request.bytes, 0);
        assert_eq!(st.core.scanout_format(), Format::Bgra);
        st.core
            .feed_streamer_bytes(id, &wire::accept_shm_lease().bytes, 0);
        st.core.feed_streamer_bytes(id, &request.bytes, 0);
        server.poll_once(&mut st)?;
        let msg = wire::read_frame(producer.as_fd())?.unwrap();
        assert_eq!(
            (msg.0, msg.1),
            (wire::TAG_SCANOUT_FORMAT, Format::Nv12 as u8)
        );
        // SAFETY: memfd_create returns a new owned file description.
        let raw = unsafe {
            libc::memfd_create(
                c"video".as_ptr(),
                libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
            )
        };
        assert!(raw >= 0);
        let mut writer = unsafe { fs::File::from_raw_fd(raw) };
        writer.write_all(&[128; 12])?;
        shm::seal(&writer)?;
        let fd = shm::lend(&writer)?;
        assert!(shm::validate_format(fd.as_fd(), 4, 2, Format::Yuv444).is_err());
        wire::send_msg_blocking(
            producer.as_fd(),
            wire::lease_with_format(0, 4, 2, 77, fd, Format::Nv12),
        )?;
        server.poll_once(&mut st)?;
        let msg = drain_available(&video)?.pop().unwrap();
        assert_eq!(msg.1, Format::Nv12 as u8);
        assert!(msg.3.is_some());
        let (tx, legacy) = UnixStream::pair()?;
        let other = st.connect_streamer(tx)?;
        let msg = drain_available(&legacy)?.pop().unwrap();
        assert_eq!(msg.1, 0);
        assert!(msg.3.is_none());
        assert_eq!(&msg.2[20..], &[128, 128, 128, 255].repeat(8));
        server.poll_once(&mut st)?;
        assert_eq!(
            wire::read_frame(producer.as_fd())?.unwrap().1,
            Format::Bgra as u8
        );
        let _ = st.core.disconnect_streamer(other, 0);
        assert_eq!(st.core.scanout_format(), Format::Nv12);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn leased_scanout_supports_mixed_clients_and_releases_on_last_close() -> io::Result<()> {
        use vvv_bridge_proto::shm;
        let dir = env::temp_dir().join(format!("vvv-lease-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("scanout.sock");
        let mut server = ScanoutServer::bind(&path)?;
        let mut st = BridgeState::new();
        let producer = UnixStream::connect(&path)?;
        producer.set_read_timeout(Some(Duration::from_secs(2)))?;
        wire::send_msg_blocking(producer.as_fd(), wire::encode_shm_offer(640, 480, 96, 60))?;
        server.poll_once(&mut st)?;
        server.poll_once(&mut st)?;
        let ack = wire::read_frame(producer.as_fd())?.unwrap();
        assert_eq!(
            (ack.0, ack.1, ack.2.len()),
            (wire::TAG_ACCEPT_SHM_LEASE, 0, 0)
        );
        let (tx, legacy) = UnixStream::pair()?;
        st.connect_streamer(tx)?;
        let (tx, modern) = UnixStream::pair()?;
        let id = st.connect_streamer(tx)?;
        assert_eq!(
            drain_available(&modern)?[0].1,
            wire::DISPLAY_FLAG_SHM_LEASE | wire::DISPLAY_FLAG_VIDEO
        );
        drain_available(&legacy)?;
        st.core
            .feed_streamer_bytes(id, &wire::accept_shm_lease().bytes, 0);
        // SAFETY: memfd_create returns a new, owned descriptor.
        let raw = unsafe {
            libc::memfd_create(
                c"lease".as_ptr(),
                libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
            )
        };
        assert!(raw >= 0);
        let mut writer = unsafe { fs::File::from_raw_fd(raw) };
        writer.write_all(&[5; 16])?;
        let unsealed = shm::lend(&writer)?;
        assert!(shm::validate(unsealed.as_fd(), 2, 2).is_err());
        drop(unsealed);
        shm::seal(&writer)?;
        assert!(shm::validate(writer.as_fd(), 2, 2).is_err());
        let msg = wire::leased_frame(0, 2, 2, 77, shm::lend(&writer)?);
        assert!(shm::validate(msg.fd.as_ref().unwrap().as_fd(), 2, 3).is_err());
        assert!(
            decode_scanout_event(
                TAG_SHM_FRAME,
                wire::SHM_FLAG_LEASE,
                &mut msg.bytes.clone(),
                None
            )
            .is_err()
        );
        wire::send_msg_blocking(producer.as_fd(), msg)?;
        assert!(!shm::released(&writer));
        server.poll_once(&mut st)?;
        let (tag, flags, data, fd) = drain_available(&legacy)?.pop().unwrap();
        assert_eq!((tag, flags), (TAG_SHM_FRAME, 0));
        assert!(fd.is_none());
        assert_eq!(&data[20..], &[5; 16]);
        let (tag, flags, header, fd) = drain_available(&modern)?.pop().unwrap();
        assert_eq!((tag, flags), (TAG_SHM_FRAME, wire::SHM_FLAG_LEASE));
        assert_eq!(header, &data[..20]);
        let lease = fd.unwrap();
        let copy = lease.try_clone()?;
        // SAFETY: the test controls the producer and honors the lock.
        let map = unsafe { shm::Mapping::new(lease, 2, 2)? };
        let (tx, late) = UnixStream::pair()?;
        st.connect_streamer(tx)?;
        assert_eq!(drain_available(&late)?.pop().unwrap().2, data);
        drop(producer);
        server.poll_once(&mut st)?;
        assert_eq!(map.as_ref(), &[5; 16]);
        assert!(!shm::released(&writer));
        drop(map);
        assert!(!shm::released(&writer));
        drop(copy);
        assert!(shm::released(&writer));
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn shm_relay_reuses_storage_and_preserves_wire_timestamp() -> io::Result<()> {
        let (producer, relay) = UnixStream::pair()?;
        let mut storage = vec![0; 4096];
        let base = storage.as_ptr();
        for width in [12, 4, 24] {
            let data = vec![width as u8; width as usize * 8];
            let msg = wire::encode_shm_frame(1, width, 2, 12345, &data);
            let expected = msg.bytes.clone();
            wire::send_msg_blocking(producer.as_fd(), msg)?;
            let Some(ScanoutEvent::ShmFrame { frame, .. }) =
                recv_scanout_nonblocking(&relay, &mut storage, || {})?
            else {
                panic!("missing SHM frame");
            };
            assert_eq!(frame.as_ptr(), base);
            assert_eq!(frame, expected);
            storage = frame;
        }
        wire::send_msg_blocking(producer.as_fd(), wire::encode_shm_frame(0, 1, 1, 0, &[1]))?;
        assert!(
            matches!(recv_scanout_nonblocking(&relay, &mut storage, || {}), Err(e)
            if e.kind() == io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn relay_can_flush_a_previous_frame_before_the_next_frame_is_complete() -> io::Result<()> {
        use std::sync::mpsc;
        let (mut producer, relay) = UnixStream::pair()?;
        relay.set_read_timeout(Some(Duration::from_secs(3)))?;
        let data = vec![0x5a; 1024 * 512 * 4];
        let msg = wire::encode_shm_frame(1, 1024, 512, 6789, &data);
        let split = wire::HEADER_LEN + wire::SHM_RELAY_CHUNK;
        let (resume, wait) = mpsc::channel();
        producer.write_all(&msg.bytes[..wire::HEADER_LEN])?;
        let writer = std::thread::spawn(move || -> io::Result<()> {
            producer.write_all(&msg.bytes[wire::HEADER_LEN..split])?;
            // Withhold the rest of the frame until the relay services output.
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
            producer.write_all(&msg.bytes[split..])
        });
        let mut flushes = 0;
        let mut storage = Vec::new();
        let event = recv_scanout_nonblocking(&relay, &mut storage, || {
            if flushes == 0 {
                resume.send(()).unwrap();
            }
            flushes += 1;
        })?;
        writer.join().unwrap()?;
        let Some(ScanoutEvent::ShmFrame { frame, .. }) = event else {
            panic!("missing SHM frame");
        };
        assert!(flushes > 0);
        assert_eq!(&frame[wire::HEADER_LEN + 20..], &data);
        Ok(())
    }

    #[test]
    fn idle_and_same_size_reconnect_preserve_dimensions() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("vvv-scanout-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let sock_path = dir.join("scanout.sock");
        let mut server = ScanoutServer::bind(&sock_path)?;

        server.update_idle_refresh(None, None, 30);
        assert_eq!(server.requested_mode, None);

        server.producer_mode = Some((3840, 2160, 192, 30));
        server.update_idle_refresh(None, None, 30);
        assert_eq!(server.requested_mode, None);
        server.update_idle_refresh(None, Some(60), 30);
        assert_eq!(server.requested_mode, Some((3840, 2160, 192, 60)));

        server.update_idle_refresh(Some((1952, 1664, 192, 120)), Some(120), 30);
        for (primary, hz) in [(None, 30), (Some(60), 60), (Some(120), 120), (None, 30)] {
            server.update_idle_refresh(None, primary, 30);
            assert_eq!(server.requested_mode, Some((1952, 1664, 192, hz)));
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
