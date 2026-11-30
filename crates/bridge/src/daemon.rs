//! Single-threaded poll daemon bridging crosvm vhost-user-gpu + virtio-input sockets to restartable `vvv-combined` streamers.
use crate::protocol::{
    self, HEADER_LEN, InputDevice, MAX_INPUT_PAYLOAD, OutMsg, TAG_INPUT, TAG_RESIZE,
    decode_header, decode_u32,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    fs,
    io::{self, Read, Write},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};
use vhost_gpu::{DisplaySink, DmabufInfo, VenusBackend, VhostGpuServer};
use crate::Dmabuf;

const MAX_CONTROL_QUEUE: usize = 256;

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

struct LiveDmabuf {
    info: Dmabuf,
    fd: OwnedFd,
}

#[derive(Clone)]
enum LiveScanout {
    Dmabuf {
        buf_id: u64,
        timestamp_ns: u64,
    },
    Shm {
        width: u32,
        height: u32,
        timestamp_ns: u64,
        pixels: Vec<u8>,
    },
}

#[derive(Clone)]
enum LiveCursor {
    Dmabuf {
        buf_id: u64,
        x: i32,
        y: i32,
    },
    Shm {
        width: u32,
        height: u32,
        x: i32,
        y: i32,
        pixels: Vec<u8>,
    },
    Hidden,
}

impl LiveCursor {
    fn to_out_msg(&self) -> OutMsg {
        match self {
            Self::Dmabuf { buf_id, x, y } => protocol::encode_cursor_dmabuf(*buf_id, *x, *y),
            Self::Shm {
                width,
                height,
                x,
                y,
                pixels,
            } => protocol::encode_cursor_shm(*width, *height, *x, *y, pixels),
            Self::Hidden => protocol::encode_cursor_hide(),
        }
    }
}

struct StreamerConn {
    stream: UnixStream,
    read_buf: Vec<u8>,
    out_queue: VecDeque<OutMsg>,
    pending_presents: BTreeMap<u32, (u64, u64)>,
    pending_shm: BTreeMap<u32, (u32, u32, u64, Vec<u8>)>,
    pending_cursor: Option<LiveCursor>,
}

impl StreamerConn {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            read_buf: Vec::new(),
            out_queue: VecDeque::new(),
            pending_presents: BTreeMap::new(),
            pending_shm: BTreeMap::new(),
            pending_cursor: None,
        }
    }

    fn has_pending_output(&self) -> bool {
        !self.out_queue.is_empty()
            || !self.pending_presents.is_empty()
            || !self.pending_shm.is_empty()
            || self.pending_cursor.is_some()
    }
}

struct BridgeState {
    live_dmabufs: BTreeMap<u64, LiveDmabuf>,
    live_scanouts: BTreeMap<u32, LiveScanout>,
    live_cursor: Option<LiveCursor>,
    display_config: (u32, u32, u32, u32),
    mouse_stream: Option<UnixStream>,
    keyboard_stream: Option<UnixStream>,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    streamer: Option<StreamerConn>,
}

impl BridgeState {
    fn new() -> Self {
        Self {
            live_dmabufs: BTreeMap::new(),
            live_scanouts: BTreeMap::new(),
            live_cursor: None,
            display_config: (1280, 720, 96, 60),
            mouse_stream: None,
            keyboard_stream: None,
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            streamer: None,
        }
    }

    fn connect_streamer(&mut self, stream: UnixStream) -> io::Result<()> {
        if self.streamer.is_some() {
            self.disconnect_streamer();
        }
        stream.set_nonblocking(true)?;
        let mut conn = StreamerConn::new(stream);
        let (w, h, dpi, refresh_hz) = self.display_config;
        conn.out_queue
            .push_back(protocol::encode_display_config(w, h, dpi, refresh_hz));
        for (&buf_id, live) in &self.live_dmabufs {
            let dup = live.fd.try_clone()?;
            conn.out_queue
                .push_back(protocol::encode_import_dmabuf(buf_id, &live.info, dup));
        }
        for (&scanout_id, scanout) in &self.live_scanouts {
            match scanout {
                LiveScanout::Dmabuf {
                    buf_id,
                    timestamp_ns,
                } => {
                    conn.pending_presents
                        .insert(scanout_id, (*buf_id, *timestamp_ns));
                }
                LiveScanout::Shm {
                    width,
                    height,
                    timestamp_ns,
                    pixels,
                } => {
                    conn.pending_shm
                        .insert(scanout_id, (*width, *height, *timestamp_ns, pixels.clone()));
                }
            }
        }
        if let Some(cursor) = &self.live_cursor {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.streamer = Some(conn);
        self.flush_streamer();
        Ok(())
    }

    fn disconnect_streamer(&mut self) {
        self.streamer = None;
        release_held(&mut self.keyboard_stream, &mut self.pressed_keys);
        release_held(&mut self.mouse_stream, &mut self.pressed_buttons);
    }

    fn enqueue_control(&mut self, msg: OutMsg) {
        if self.streamer.is_none() {
            return;
        }
        self.flush_streamer();
        let Some(conn) = &mut self.streamer else {
            return;
        };
        if conn.out_queue.len() >= MAX_CONTROL_QUEUE {
            eprintln!("vvv-bridge: streamer control queue stalled, disconnecting");
            self.disconnect_streamer();
            return;
        }
        conn.out_queue.push_back(msg);
    }

    fn flush_streamer(&mut self) {
        let Some(conn) = &mut self.streamer else {
            return;
        };
        let res = (|| -> io::Result<()> {
            loop {
                while let Some(mut front) = conn.out_queue.pop_front() {
                    match protocol::send_msg_nonblocking(conn.stream.as_fd(), &mut front) {
                        Ok(true) => {}
                        Ok(false) => {
                            conn.out_queue.push_front(front);
                            return Ok(());
                        }
                        Err(err) => return Err(err),
                    }
                }
                if let Some(&scanout_id) = conn.pending_presents.keys().next() {
                    let (buf_id, timestamp_ns) = conn.pending_presents.remove(&scanout_id).unwrap();
                    conn.out_queue.push_back(protocol::encode_present(
                        scanout_id,
                        buf_id,
                        timestamp_ns,
                    ));
                } else if let Some(&scanout_id) = conn.pending_shm.keys().next() {
                    let (width, height, timestamp_ns, pixels) =
                        conn.pending_shm.remove(&scanout_id).unwrap();
                    conn.out_queue.push_back(protocol::encode_shm_frame(
                        scanout_id,
                        width,
                        height,
                        timestamp_ns,
                        &pixels,
                    ));
                } else if let Some(cursor) = conn.pending_cursor.take() {
                    conn.out_queue.push_back(cursor.to_out_msg());
                } else {
                    return Ok(());
                }
            }
        })();
        if res.is_err() {
            self.disconnect_streamer();
        }
    }

    fn set_display_config(&mut self, width: u32, height: u32, dpi: u32, refresh_hz: u32) {
        self.display_config = (width, height, dpi, refresh_hz);
        self.enqueue_control(protocol::encode_display_config(width, height, dpi, refresh_hz));
    }

    fn read_streamer_input(&mut self) -> Vec<(u32, u32, u32, u32)> {
        let mut disconnect = false;
        let mut events = Vec::new();
        let mut resizes = Vec::new();
        if let Some(conn) = &mut self.streamer {
            let mut tmp = [0u8; 4096];
            loop {
                match conn.stream.read(&mut tmp) {
                    Ok(0) => {
                        disconnect = true;
                        break;
                    }
                    Ok(n) => conn.read_buf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        disconnect = true;
                        break;
                    }
                }
            }
            if !disconnect {
                while conn.read_buf.len() >= HEADER_LEN {
                    let hdr: [u8; HEADER_LEN] = conn.read_buf[..HEADER_LEN].try_into().unwrap();
                    let Ok((tag, flags, len)) = decode_header(&hdr) else {
                        disconnect = true;
                        break;
                    };
                    match tag {
                        TAG_INPUT => {
                            if len == 0 || len > MAX_INPUT_PAYLOAD || len % 8 != 0 {
                                disconnect = true;
                                break;
                            }
                            let Ok(device) = InputDevice::from_flags(flags) else {
                                disconnect = true;
                                break;
                            };
                            if conn.read_buf.len() < HEADER_LEN + len {
                                break;
                            }
                            let payload = conn.read_buf[HEADER_LEN..HEADER_LEN + len].to_vec();
                            conn.read_buf.drain(..HEADER_LEN + len);
                            events.push((device, payload));
                        }
                        TAG_RESIZE => {
                            if flags != 0 || (len != 12 && len != 16) {
                                disconnect = true;
                                break;
                            }
                            if conn.read_buf.len() < HEADER_LEN + len {
                                break;
                            }
                            let p = &conn.read_buf[HEADER_LEN..HEADER_LEN + len];
                            let w = decode_u32(&p[0..4]);
                            let h = decode_u32(&p[4..8]);
                            let dpi = decode_u32(&p[8..12]);
                            let refresh_hz = if len == 16 {
                                decode_u32(&p[12..16])
                            } else {
                                60
                            };
                            conn.read_buf.drain(..HEADER_LEN + len);
                            if !(320..=7680).contains(&w)
                                || !(200..=4320).contains(&h)
                                || !(48..=768).contains(&dpi)
                                || !(24..=240).contains(&refresh_hz)
                            {
                                disconnect = true;
                                break;
                            }
                            resizes.push((w, h, dpi, refresh_hz));
                        }
                        _ => {
                            disconnect = true;
                            break;
                        }
                    }
                }
            }
        }
        if disconnect {
            self.disconnect_streamer();
            return Vec::new();
        }
        for (device, payload) in events {
            self.forward_input(device, &payload);
        }
        resizes
    }

    fn forward_input(&mut self, device: InputDevice, payload: &[u8]) {
        let (stream, held) = match device {
            InputDevice::Keyboard => (&mut self.keyboard_stream, &mut self.pressed_keys),
            InputDevice::Tablet => (&mut self.mouse_stream, &mut self.pressed_buttons),
        };
        for chunk in payload.chunks_exact(8) {
            let kind = u16::from_le_bytes([chunk[0], chunk[1]]);
            let code = u16::from_le_bytes([chunk[2], chunk[3]]);
            let value = i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            if kind == 1 {
                if value != 0 {
                    held.insert(code);
                } else {
                    held.remove(&code);
                }
            }
        }
        write_virtio(stream, payload);
    }

    fn import_dmabuf(&mut self, id: u64, dmabuf: &Dmabuf, fd: BorrowedFd<'_>) -> io::Result<()> {
        let live_fd = fd.try_clone_to_owned()?;
        if self.streamer.is_some() {
            let msg_fd = fd.try_clone_to_owned()?;
            self.enqueue_control(protocol::encode_import_dmabuf(id, dmabuf, msg_fd));
        }
        self.live_dmabufs.insert(
            id,
            LiveDmabuf {
                info: *dmabuf,
                fd: live_fd,
            },
        );
        Ok(())
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown DMA-BUF {id} on present"),
            ));
        }
        let ts = monotonic_ns();
        self.live_scanouts.insert(
            display,
            LiveScanout::Dmabuf {
                buf_id: id,
                timestamp_ns: ts,
            },
        );
        if let Some(conn) = &mut self.streamer {
            conn.pending_shm.remove(&display);
            conn.pending_presents.insert(display, (id, ts));
        }
        Ok(())
    }

    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
        let ts = monotonic_ns();
        if let Some(conn) = &mut self.streamer {
            conn.pending_presents.remove(&display);
            conn.pending_shm
                .insert(display, (width, height, ts, pixels.clone()));
        }
        self.live_scanouts.insert(
            display,
            LiveScanout::Shm {
                width,
                height,
                timestamp_ns: ts,
                pixels,
            },
        );
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown cursor DMA-BUF {id}"),
            ));
        }
        let cursor = LiveCursor::Dmabuf { buf_id: id, x, y };
        if let Some(conn) = &mut self.streamer {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
        Ok(())
    }

    fn cursor_shm(&mut self, width: u32, height: u32, pixels: &[u8], x: i32, y: i32) {
        let cursor = if width == 0 || height == 0 || pixels.is_empty() {
            LiveCursor::Hidden
        } else {
            LiveCursor::Shm {
                width,
                height,
                x,
                y,
                pixels: pixels.to_vec(),
            }
        };
        if let Some(conn) = &mut self.streamer {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
    }

    fn destroy_dmabuf(&mut self, id: u64) {
        self.live_dmabufs.remove(&id);
        self.live_scanouts.retain(
            |_, s| !matches!(s, LiveScanout::Dmabuf { buf_id, .. } if *buf_id == id),
        );
        if matches!(
            self.live_cursor,
            Some(LiveCursor::Dmabuf { buf_id, .. }) if buf_id == id
        ) {
            self.live_cursor = Some(LiveCursor::Hidden);
        }
        if let Some(conn) = &mut self.streamer {
            conn.pending_presents.retain(|_, (buf_id, _)| *buf_id != id);
            if matches!(
                conn.pending_cursor,
                Some(LiveCursor::Dmabuf { buf_id, .. }) if buf_id == id
            ) {
                conn.pending_cursor = Some(LiveCursor::Hidden);
            }
            self.enqueue_control(protocol::encode_destroy_dmabuf(id));
        }
    }

    fn scanout_removed(&mut self, display: u32) {
        self.live_scanouts.remove(&display);
        if let Some(conn) = &mut self.streamer {
            conn.pending_presents.remove(&display);
            conn.pending_shm.remove(&display);
            self.enqueue_control(protocol::encode_scanout_removed(display));
        }
    }
}

fn write_virtio(slot: &mut Option<UnixStream>, bytes: &[u8]) {
    let Some(stream) = slot.as_mut() else {
        return;
    };
    if let Err(err) = stream.write_all(bytes)
        && err.kind() != io::ErrorKind::WouldBlock
    {
        *slot = None;
    }
}

fn release_held(slot: &mut Option<UnixStream>, held: &mut BTreeSet<u16>) {
    if held.is_empty() {
        return;
    }
    let mut packet = Vec::with_capacity(held.len() * 8 + 8);
    for code in held.iter().copied() {
        packet.extend_from_slice(&1u16.to_le_bytes());
        packet.extend_from_slice(&code.to_le_bytes());
        packet.extend_from_slice(&0i32.to_le_bytes());
    }
    held.clear();
    packet.extend_from_slice(&[0u8; 8]); // SYN_REPORT
    write_virtio(slot, &packet);
}

struct BridgeSink {
    state: Rc<RefCell<BridgeState>>,
}

impl DisplaySink for BridgeSink {
    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
        self.state
            .borrow_mut()
            .frame_shm(display, width, height, pixels);
    }

    fn cursor_shm(&mut self, width: u32, height: u32, pixels: &[u8], x: i32, y: i32) {
        self.state.borrow_mut().cursor_shm(width, height, pixels, x, y);
    }

    fn import_dmabuf(&mut self, id: u64, dmabuf: &DmabufInfo, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.state.borrow_mut().import_dmabuf(id, dmabuf, fd)
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        self.state.borrow_mut().frame_dmabuf(display, id)
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32) -> io::Result<()> {
        self.state.borrow_mut().cursor_dmabuf(id, x, y)
    }

    fn destroy_dmabuf(&mut self, id: u64) {
        self.state.borrow_mut().destroy_dmabuf(id);
    }

    fn scanout_removed(&mut self, display: u32) {
        self.state.borrow_mut().scanout_removed(display);
    }
}

struct SocketCleanup(Vec<PathBuf>);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn bind_unix(path: &Path) -> io::Result<UnixListener> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn accept_latest(listener: &UnixListener, slot: &mut Option<UnixStream>) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true)?;
                *slot = Some(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn open_venus_backend() -> Result<Box<dyn VenusBackend + Send>, Box<dyn Error>> {
    match std::env::var("VVV_VENUS_BACKEND") {
        Ok(val) if val == "virgl" => Ok(Box::new(vhost_gpu::VirglVenusBackend::new()?)),
        Ok(val) if val != "rust" => Err(format!(
            "unsupported VVV_VENUS_BACKEND={val:?} (expected \"rust\" or \"virgl\")"
        )
        .into()),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(Box::new(
            venus_renderer::RustVenusBackend::new()
                .map_err(|rc| format!("RustVenusBackend init failed: {rc}"))?,
        )),
        Err(err) => Err(format!("invalid VVV_VENUS_BACKEND: {err}").into()),
    }
}

pub fn run(session_dir: &Path, shm: bool, stop: &AtomicBool) -> Result<(), Box<dyn Error>> {
    let dir = std::path::absolute(session_dir)?;
    let gpu_path = dir.join("gpu.sock");
    let backend = open_venus_backend()?;
    let mut vhost_gpu = VhostGpuServer::bind_with_backend(gpu_path.clone(), backend, shm)?;

    let state = Rc::new(RefCell::new(BridgeState::new()));
    state.borrow_mut().display_config = vhost_gpu.display_config();
    let mut sink = BridgeSink {
        state: state.clone(),
    };

    let mouse_path = dir.join("mouse.sock");
    let keyboard_path = dir.join("keyboard.sock");
    let streamer_path = dir.join("streamer.sock");
    let _cleanup = SocketCleanup(vec![
        gpu_path,
        mouse_path.clone(),
        keyboard_path.clone(),
        streamer_path.clone(),
    ]);

    let mouse_listener = bind_unix(&mouse_path)?;
    let keyboard_listener = bind_unix(&keyboard_path)?;
    // Bind streamer.sock last so startup probes waiting on it see all sockets ready.
    let streamer_listener = bind_unix(&streamer_path)?;

    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };

    while !stop.load(Ordering::Acquire) && !vhost_gpu.guest_exited() {
        let (streamer_in, streamer_out) = {
            let st = state.borrow();
            let mut fds = Vec::with_capacity(9);
            vhost_gpu.push_poll_fds(&mut fds);
            fds.push(PollFd::new(&mouse_listener, PollFlags::IN));
            fds.push(PollFd::new(&keyboard_listener, PollFlags::IN));
            fds.push(PollFd::new(&streamer_listener, PollFlags::IN));
            let streamer_idx = st.streamer.as_ref().map(|conn| {
                let idx = fds.len();
                let mut flags = PollFlags::IN;
                if conn.has_pending_output() {
                    flags |= PollFlags::OUT;
                }
                fds.push(PollFd::new(&conn.stream, flags));
                idx
            });
            if let Err(err) = poll(&mut fds, Some(&timeout)) {
                if err == rustix::io::Errno::INTR {
                    continue;
                }
                return Err(err.into());
            }
            if let Some(sfd) = streamer_idx.and_then(|i| fds.get(i)) {
                let rev = sfd.revents();
                (
                    rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR),
                    rev.contains(PollFlags::OUT),
                )
            } else {
                (false, false)
            }
        };

        let resizes = {
            let mut st = state.borrow_mut();
            accept_latest(&mouse_listener, &mut st.mouse_stream)?;
            accept_latest(&keyboard_listener, &mut st.keyboard_stream)?;
            if streamer_in {
                st.read_streamer_input()
            } else {
                Vec::new()
            }
        };

        for (w, h, dpi, refresh_hz) in resizes {
            if let Err(err) = vhost_gpu.resize(w, h, dpi, refresh_hz) {
                eprintln!(
                    "vvv-bridge: display resize to {w}x{h}@{dpi}/{refresh_hz}Hz failed: {err}"
                );
            } else {
                state
                    .borrow_mut()
                    .set_display_config(w, h, dpi, refresh_hz);
            }
        }

        vhost_gpu.poll_once(&mut sink)?;

        {
            let mut st = state.borrow_mut();
            loop {
                match streamer_listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(err) = st.connect_streamer(stream) {
                            eprintln!("vvv-bridge: streamer attach failed: {err}");
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if streamer_out || st.streamer.as_ref().is_some_and(StreamerConn::has_pending_output) {
                st.flush_streamer();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::read_frame;
    use std::io::Write;
    use std::os::fd::FromRawFd;

    fn temp_fd(contents: &[u8]) -> io::Result<OwnedFd> {
        let raw = unsafe { libc::memfd_create(c"vvv-bridge-daemon-test".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { fs::File::from_raw_fd(raw) };
        file.write_all(contents)?;
        Ok(file.into())
    }

    fn drain_available(rx: &UnixStream) -> io::Result<Vec<(u8, u8, Vec<u8>, Option<OwnedFd>)>> {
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
            match read_frame(rx.as_fd())? {
                Some(item) => out.push(item),
                None => break,
            }
        }
        Ok(out)
    }

    #[test]
    fn reconnect_replays_live_dmabuf_present_and_cursor() -> io::Result<()> {
        let mut st = BridgeState::new();
        let dmabuf = Dmabuf {
            width: 1280,
            height: 720,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 5120,
            offset: 0,
            modifier: 0x0300_0000_00e0_8014,
        };
        let fd = temp_fd(b"dmabuf-content")?;
        st.import_dmabuf(7, &dmabuf, fd.as_fd())?;
        st.frame_dmabuf(0, 7)?;
        st.cursor_dmabuf(7, 12, 34)?;

        let (tx, rx) = UnixStream::pair()?;
        st.connect_streamer(tx)?;

        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&msgs[0].2[0..4]), 1280);
        assert_eq!(msgs[1].0, protocol::TAG_IMPORT_DMABUF);
        assert_eq!(protocol::decode_u64(&msgs[1].2[0..8]), 7);
        assert!(msgs[1].3.is_some());
        assert_eq!(msgs[2].0, protocol::TAG_PRESENT);
        assert_eq!(protocol::decode_u32(&msgs[2].2[0..4]), 0);
        assert_eq!(protocol::decode_u64(&msgs[2].2[4..12]), 7);
        assert_eq!(msgs[3].0, protocol::TAG_CURSOR_DMABUF);
        assert_eq!(protocol::decode_u64(&msgs[3].2[0..8]), 7);
        Ok(())
    }

    #[test]
    fn coalesces_presents_and_purges_destroyed_buffer_before_present() -> io::Result<()> {
        let mut st = BridgeState::new();
        let dmabuf = Dmabuf {
            width: 640,
            height: 480,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 2560,
            offset: 0,
            modifier: 0,
        };
        let (tx, rx) = UnixStream::pair()?;
        st.connect_streamer(tx)?;

        let fd1 = temp_fd(b"one")?;
        let fd2 = temp_fd(b"two")?;
        st.import_dmabuf(1, &dmabuf, fd1.as_fd())?;
        st.import_dmabuf(2, &dmabuf, fd2.as_fd())?;
        // Coalesce multiple presents for scanout 0 before flushing.
        st.frame_dmabuf(0, 1)?;
        st.frame_dmabuf(0, 2)?;
        st.frame_dmabuf(0, 1)?;
        // Destroying buffer 1 must purge its pending Present and leave no stale Present after DestroyDmabuf.
        st.destroy_dmabuf(1);
        st.flush_streamer();

        let msgs = drain_available(&rx)?;
        let tags: Vec<u8> = msgs.iter().map(|m| m.0).collect();
        assert_eq!(
            tags,
            vec![
                protocol::TAG_DISPLAY_CONFIG,
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_DESTROY_DMABUF
            ]
        );
        assert_eq!(protocol::decode_u64(&msgs[3].2[0..8]), 1);

        // New Present on buffer 2 still delivers normally.
        st.frame_dmabuf(0, 2)?;
        st.flush_streamer();
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, protocol::TAG_PRESENT);
        assert_eq!(protocol::decode_u64(&msgs[0].2[4..12]), 2);
        Ok(())
    }

    #[test]
    fn decodes_resize_and_replays_display_config() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (tx, rx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        st.connect_streamer(tx)?;
        let initial = drain_available(&rx)?;
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].0, protocol::TAG_DISPLAY_CONFIG);

        protocol::send_msg_blocking(rx.as_fd(), protocol::encode_resize(864, 1024, 192, 120))?;
        // Legacy 12-byte resize payload remains accepted with a 60 Hz default.
        let mut legacy = protocol::OutMsg::new(TAG_RESIZE, 0, 12, None);
        legacy.bytes.extend_from_slice(&1280u32.to_le_bytes());
        legacy.bytes.extend_from_slice(&720u32.to_le_bytes());
        legacy.bytes.extend_from_slice(&96u32.to_le_bytes());
        protocol::send_msg_blocking(rx.as_fd(), legacy)?;

        let resizes = st.read_streamer_input();
        assert_eq!(resizes, vec![(864, 1024, 192, 120), (1280, 720, 96, 60)]);
        st.set_display_config(864, 1024, 192, 120);
        st.flush_streamer();
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&msgs[0].2[0..4]), 864);
        assert_eq!(protocol::decode_u32(&msgs[0].2[4..8]), 1024);
        assert_eq!(protocol::decode_u32(&msgs[0].2[8..12]), 192);
        assert_eq!(protocol::decode_u32(&msgs[0].2[12..16]), 120);

        let (tx2, rx2) = UnixStream::pair()?;
        rx2.set_nonblocking(true)?;
        st.connect_streamer(tx2)?;
        let replay = drain_available(&rx2)?;
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&replay[0].2[0..4]), 864);
        assert_eq!(protocol::decode_u32(&replay[0].2[12..16]), 120);
        Ok(())
    }

    #[test]
    fn disconnect_releases_held_keys_with_syn_report() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (kb_tx, mut kb_rx) = UnixStream::pair()?;
        kb_rx.set_nonblocking(true)?;
        st.keyboard_stream = Some(kb_tx);

        let (tx, _rx) = UnixStream::pair()?;
        st.connect_streamer(tx)?;

        let mut press = Vec::new();
        // Press keys 30 and 42, release 30.
        for (code, val) in [(30u16, 1i32), (42, 1), (30, 0)] {
            press.extend_from_slice(&1u16.to_le_bytes());
            press.extend_from_slice(&code.to_le_bytes());
            press.extend_from_slice(&val.to_le_bytes());
        }
        press.extend_from_slice(&[0u8; 8]);
        st.forward_input(InputDevice::Keyboard, &press);
        let mut sink = [0u8; 64];
        let n = kb_rx.read(&mut sink)?;
        assert_eq!(n, 32);

        st.disconnect_streamer();

        let mut release = [0u8; 32];
        let n = kb_rx.read(&mut release)?;
        assert_eq!(n, 16);
        assert_eq!(&release[0..8], &[1, 0, 42, 0, 0, 0, 0, 0]);
        assert_eq!(&release[8..16], &[0; 8]);
        assert!(st.pressed_keys.is_empty());
        Ok(())
    }
}
