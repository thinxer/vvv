//! Single-threaded poll daemon bridging crosvm vhost-user-gpu + virtio-input sockets to restartable `vvv-combined` streamers.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    fs,
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use vhost_gpu::{DisplaySink, DmabufInfo, VenusBackend, VhostGpuServer};
use vhost_rtc::VhostRtcServer;
use vhost_snd::VhostSndServer;
use vvv_bridge_proto::{
    Dmabuf, VirtioInputEvent,
    input::{EV_KEY, KEY_POWER, encode_report, iter_events},
    protocol::{
        self, DecodeFrame, InputDevice, OutMsg, StreamerCommand, decode_streamer_command,
    },
};

const MAX_CONTROL_QUEUE: usize = 256;
const MAX_AUDIO_QUEUE: usize = 16;
const MAX_VIRTIO_PENDING_BYTES: usize = 64 * 1024;

fn build_power_button_packet() -> Vec<u8> {
    let mut packet = encode_report(&[VirtioInputEvent::key(KEY_POWER, true)]);
    packet.extend_from_slice(&encode_report(&[VirtioInputEvent::key(KEY_POWER, false)]));
    packet
}

fn dmabuf_from_info(info: &DmabufInfo) -> Dmabuf {
    Dmabuf {
        width: info.width,
        height: info.height,
        fourcc: info.fourcc,
        stride: info.stride,
        offset: info.offset,
        modifier: info.modifier,
        opaque_size: info.opaque_size,
    }
}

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

fn stall_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("VVV_TRACE_STALL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    })
}

#[derive(Clone)]
struct SharedFd(Arc<OwnedFd>);

impl AsFd for SharedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

struct LiveDmabuf<F> {
    info: Dmabuf,
    fd: F,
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
        hot_x: u32,
        hot_y: u32,
    },
    Shm {
        width: u32,
        height: u32,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
        pixels: Vec<u8>,
    },
    Hidden,
}

impl LiveCursor {
    fn to_out_msg<F>(&self) -> OutMsg<F> {
        match self {
            Self::Dmabuf {
                buf_id,
                x,
                y,
                hot_x,
                hot_y,
            } => protocol::encode_cursor_dmabuf(*buf_id, *x, *y, *hot_x, *hot_y).cast_no_fd(),
            Self::Shm {
                width,
                height,
                x,
                y,
                hot_x,
                hot_y,
                pixels,
            } => protocol::encode_cursor_shm(*width, *height, *x, *y, *hot_x, *hot_y, pixels)
                .cast_no_fd(),
            Self::Hidden => protocol::encode_cursor_hide().cast_no_fd(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VirtioWrite {
    device: InputDevice,
    bytes: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StreamerFeedResult {
    writes: Vec<VirtioWrite>,
    resizes: Vec<(u32, u32, u32, u32)>,
    disconnected: bool,
}

struct StreamerCore<F> {
    read_buf: Vec<u8>,
    out_queue: VecDeque<OutMsg<F>>,
    pending_presents: BTreeMap<u32, (u64, u64)>,
    pending_shm: BTreeMap<u32, (u32, u32, u64, Vec<u8>)>,
    pending_audio: VecDeque<(u32, u16, Vec<u8>)>,
    pending_cursor: Option<LiveCursor>,
}

impl<F> Default for StreamerCore<F> {
    fn default() -> Self {
        Self {
            read_buf: Vec::new(),
            out_queue: VecDeque::new(),
            pending_presents: BTreeMap::new(),
            pending_shm: BTreeMap::new(),
            pending_audio: VecDeque::new(),
            pending_cursor: None,
        }
    }
}

impl<F> StreamerCore<F> {
    fn has_pending_output(&self) -> bool {
        !self.out_queue.is_empty()
            || !self.pending_presents.is_empty()
            || !self.pending_shm.is_empty()
            || !self.pending_audio.is_empty()
            || self.pending_cursor.is_some()
    }
}

struct BridgeCore<F> {
    live_dmabufs: BTreeMap<u64, LiveDmabuf<F>>,
    live_scanouts: BTreeMap<u32, LiveScanout>,
    live_cursor: Option<LiveCursor>,
    display_config: (u32, u32, u32, u32),
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    pressed_mouse_buttons: BTreeSet<u16>,
    pressed_gamepad_buttons: BTreeSet<u16>,
    streamer: Option<StreamerCore<F>>,
}

impl<F: Clone> BridgeCore<F> {
    fn new() -> Self {
        Self {
            live_dmabufs: BTreeMap::new(),
            live_scanouts: BTreeMap::new(),
            live_cursor: None,
            display_config: (1280, 720, 96, 60),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            pressed_mouse_buttons: BTreeSet::new(),
            pressed_gamepad_buttons: BTreeSet::new(),
            streamer: None,
        }
    }

    fn set_initial_display_config(&mut self, cfg: (u32, u32, u32, u32)) {
        self.display_config = cfg;
    }

    fn is_connected(&self) -> bool {
        self.streamer.is_some()
    }

    fn has_pending_output(&self) -> bool {
        self.streamer
            .as_ref()
            .is_some_and(StreamerCore::has_pending_output)
    }

    fn connect_streamer(&mut self) -> Vec<VirtioWrite> {
        let writes = if self.streamer.is_some() {
            self.disconnect_streamer()
        } else {
            Vec::new()
        };
        let mut conn = StreamerCore::default();
        let (w, h, dpi, refresh_hz) = self.display_config;
        conn.out_queue
            .push_back(protocol::encode_display_config(w, h, dpi, refresh_hz).cast_no_fd());
        for (&buf_id, live) in &self.live_dmabufs {
            conn.out_queue.push_back(protocol::encode_import_dmabuf_with_fd(
                buf_id,
                &live.info,
                live.fd.clone(),
            ));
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
        writes
    }

    fn disconnect_streamer(&mut self) -> Vec<VirtioWrite> {
        self.streamer = None;
        let mut writes = Vec::new();
        for (device, held) in [
            (InputDevice::Keyboard, &mut self.pressed_keys),
            (InputDevice::Tablet, &mut self.pressed_buttons),
            (InputDevice::Mouse, &mut self.pressed_mouse_buttons),
            (InputDevice::Gamepad, &mut self.pressed_gamepad_buttons),
        ] {
            if let Some(pkt) = build_release_packet(held) {
                writes.push(VirtioWrite { device, bytes: pkt });
            }
        }
        writes
    }

    fn enqueue_control(&mut self, msg: OutMsg<F>) -> Vec<VirtioWrite> {
        let Some(conn) = &mut self.streamer else {
            return Vec::new();
        };
        if conn.out_queue.len() >= MAX_CONTROL_QUEUE {
            eprintln!("vvv-bridge: streamer control queue stalled, disconnecting");
            return self.disconnect_streamer();
        }
        conn.out_queue.push_back(msg);
        Vec::new()
    }

    fn next_outbound(&mut self) -> Option<OutMsg<F>> {
        let conn = self.streamer.as_mut()?;
        if let Some(front) = conn.out_queue.pop_front() {
            return Some(front);
        }
        if let Some(&scanout_id) = conn.pending_presents.keys().next() {
            let (buf_id, timestamp_ns) = conn.pending_presents.remove(&scanout_id).unwrap();
            return Some(protocol::encode_present(scanout_id, buf_id, timestamp_ns).cast_no_fd());
        }
        if let Some(&scanout_id) = conn.pending_shm.keys().next() {
            let (width, height, timestamp_ns, pixels) = conn.pending_shm.remove(&scanout_id).unwrap();
            return Some(
                protocol::encode_shm_frame(scanout_id, width, height, timestamp_ns, &pixels)
                    .cast_no_fd(),
            );
        }
        if let Some((sample_rate, channels, pcm)) = conn.pending_audio.pop_front() {
            return Some(protocol::encode_audio_pcm(sample_rate, channels, &pcm).cast_no_fd());
        }
        conn.pending_cursor.take().map(|c| c.to_out_msg())
    }

    fn requeue_outbound(&mut self, msg: OutMsg<F>) {
        if let Some(conn) = &mut self.streamer {
            conn.out_queue.push_front(msg);
        }
    }

    fn set_display_config(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    ) -> Vec<VirtioWrite> {
        self.display_config = (width, height, dpi, refresh_hz);
        self.enqueue_control(protocol::encode_display_config(width, height, dpi, refresh_hz).cast_no_fd())
    }

    fn import_dmabuf(&mut self, id: u64, dmabuf: &Dmabuf, fd: F) -> Vec<VirtioWrite> {
        let writes = if self.streamer.is_some() {
            self.enqueue_control(protocol::encode_import_dmabuf_with_fd(id, dmabuf, fd.clone()))
        } else {
            Vec::new()
        };
        self.live_dmabufs
            .insert(id, LiveDmabuf { info: *dmabuf, fd });
        writes
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64, timestamp_ns: u64) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown DMA-BUF {id} on present"),
            ));
        }
        self.live_scanouts.insert(
            display,
            LiveScanout::Dmabuf {
                buf_id: id,
                timestamp_ns,
            },
        );
        if let Some(conn) = &mut self.streamer {
            conn.pending_shm.remove(&display);
            conn.pending_presents.insert(display, (id, timestamp_ns));
        }
        Ok(())
    }

    fn frame_shm(
        &mut self,
        display: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        timestamp_ns: u64,
    ) {
        if let Some(conn) = &mut self.streamer {
            conn.pending_presents.remove(&display);
            conn.pending_shm
                .insert(display, (width, height, timestamp_ns, pixels.clone()));
        }
        self.live_scanouts.insert(
            display,
            LiveScanout::Shm {
                width,
                height,
                timestamp_ns,
                pixels,
            },
        );
    }

    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        let Some(conn) = &mut self.streamer else {
            return;
        };
        if pcm.is_empty() {
            return;
        }
        if conn.pending_audio.len() >= MAX_AUDIO_QUEUE {
            conn.pending_audio.pop_front();
        }
        conn.pending_audio
            .push_back((sample_rate, channels, pcm.to_vec()));
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown cursor DMA-BUF {id}"),
            ));
        }
        let cursor = LiveCursor::Dmabuf {
            buf_id: id,
            x,
            y,
            hot_x,
            hot_y,
        };
        if let Some(conn) = &mut self.streamer {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
        Ok(())
    }

    fn cursor_shm(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) {
        let cursor = if width == 0 || height == 0 || pixels.is_empty() {
            LiveCursor::Hidden
        } else {
            LiveCursor::Shm {
                width,
                height,
                x,
                y,
                hot_x,
                hot_y,
                pixels: pixels.to_vec(),
            }
        };
        if let Some(conn) = &mut self.streamer {
            conn.pending_cursor = Some(cursor.clone());
        }
        self.live_cursor = Some(cursor);
    }

    fn begin_destroy_dmabuf(&mut self, id: u64) -> Option<OutMsg<F>> {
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
        let conn = self.streamer.as_mut()?;
        conn.pending_presents.retain(|_, (buf_id, _)| *buf_id != id);
        if matches!(
            conn.pending_cursor,
            Some(LiveCursor::Dmabuf { buf_id, .. }) if buf_id == id
        ) {
            conn.pending_cursor = Some(LiveCursor::Hidden);
        }
        Some(protocol::encode_destroy_dmabuf(id).cast_no_fd())
    }

    #[cfg(test)]
    fn destroy_dmabuf(&mut self, id: u64) -> Vec<VirtioWrite> {
        if let Some(msg) = self.begin_destroy_dmabuf(id) {
            self.enqueue_control(msg)
        } else {
            Vec::new()
        }
    }

    fn begin_scanout_removed(&mut self, display: u32) -> Option<OutMsg<F>> {
        self.live_scanouts.remove(&display);
        let conn = self.streamer.as_mut()?;
        conn.pending_presents.remove(&display);
        conn.pending_shm.remove(&display);
        Some(protocol::encode_scanout_removed(display).cast_no_fd())
    }

    #[cfg(test)]
    fn scanout_removed(&mut self, display: u32) -> Vec<VirtioWrite> {
        if let Some(msg) = self.begin_scanout_removed(display) {
            self.enqueue_control(msg)
        } else {
            Vec::new()
        }
    }

    fn apply_input(&mut self, device: InputDevice, payload: &[u8]) -> VirtioWrite {
        let held = match device {
            InputDevice::Keyboard => &mut self.pressed_keys,
            InputDevice::Tablet => &mut self.pressed_buttons,
            InputDevice::Mouse => &mut self.pressed_mouse_buttons,
            InputDevice::Gamepad => &mut self.pressed_gamepad_buttons,
        };
        for ev in iter_events(payload) {
            if ev.kind == EV_KEY {
                if ev.value != 0 {
                    held.insert(ev.code);
                } else {
                    held.remove(&ev.code);
                }
            }
        }
        VirtioWrite {
            device,
            bytes: payload.to_vec(),
        }
    }

    fn feed_streamer_bytes(&mut self, chunk: &[u8]) -> StreamerFeedResult {
        let mut out = StreamerFeedResult::default();
        let Some(conn) = &mut self.streamer else {
            return out;
        };
        conn.read_buf.extend_from_slice(chunk);
        loop {
            let buf = &self.streamer.as_ref().unwrap().read_buf;
            match decode_streamer_command(buf) {
                DecodeFrame::Incomplete => break,
                DecodeFrame::Invalid(reason) => {
                    eprintln!("vvv-bridge: invalid streamer frame ({reason}), disconnecting");
                    out.resizes.clear();
                    out.writes.extend(self.disconnect_streamer());
                    out.disconnected = true;
                    break;
                }
                DecodeFrame::Complete { value, consumed } => {
                    self.streamer.as_mut().unwrap().read_buf.drain(..consumed);
                    match value {
                        StreamerCommand::Input { device, events } => {
                            out.writes.push(self.apply_input(device, &events));
                        }
                        StreamerCommand::Resize {
                            width,
                            height,
                            dpi,
                            refresh_hz,
                        } => {
                            out.resizes.push((width, height, dpi, refresh_hz));
                        }
                    }
                }
            }
        }
        out
    }
}

struct VirtioStream {
    stream: UnixStream,
    pending: VecDeque<u8>,
}

impl VirtioStream {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            pending: VecDeque::new(),
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Flush queued bytes without blocking. Returns `false` if the stream errored/closed.
    fn flush(&mut self) -> bool {
        while !self.pending.is_empty() {
            let slice = self.pending.as_slices().0;
            match self.stream.write(slice) {
                Ok(0) => return false,
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        true
    }

    /// Write an entire packet aligned to 8-byte `virtio_input_event` boundaries.
    /// Any partial write remainder is buffered in `pending` so framing never desynchronizes;
    /// if the queue is already full before starting a new packet, the whole new packet is dropped.
    fn write_packet(&mut self, bytes: &[u8]) -> bool {
        if !self.flush() {
            return false;
        }
        if !self.pending.is_empty() {
            if self.pending.len() + bytes.len() <= MAX_VIRTIO_PENDING_BYTES {
                self.pending.extend(bytes);
            }
            return true;
        }
        let mut offset = 0;
        while offset < bytes.len() {
            match self.stream.write(&bytes[offset..]) {
                Ok(0) => return false,
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    // Always preserve the unwritten tail (even if partial) so 8-byte alignment holds.
                    self.pending.extend(&bytes[offset..]);
                    return true;
                }
                Err(_) => return false,
            }
        }
        true
    }
}

struct BridgeState {
    core: BridgeCore<SharedFd>,
    mouse_stream: Option<VirtioStream>,
    mouse_rel_stream: Option<VirtioStream>,
    gamepad_stream: Option<VirtioStream>,
    keyboard_stream: Option<VirtioStream>,
    streamer_stream: Option<UnixStream>,
}

impl BridgeState {
    fn new() -> Self {
        Self {
            core: BridgeCore::new(),
            mouse_stream: None,
            mouse_rel_stream: None,
            gamepad_stream: None,
            keyboard_stream: None,
            streamer_stream: None,
        }
    }

    fn apply_writes(&mut self, writes: Vec<VirtioWrite>) {
        for w in writes {
            let slot = match w.device {
                InputDevice::Keyboard => &mut self.keyboard_stream,
                InputDevice::Tablet => &mut self.mouse_stream,
                InputDevice::Mouse => &mut self.mouse_rel_stream,
                InputDevice::Gamepad => &mut self.gamepad_stream,
            };
            write_virtio(slot, &w.bytes);
        }
    }

    fn flush_virtio(&mut self) {
        for slot in [
            &mut self.mouse_stream,
            &mut self.mouse_rel_stream,
            &mut self.gamepad_stream,
            &mut self.keyboard_stream,
        ] {
            if let Some(conn) = slot
                && !conn.flush()
            {
                *slot = None;
            }
        }
    }

    fn connect_streamer(&mut self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let writes = self.core.connect_streamer();
        self.apply_writes(writes);
        self.streamer_stream = Some(stream);
        self.flush_streamer();
        Ok(())
    }

    fn disconnect_streamer(&mut self) {
        self.streamer_stream = None;
        let writes = self.core.disconnect_streamer();
        self.apply_writes(writes);
    }

    fn press_power_button(&mut self) -> bool {
        self.core.pressed_keys.remove(&KEY_POWER);
        if self.keyboard_stream.is_none() {
            return false;
        }
        let packet = build_power_button_packet();
        write_virtio(&mut self.keyboard_stream, &packet);
        self.keyboard_stream.is_some()
    }

    fn enqueue_control_flush<F>(&mut self, op: F)
    where
        F: FnOnce(&mut BridgeCore<SharedFd>) -> Vec<VirtioWrite>,
    {
        if self.core.is_connected() {
            self.flush_streamer();
        }
        let writes = op(&mut self.core);
        if !self.core.is_connected() {
            self.streamer_stream = None;
        }
        self.apply_writes(writes);
    }

    fn flush_streamer(&mut self) {
        let Some(stream) = &self.streamer_stream else {
            return;
        };
        let res = (|| -> io::Result<()> {
            while let Some(mut msg) = self.core.next_outbound() {
                match protocol::send_msg_nonblocking(stream.as_fd(), &mut msg) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.core.requeue_outbound(msg);
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })();
        if res.is_err() {
            self.disconnect_streamer();
        }
    }

    fn set_display_config(&mut self, width: u32, height: u32, dpi: u32, refresh_hz: u32) {
        self.enqueue_control_flush(|core| core.set_display_config(width, height, dpi, refresh_hz));
    }

    fn read_streamer_input(&mut self) -> Vec<(u32, u32, u32, u32)> {
        let mut tmp = [0u8; 4096];
        let mut received = Vec::new();
        let mut eof = false;
        if let Some(stream) = &mut self.streamer_stream {
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => received.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        eof = true;
                        break;
                    }
                }
            }
        }
        if eof {
            self.disconnect_streamer();
            return Vec::new();
        }
        if received.is_empty() {
            return Vec::new();
        }
        let res = self.core.feed_streamer_bytes(&received);
        if res.disconnected {
            self.streamer_stream = None;
        }
        self.apply_writes(res.writes);
        res.resizes
    }

    #[cfg(test)]
    fn forward_input(&mut self, device: InputDevice, payload: &[u8]) {
        let write = self.core.apply_input(device, payload);
        self.apply_writes(vec![write]);
    }

    fn import_dmabuf(&mut self, id: u64, dmabuf: &Dmabuf, fd: BorrowedFd<'_>) -> io::Result<()> {
        let shared = SharedFd(Arc::new(fd.try_clone_to_owned()?));
        self.enqueue_control_flush(|core| core.import_dmabuf(id, dmabuf, shared));
        Ok(())
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        self.core.frame_dmabuf(display, id, monotonic_ns())
    }

    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
        self.core
            .frame_shm(display, width, height, pixels, monotonic_ns());
    }

    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.core.audio_pcm(sample_rate, channels, pcm);
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()> {
        self.core.cursor_dmabuf(id, x, y, hot_x, hot_y)
    }

    fn cursor_shm(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) {
        self.core
            .cursor_shm(width, height, pixels, x, y, hot_x, hot_y);
    }

    fn destroy_dmabuf(&mut self, id: u64) {
        if let Some(msg) = self.core.begin_destroy_dmabuf(id) {
            self.enqueue_control_flush(|core| core.enqueue_control(msg));
        }
    }

    fn scanout_removed(&mut self, display: u32) {
        if let Some(msg) = self.core.begin_scanout_removed(display) {
            self.enqueue_control_flush(|core| core.enqueue_control(msg));
        }
    }
}

fn write_virtio(slot: &mut Option<VirtioStream>, bytes: &[u8]) {
    let Some(conn) = slot.as_mut() else {
        return;
    };
    if !conn.write_packet(bytes) {
        *slot = None;
    }
}

fn build_release_packet(held: &mut BTreeSet<u16>) -> Option<Vec<u8>> {
    if held.is_empty() {
        return None;
    }
    let events: Vec<_> = held
        .iter()
        .copied()
        .map(|code| VirtioInputEvent::key(code, false))
        .collect();
    held.clear();
    Some(encode_report(&events))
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

    fn cursor_shm(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) {
        self.state
            .borrow_mut()
            .cursor_shm(width, height, pixels, x, y, hot_x, hot_y);
    }

    fn import_dmabuf(&mut self, id: u64, dmabuf: &DmabufInfo, fd: BorrowedFd<'_>) -> io::Result<()> {
        let dmabuf = dmabuf_from_info(dmabuf);
        self.state.borrow_mut().import_dmabuf(id, &dmabuf, fd)
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        self.state.borrow_mut().frame_dmabuf(display, id)
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()> {
        self.state
            .borrow_mut()
            .cursor_dmabuf(id, x, y, hot_x, hot_y)
    }

    fn destroy_dmabuf(&mut self, id: u64) {
        self.state.borrow_mut().destroy_dmabuf(id);
    }

    fn scanout_removed(&mut self, display: u32) {
        self.state.borrow_mut().scanout_removed(display);
    }
}

struct QueuedAudio {
    sample_rate: u32,
    channels: u16,
    pcm: Vec<u8>,
}

struct AudioChannel {
    queue: Mutex<VecDeque<QueuedAudio>>,
    wake_fd: OwnedFd,
}

impl AudioChannel {
    fn new() -> io::Result<Arc<Self>> {
        // SAFETY: `eventfd` takes valid flag bits and returns an owned FD on success.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created valid file descriptor.
        let wake_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Arc::new(Self {
            queue: Mutex::new(VecDeque::with_capacity(MAX_AUDIO_QUEUE)),
            wake_fd,
        }))
    }

    fn wake_fd(&self) -> &OwnedFd {
        &self.wake_fd
    }

    fn push(&self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        // Enqueue before signalling `wake_fd` so `drain` (which clears `wake_fd` before
        // draining the queue) never drops a wakeup.
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= MAX_AUDIO_QUEUE {
                q.pop_front();
            }
            q.push_back(QueuedAudio {
                sample_rate,
                channels,
                pcm: pcm.to_vec(),
            });
        }
        let val = 1u64.to_ne_bytes();
        loop {
            // SAFETY: `wake_fd` is a valid eventfd and `val` points to 8 readable bytes.
            let n = unsafe {
                libc::write(self.wake_fd.as_raw_fd(), val.as_ptr().cast(), val.len())
            };
            if n >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }

    fn drain(&self, out: &mut Vec<QueuedAudio>) {
        let mut buf = [0u8; 8];
        loop {
            // SAFETY: `wake_fd` is a valid nonblocking eventfd and `buf` holds 8 writable bytes.
            let n = unsafe {
                libc::read(self.wake_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
            };
            if n > 0 {
                continue;
            }
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        out.extend(q.drain(..));
    }
}

struct ThreadedAudioSink(Arc<AudioChannel>);

impl vhost_snd::AudioSink for ThreadedAudioSink {
    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.0.push(sample_rate, channels, pcm);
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

struct WorkerThreadGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WorkerThreadGuard {
    fn spawn(name: &str, run: impl FnOnce(&AtomicBool) + Send + 'static) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(&stop_thread))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for WorkerThreadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn bind_unix(path: &Path) -> io::Result<UnixListener> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn accept_latest(listener: &UnixListener, slot: &mut Option<VirtioStream>) -> io::Result<()> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true)?;
                *slot = Some(VirtioStream::new(stream));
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
        Ok(val) if val == "rust-inproc" => Ok(Box::new(
            venus_renderer::RustVenusBackend::new()
                .map_err(|rc| format!("RustVenusBackend init failed: {rc}"))?,
        )),
        Ok(val) if val == "rust" || val == "rust-mp" => Ok(Box::new(
            venus_renderer::ProcessVenusBackend::new()
                .map_err(|rc| format!("ProcessVenusBackend init failed: {rc}"))?,
        )),
        Ok(val) => Err(format!(
            "unsupported VVV_VENUS_BACKEND={val:?} (expected \"rust\", \"rust-mp\", \"rust-inproc\", or \"virgl\")"
        )
        .into()),
        Err(std::env::VarError::NotPresent) => Ok(Box::new(
            venus_renderer::ProcessVenusBackend::new()
                .map_err(|rc| format!("ProcessVenusBackend init failed: {rc}"))?,
        )),
        Err(err) => Err(format!("invalid VVV_VENUS_BACKEND: {err}").into()),
    }
}

pub fn run_with_power_button(
    session_dir: &Path,
    shm: bool,
    stop: &AtomicBool,
    power_button: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let dir = std::path::absolute(session_dir)?;
    let gpu_path = dir.join("gpu.sock");
    let rtc_path = dir.join("rtc.sock");
    let snd_path = dir.join("snd.sock");
    let backend = open_venus_backend()?;
    let mut vhost_gpu = VhostGpuServer::bind_with_backend(gpu_path.clone(), backend, shm)?;
    let mut vhost_rtc = VhostRtcServer::bind(rtc_path.clone())?;
    let mut vhost_snd = VhostSndServer::bind(snd_path.clone())?;

    let state = Rc::new(RefCell::new(BridgeState::new()));
    state
        .borrow_mut()
        .core
        .set_initial_display_config(vhost_gpu.display_config());
    let mut sink = BridgeSink {
        state: state.clone(),
    };

    let mouse_path = dir.join("mouse.sock");
    let mouse_rel_path = dir.join("mouse-rel.sock");
    let gamepad_path = dir.join("gamepad.sock");
    let keyboard_path = dir.join("keyboard.sock");
    let streamer_path = dir.join("streamer.sock");
    let _cleanup = SocketCleanup(vec![
        gpu_path,
        rtc_path,
        snd_path,
        mouse_path.clone(),
        mouse_rel_path.clone(),
        gamepad_path.clone(),
        keyboard_path.clone(),
        streamer_path.clone(),
    ]);

    let _rtc_guard = WorkerThreadGuard::spawn("vvv-vhost-rtc", move |stop| {
        if let Err(err) = vhost_rtc.run_until_stopped(stop) {
            eprintln!("vhost-rtc: event loop error: {err}");
        }
    })?;

    let audio_channel = AudioChannel::new()?;
    let audio_sink_channel = Arc::clone(&audio_channel);
    let _snd_guard = WorkerThreadGuard::spawn("vvv-vhost-snd", move |stop| {
        let mut snd_sink = ThreadedAudioSink(audio_sink_channel);
        if let Err(err) = vhost_snd.run_until_stopped(stop, &mut snd_sink) {
            eprintln!("vhost-snd: event loop error: {err}");
        }
    })?;
    let mut pending_audio = Vec::with_capacity(MAX_AUDIO_QUEUE);

    let mouse_listener = bind_unix(&mouse_path)?;
    let mouse_rel_listener = bind_unix(&mouse_rel_path)?;
    let gamepad_listener = bind_unix(&gamepad_path)?;
    let keyboard_listener = bind_unix(&keyboard_path)?;
    // Bind streamer.sock last so startup probes waiting on it see all sockets ready.
    let streamer_listener = bind_unix(&streamer_path)?;

    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };

    let stall_thresh = stall_threshold_ms();
    if stall_thresh > 0 {
        eprintln!(
            "vvv-stall: [{:.3}s] tracing enabled threshold={}ms",
            monotonic_ns() as f64 / 1e9,
            stall_thresh,
        );
    }

    while !stop.load(Ordering::Acquire) && !vhost_gpu.guest_exited() {
        if power_button.swap(false, Ordering::AcqRel) {
            let mut st = state.borrow_mut();
            accept_latest(&keyboard_listener, &mut st.keyboard_stream)?;
            if st.press_power_button() {
                eprintln!("vvv-bridge: sent power button event to guest");
            } else {
                eprintln!(
                    "vvv-bridge: power button requested but keyboard socket is not connected"
                );
            }
        }

        let (streamer_in, streamer_out) = {
            let st = state.borrow();
            let mut fds = Vec::with_capacity(20);
            vhost_gpu.push_poll_fds(&mut fds);
            fds.push(PollFd::new(audio_channel.wake_fd(), PollFlags::IN));
            fds.push(PollFd::new(&mouse_listener, PollFlags::IN));
            fds.push(PollFd::new(&mouse_rel_listener, PollFlags::IN));
            fds.push(PollFd::new(&gamepad_listener, PollFlags::IN));
            fds.push(PollFd::new(&keyboard_listener, PollFlags::IN));
            fds.push(PollFd::new(&streamer_listener, PollFlags::IN));
            for slot in [
                &st.mouse_stream,
                &st.mouse_rel_stream,
                &st.gamepad_stream,
                &st.keyboard_stream,
            ] {
                if let Some(conn) = slot
                    && conn.has_pending()
                {
                    fds.push(PollFd::new(&conn.stream, PollFlags::OUT));
                }
            }
            let streamer_idx = st.streamer_stream.as_ref().map(|stream| {
                let idx = fds.len();
                let mut flags = PollFlags::IN;
                if st.core.has_pending_output() {
                    flags |= PollFlags::OUT;
                }
                fds.push(PollFd::new(stream, flags));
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

        let iter_t0 = (stall_thresh > 0).then(Instant::now);

        let resizes = {
            let mut st = state.borrow_mut();
            accept_latest(&mouse_listener, &mut st.mouse_stream)?;
            accept_latest(&mouse_rel_listener, &mut st.mouse_rel_stream)?;
            accept_latest(&gamepad_listener, &mut st.gamepad_stream)?;
            accept_latest(&keyboard_listener, &mut st.keyboard_stream)?;
            st.flush_virtio();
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

        let gpu_t0 = (stall_thresh > 0).then(Instant::now);
        vhost_gpu.poll_once(&mut sink)?;
        if let Some(t0) = gpu_t0 {
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            if ms >= stall_thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] bridge vhost_gpu.poll_once elapsed={:.1}ms",
                    monotonic_ns() as f64 / 1e9,
                    ms,
                );
            }
        }

        audio_channel.drain(&mut pending_audio);
        if !pending_audio.is_empty() {
            let mut st = state.borrow_mut();
            for pkt in pending_audio.drain(..) {
                st.audio_pcm(pkt.sample_rate, pkt.channels, &pkt.pcm);
            }
        }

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
            if streamer_out || st.core.has_pending_output() {
                let flush_t0 = (stall_thresh > 0).then(Instant::now);
                st.flush_streamer();
                if let Some(t0) = flush_t0 {
                    let ms = t0.elapsed().as_secs_f64() * 1e3;
                    if ms >= stall_thresh as f64 {
                        eprintln!(
                            "vvv-stall: [{:.3}s] bridge flush_streamer elapsed={:.1}ms",
                            monotonic_ns() as f64 / 1e9,
                            ms,
                        );
                    }
                }
            }
        }
        if let Some(t0) = iter_t0 {
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            if ms >= stall_thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] bridge loop_iter elapsed={:.1}ms",
                    monotonic_ns() as f64 / 1e9,
                    ms,
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use vvv_bridge_proto::protocol::read_frame;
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
            opaque_size: None,
        };
        let fd = temp_fd(b"dmabuf-content")?;
        st.import_dmabuf(7, &dmabuf, fd.as_fd())?;
        st.frame_dmabuf(0, 7)?;
        st.cursor_dmabuf(7, 12, 34, 5, 9)?;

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
        assert_eq!(msgs[3].1, protocol::CURSOR_FLAG_HOTSPOT);
        assert_eq!(protocol::decode_u64(&msgs[3].2[0..8]), 7);
        assert_eq!(protocol::decode_u32(&msgs[3].2[16..20]), 5);
        assert_eq!(protocol::decode_u32(&msgs[3].2[20..24]), 9);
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
            opaque_size: None,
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
        let mut legacy = protocol::OutMsg::new(protocol::TAG_RESIZE, 0, 12, None);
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
        st.keyboard_stream = Some(VirtioStream::new(kb_tx));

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
        assert!(st.core.pressed_keys.is_empty());
        Ok(())
    }

    fn drain_core<F: Clone>(core: &mut BridgeCore<F>) -> Vec<OutMsg<F>> {
        let mut out = Vec::new();
        while let Some(msg) = core.next_outbound() {
            out.push(msg);
        }
        out
    }

    #[test]
    fn sans_io_bridge_core_replay_coalesce_partial_write_and_control_overflow() {
        let mut core = BridgeCore::<u32>::new();
        core.set_initial_display_config((1920, 1080, 144, 120));
        let dmabuf = Dmabuf {
            width: 1920,
            height: 1080,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 7680,
            offset: 0,
            modifier: 42,
            opaque_size: None,
        };
        assert!(core.import_dmabuf(10, &dmabuf, 777).is_empty());
        core.frame_dmabuf(0, 10, 10_000).unwrap();
        core.cursor_dmabuf(10, 50, 60, 14, 22).unwrap();

        // Connect replays display config, dmabuf import (cloned u32 fake fd), present, cursor.
        assert!(core.connect_streamer().is_empty());
        assert!(core.has_pending_output());
        let msgs = drain_core(&mut core);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].bytes[0], protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(msgs[1].bytes[0], protocol::TAG_IMPORT_DMABUF);
        assert_eq!(msgs[1].fd, Some(777));
        assert_eq!(msgs[2].bytes[0], protocol::TAG_PRESENT);
        assert_eq!(protocol::decode_u64(&msgs[2].bytes[protocol::HEADER_LEN + 12..]), 10_000);
        assert_eq!(msgs[3].bytes[0], protocol::TAG_CURSOR_DMABUF);
        assert_eq!(msgs[3].bytes[1], protocol::CURSOR_FLAG_HOTSPOT);
        assert_eq!(
            protocol::decode_u32(&msgs[3].bytes[protocol::HEADER_LEN + 16..protocol::HEADER_LEN + 20]),
            14
        );
        assert_eq!(
            protocol::decode_u32(&msgs[3].bytes[protocol::HEADER_LEN + 20..protocol::HEADER_LEN + 24]),
            22
        );
        assert!(!core.has_pending_output());

        // Partial outbound write requeue stays ahead of coalesced presents.
        core.frame_dmabuf(0, 10, 20_000).unwrap();
        core.frame_dmabuf(0, 10, 30_000).unwrap();
        let blocked = core.enqueue_control(protocol::encode_scanout_removed(1).cast_no_fd());
        assert!(blocked.is_empty());
        let mut first = core.next_outbound().unwrap();
        assert_eq!(first.bytes[0], protocol::TAG_SCANOUT_REMOVED);
        first.offset = 2;
        core.requeue_outbound(first);
        let resumed = core.next_outbound().unwrap();
        assert_eq!((resumed.bytes[0], resumed.offset), (protocol::TAG_SCANOUT_REMOVED, 2));
        let coalesced = drain_core(&mut core);
        assert_eq!(coalesced.len(), 1);
        assert_eq!(coalesced[0].bytes[0], protocol::TAG_PRESENT);
        assert_eq!(
            protocol::decode_u64(&coalesced[0].bytes[protocol::HEADER_LEN + 12..]),
            30_000
        );

        // Destroying live dmabuf 10 purges its pending present and hides matching cursor.
        core.frame_dmabuf(0, 10, 35_000).unwrap();
        core.cursor_dmabuf(10, 1, 2, 0, 0).unwrap();
        assert!(core.destroy_dmabuf(10).is_empty());
        let after_destroy = drain_core(&mut core);
        assert_eq!(
            after_destroy.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            vec![protocol::TAG_DESTROY_DMABUF, protocol::TAG_CURSOR_HIDE]
        );

        // Held keys + tablet buttons across MAX_CONTROL_QUEUE stall trigger disconnect + releases.
        let key_down = [1u16.to_le_bytes(), 30u16.to_le_bytes(), 1u16.to_le_bytes(), 0u16.to_le_bytes()].concat();
        let btn_down = [1u16.to_le_bytes(), 272u16.to_le_bytes(), 1u16.to_le_bytes(), 0u16.to_le_bytes()].concat();
        let mut kframe = protocol::encode_input(InputDevice::Keyboard, &key_down).bytes;
        kframe.extend_from_slice(&protocol::encode_input(InputDevice::Tablet, &btn_down).bytes);
        // Feed byte-by-byte / split chunks to test incremental reassembly.
        let split = kframe.len() / 2;
        let f1 = core.feed_streamer_bytes(&kframe[..split]);
        assert!(!f1.disconnected);
        let f2 = core.feed_streamer_bytes(&kframe[split..]);
        assert_eq!(f1.writes.len() + f2.writes.len(), 2);
        assert!(core.pressed_keys.contains(&30));
        assert!(core.pressed_buttons.contains(&272));

        for _ in 0..MAX_CONTROL_QUEUE {
            assert!(
                core.enqueue_control(protocol::encode_scanout_removed(0).cast_no_fd())
                    .is_empty()
            );
        }
        let overflow_writes =
            core.enqueue_control(protocol::encode_scanout_removed(0).cast_no_fd());
        assert!(!core.is_connected());
        assert_eq!(overflow_writes.len(), 2);
        assert_eq!(overflow_writes[0].device, InputDevice::Keyboard);
        assert_eq!(overflow_writes[1].device, InputDevice::Tablet);
        assert!(core.pressed_keys.is_empty());
        assert!(core.pressed_buttons.is_empty());
    }

    #[test]
    fn sans_io_bridge_core_shm_cursor_and_malformed_streamer_disconnect() {
        let mut core = BridgeCore::<u32>::new();
        core.connect_streamer();
        core.frame_shm(0, 2, 1, vec![0xaa; 8], 555);
        core.cursor_shm(1, 1, &[1, 2, 3, 4], 9, -3, 1, 0);
        let msgs = drain_core(&mut core);
        assert_eq!(
            msgs.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            vec![
                protocol::TAG_DISPLAY_CONFIG,
                protocol::TAG_SHM_FRAME,
                protocol::TAG_CURSOR_SHM,
            ]
        );
        assert_eq!(msgs[2].bytes[1], protocol::CURSOR_FLAG_HOTSPOT);
        assert_eq!(
            protocol::decode_u32(&msgs[2].bytes[protocol::HEADER_LEN + 16..protocol::HEADER_LEN + 20]),
            1
        );
        assert_eq!(
            protocol::decode_u32(&msgs[2].bytes[protocol::HEADER_LEN + 20..protocol::HEADER_LEN + 24]),
            0
        );
        // Removing scanout clears pending SHM before next flush.
        core.frame_shm(0, 2, 1, vec![0xbb; 8], 777);
        assert!(core.scanout_removed(0).is_empty());
        let after_rm = drain_core(&mut core);
        assert_eq!(after_rm.len(), 1);
        assert_eq!(after_rm[0].bytes[0], protocol::TAG_SCANOUT_REMOVED);

        // Press key 45 then send malformed tag 250 -> disconnects and emits release write.
        let mut combined = protocol::encode_input(
            InputDevice::Keyboard,
            &[1, 0, 45, 0, 1, 0, 0, 0],
        )
        .bytes;
        combined.extend_from_slice(&protocol::encode_resize(1600, 900, 96, 60).bytes);
        let ok = core.feed_streamer_bytes(&combined);
        assert!(!ok.disconnected);
        assert_eq!(ok.resizes, vec![(1600, 900, 96, 60)]);
        assert_eq!(ok.writes.len(), 1);

        let bad = [250u8, 0, 0, 0, 0, 0, 0, 0];
        let fail = core.feed_streamer_bytes(&bad);
        assert!(fail.disconnected);
        assert!(fail.resizes.is_empty());
        assert_eq!(fail.writes.len(), 1);
        assert_eq!(fail.writes[0].device, InputDevice::Keyboard);
        assert_eq!(&fail.writes[0].bytes[..8], &[1, 0, 45, 0, 0, 0, 0, 0]);
        assert!(!core.is_connected());
    }

    #[test]
    fn power_button_packet_and_delivery() -> io::Result<()> {
        let packet = build_power_button_packet();
        assert_eq!(packet.len(), 32);
        // EV_KEY=1, KEY_POWER=116, press=1, SYN_REPORT, release=0, SYN_REPORT
        assert_eq!(&packet[0..8], &[1, 0, 116, 0, 1, 0, 0, 0]);
        assert_eq!(&packet[8..16], &[0; 8]);
        assert_eq!(&packet[16..24], &[1, 0, 116, 0, 0, 0, 0, 0]);
        assert_eq!(&packet[24..32], &[0; 8]);

        let mut st = BridgeState::new();
        assert!(!st.press_power_button());

        let (kb_tx, mut kb_rx) = UnixStream::pair()?;
        kb_rx.set_nonblocking(true)?;
        st.keyboard_stream = Some(VirtioStream::new(kb_tx));
        st.core.pressed_keys.insert(KEY_POWER);
        assert!(st.press_power_button());
        assert!(!st.core.pressed_keys.contains(&KEY_POWER));

        let mut got = [0u8; 64];
        let n = kb_rx.read(&mut got)?;
        assert_eq!(n, 32);
        assert_eq!(&got[..32], packet.as_slice());
        Ok(())
    }

    #[test]
    fn nonblocking_virtio_stream_preserves_alignment_across_partial_writes() -> io::Result<()> {
        let (tx, mut rx) = UnixStream::pair()?;
        tx.set_nonblocking(true)?;
        rx.set_nonblocking(true)?;
        let mut conn = VirtioStream::new(tx);
        let packet = encode_report(&[
            VirtioInputEvent::key(30, true),
            VirtioInputEvent::key(31, true),
            VirtioInputEvent::key(32, true),
        ]);
        assert_eq!(packet.len(), 32);

        // Saturate the socket buffer until VirtioStream buffers a partial/pending tail.
        let mut sent_packets = 0usize;
        for _ in 0..20_000 {
            let had_pending = conn.has_pending();
            assert!(conn.write_packet(&packet));
            if !had_pending {
                sent_packets += 1;
                if conn.has_pending() {
                    break;
                }
            }
        }
        assert!(conn.has_pending(), "expected socket buffer saturation");

        // Drain the receiver while flushing the buffered remainder.
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            while let Ok(n) = rx.read(&mut buf) {
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
            }
            assert!(conn.flush());
            if !conn.has_pending() {
                while let Ok(n) = rx.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    received.extend_from_slice(&buf[..n]);
                }
                break;
            }
        }
        assert_eq!(received.len(), sent_packets * packet.len());
        for chunk in received.chunks_exact(packet.len()) {
            assert_eq!(chunk, packet.as_slice());
        }
        Ok(())
    }

    #[test]
    fn routes_relative_mouse_gamepad_and_bounded_audio() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (rel_tx, mut rel_rx) = UnixStream::pair()?;
        let (gp_tx, mut gp_rx) = UnixStream::pair()?;
        rel_rx.set_nonblocking(true)?;
        gp_rx.set_nonblocking(true)?;
        st.mouse_rel_stream = Some(VirtioStream::new(rel_tx));
        st.gamepad_stream = Some(VirtioStream::new(gp_tx));

        let (tx, rx) = UnixStream::pair()?;
        st.connect_streamer(tx)?;

        // Route EV_REL + BTN_LEFT on Mouse, and BTN_SOUTH + ABS_X on Gamepad.
        let mouse_pkt = encode_report(&[
            VirtioInputEvent::rel(vvv_bridge_proto::input::REL_X, 5),
            VirtioInputEvent::key(272, true),
        ]);
        let gamepad_pkt = encode_report(&[
            VirtioInputEvent::abs(vvv_bridge_proto::input::ABS_X, 40000),
            VirtioInputEvent::key(vvv_bridge_proto::input::BTN_SOUTH, true),
        ]);
        st.forward_input(InputDevice::Mouse, &mouse_pkt);
        st.forward_input(InputDevice::Gamepad, &gamepad_pkt);

        let mut buf = [0u8; 128];
        let n_rel = rel_rx.read(&mut buf)?;
        assert_eq!(&buf[..n_rel], mouse_pkt.as_slice());
        let n_gp = gp_rx.read(&mut buf)?;
        assert_eq!(&buf[..n_gp], gamepad_pkt.as_slice());

        // Audio overflows > MAX_AUDIO_QUEUE drop oldest without disconnecting streamer.
        let _ = drain_available(&rx)?; // drain DisplayConfig
        for i in 0..(MAX_AUDIO_QUEUE + 4) {
            st.audio_pcm(48_000, 2, &[i as u8; 8]);
        }
        assert!(st.core.is_connected());
        st.flush_streamer();
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), MAX_AUDIO_QUEUE);
        assert_eq!(msgs[0].0, protocol::TAG_AUDIO_PCM);
        // Oldest 4 (0..4) dropped -> first delivered payload is chunk 4.
        assert_eq!(&msgs[0].2[8..], &[4u8; 8]);
        assert_eq!(&msgs[MAX_AUDIO_QUEUE - 1].2[8..], &[(MAX_AUDIO_QUEUE + 3) as u8; 8]);

        // Disconnect releases held Mouse and Gamepad buttons cleanly.
        st.disconnect_streamer();
        let n_rel = rel_rx.read(&mut buf)?;
        assert_eq!(n_rel, 16);
        assert_eq!(&buf[0..8], &VirtioInputEvent::key(272, false).to_le_bytes());
        let n_gp = gp_rx.read(&mut buf)?;
        assert_eq!(n_gp, 16);
        assert_eq!(
            &buf[0..8],
            &VirtioInputEvent::key(vvv_bridge_proto::input::BTN_SOUTH, false).to_le_bytes()
        );
        Ok(())
    }

    #[test]
    fn audio_channel_wakes_and_drops_oldest_when_full() -> io::Result<()> {
        let ch = AudioChannel::new()?;
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let is_readable = || -> io::Result<bool> {
            let mut fds = [PollFd::new(ch.wake_fd(), PollFlags::IN)];
            let n = poll(&mut fds, Some(&zero))?;
            Ok(n > 0 && fds[0].revents().contains(PollFlags::IN))
        };

        assert!(!is_readable()?);
        for i in 0..(MAX_AUDIO_QUEUE + 3) {
            ch.push(48_000, 2, &[i as u8; 4]);
        }
        assert!(is_readable()?);

        let mut drained = Vec::new();
        ch.drain(&mut drained);
        assert!(!is_readable()?);
        assert_eq!(drained.len(), MAX_AUDIO_QUEUE);
        assert_eq!(drained[0].pcm, &[3u8; 4]);
        assert_eq!(
            drained[MAX_AUDIO_QUEUE - 1].pcm,
            &[(MAX_AUDIO_QUEUE + 2) as u8; 4]
        );
        Ok(())
    }
}
