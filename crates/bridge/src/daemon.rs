//! Single-threaded poll daemon bridging `scanout.sock`, `vhost-user-snd`, `vhost-user-rtc`,
//! and `virtio-input` sockets to concurrent `vvv-vnc` and `vvv-rdp` streamers.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    fs,
    io::{self, Read, Write},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use vhost_rtc::VhostRtcServer;
use vhost_snd::VhostSndServer;
use vvv_bridge_proto::{
    Dmabuf, VirtioInputEvent,
    input::{EV_REL, KEY_POWER, TrackpadTransform, iter_events},
    protocol::{self, InputDevice},
};

use crate::audio::{AudioChannel, MAX_AUDIO_QUEUE, ThreadedAudioSink};
use crate::core::{BridgeCore, VirtioWrite};
use crate::display::DisplayControl;
use crate::scanout::ScanoutServer;
use crate::trackpad::Trackpad;
use crate::virtio::{VirtioStream, accept_latest, build_power_button_packet, write_virtio};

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
pub(crate) struct SharedFd(pub(crate) Arc<OwnedFd>);

impl AsFd for SharedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

pub(crate) struct BridgeState {
    pub(crate) core: BridgeCore<SharedFd>,
    tablet_stream: Option<VirtioStream>,
    mouse_stream: Option<VirtioStream>,
    trackpad_stream: Option<VirtioStream>,
    trackpad: Trackpad,
    gamepad_stream: Option<VirtioStream>,
    touch_stream: Option<VirtioStream>,
    keyboard_stream: Option<VirtioStream>,
    vdagent_stream: Option<UnixStream>,
    streamer_streams: BTreeMap<u64, UnixStream>,
}

impl BridgeState {
    pub(crate) fn new() -> Self {
        Self {
            core: BridgeCore::new(),
            tablet_stream: None,
            mouse_stream: None,
            trackpad_stream: None,
            trackpad: Trackpad::default(),
            gamepad_stream: None,
            touch_stream: None,
            keyboard_stream: None,
            vdagent_stream: None,
            streamer_streams: BTreeMap::new(),
        }
    }

    fn sync_closed_streams(&mut self) {
        self.streamer_streams
            .retain(|&conn_id, _| self.core.is_connected(conn_id));
    }

    fn apply_writes(&mut self, writes: Vec<VirtioWrite>) {
        for w in writes {
            let bytes = w.bytes.as_slice();
            if let Some((phase, report)) = w.scroll() {
                if !self.core.vmapple
                    && let Some(phase) = phase
                    && let Some(pad) = &mut self.trackpad_stream
                {
                    let packets = self.trackpad.report(Instant::now(), phase, report);
                    if pad.write_packet(&packets) {
                        continue;
                    }
                    self.trackpad_stream = None;
                    self.trackpad = Trackpad::default();
                }
                if report == VirtioInputEvent::SYN.to_le_bytes() {
                    continue;
                }
                // VMApple needs the continuous marker to distinguish 15 points
                // from a single detent. Linux only needs the wheel events.
                let wheel = if self.core.vmapple { bytes } else { report };
                write_virtio(&mut self.mouse_stream, wheel);
                continue;
            }
            let slot = match w.device {
                InputDevice::Keyboard => &mut self.keyboard_stream,
                InputDevice::Tablet => {
                    self.write_tablet(bytes);
                    continue;
                }
                InputDevice::Mouse => &mut self.mouse_stream,
                InputDevice::Gamepad => &mut self.gamepad_stream,
                InputDevice::Touch => &mut self.touch_stream,
                InputDevice::MacGesture => &mut self.trackpad_stream,
                InputDevice::Trackpad => {
                    if let Some(update) = TrackpadTransform::decode(bytes)
                        && let Some(pad) = &mut self.trackpad_stream
                    {
                        let packets = self.trackpad.transform(Instant::now(), update);
                        if !pad.write_packet(&packets) {
                            self.trackpad_stream = None;
                            self.trackpad = Trackpad::default();
                        }
                    }
                    continue;
                }
            };
            write_virtio(slot, bytes);
        }
    }

    // VNC may combine coordinates, buttons and wheel clicks in one
    // tablet report. Keep the streamer protocol compatible with existing
    // muxes, and preserve each SYN boundary when splitting mixed reports.
    fn write_tablet(&mut self, bytes: &[u8]) {
        let wheel = |e: VirtioInputEvent| e.kind == EV_REL && matches!(e.code, 6 | 8 | 11 | 12);
        if !iter_events(bytes).any(wheel) {
            write_virtio(&mut self.tablet_stream, bytes);
            return;
        }
        let mut tablet = Vec::new();
        let mut mouse = Vec::new();
        for event in iter_events(bytes) {
            if event == VirtioInputEvent::SYN {
                for (stream, buffer) in [
                    (&mut self.tablet_stream, &mut tablet),
                    (&mut self.mouse_stream, &mut mouse),
                ] {
                    if !buffer.is_empty() {
                        buffer.extend_from_slice(&event.to_le_bytes());
                        write_virtio(stream, buffer);
                        buffer.clear();
                    }
                }
            } else if wheel(event) {
                mouse.extend_from_slice(&event.to_le_bytes());
            } else {
                tablet.extend_from_slice(&event.to_le_bytes());
            }
        }
    }

    // Detect idle disconnects to withdraw Linux contact support or clear
    // active Mac gestures. poll reports HUP/ERR even with no queued writes.
    fn trackpad_poll_fd(&self) -> Option<PollFd<'_>> {
        let conn = self.trackpad_stream.as_ref()?;
        let flags = if conn.has_pending() {
            PollFlags::OUT
        } else {
            PollFlags::empty()
        };
        Some(PollFd::new(&conn.stream, flags))
    }

    fn handle_trackpad_events(&mut self, events: PollFlags) {
        if events.intersects(PollFlags::HUP | PollFlags::ERR) {
            self.trackpad_stream = None;
            self.trackpad = Trackpad::default();
        }
    }

    fn flush_virtio(&mut self) {
        if !self.core.vmapple
            && let Some(report) = self.trackpad.expire(Instant::now())
        {
            write_virtio(&mut self.trackpad_stream, &report);
        }
        for slot in [
            &mut self.tablet_stream,
            &mut self.mouse_stream,
            &mut self.trackpad_stream,
            &mut self.gamepad_stream,
            &mut self.touch_stream,
            &mut self.keyboard_stream,
        ] {
            if let Some(conn) = slot
                && !conn.flush()
            {
                *slot = None;
            }
        }
        let writes = self
            .core
            .set_trackpad_connected(self.trackpad_stream.is_some());
        self.apply_writes(writes);
        self.flush_vdagent();
    }

    fn connect_vdagent(&mut self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        if self.vdagent_stream.take().is_some() {
            let writes = self.core.disconnect_vdagent();
            self.sync_closed_streams();
            self.apply_writes(writes);
        }
        self.vdagent_stream = Some(stream);
        self.core.connect_vdagent();
        self.flush_vdagent();
        Ok(())
    }

    fn disconnect_vdagent(&mut self) {
        if self.vdagent_stream.take().is_some() {
            let writes = self.core.disconnect_vdagent();
            self.sync_closed_streams();
            self.apply_writes(writes);
        }
    }

    fn flush_vdagent(&mut self) {
        let Some(stream) = self.vdagent_stream.as_mut() else {
            self.core.vdagent_out.clear();
            return;
        };
        while !self.core.vdagent_out.is_empty() {
            let slice = self.core.vdagent_out.as_slices().0;
            match stream.write(slice) {
                Ok(0) => {
                    self.disconnect_vdagent();
                    return;
                }
                Ok(n) => {
                    self.core.vdagent_out.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.disconnect_vdagent();
                    return;
                }
            }
        }
    }

    fn read_vdagent_input(&mut self) {
        let mut tmp = [0u8; 16384];
        let mut received = Vec::new();
        let mut eof = false;
        if let Some(stream) = self.vdagent_stream.as_mut() {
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
        if !received.is_empty() {
            let writes = self.core.feed_vdagent_bytes(&received, monotonic_ns());
            self.sync_closed_streams();
            self.apply_writes(writes);
            self.flush_vdagent();
        }
        if eof {
            self.disconnect_vdagent();
        }
    }

    pub(crate) fn connect_streamer(&mut self, stream: UnixStream) -> io::Result<u64> {
        stream.set_nonblocking(true)?;
        let conn_id = self.core.connect_streamer();
        self.streamer_streams.insert(conn_id, stream);
        Ok(conn_id)
    }

    #[cfg(test)]
    pub(crate) fn connect_viewer(&mut self, stream: UnixStream) -> io::Result<u64> {
        let id = self.connect_streamer(stream)?;
        self.core.feed_streamer_bytes(
            id,
            &protocol::subscribe(protocol::Subscription::Viewer).bytes,
            0,
        );
        self.flush_streamer(id);
        Ok(id)
    }

    fn disconnect_streamer(&mut self, conn_id: u64) {
        self.streamer_streams.remove(&conn_id);
        let writes = self.core.disconnect_streamer(conn_id, monotonic_ns());
        self.sync_closed_streams();
        self.apply_writes(writes);
    }

    fn press_power_button(&mut self) -> bool {
        for conn in self.core.streamers.values_mut() {
            conn.pressed_keys.remove(&KEY_POWER);
        }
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
        if !self.streamer_streams.is_empty() {
            self.flush_all_streamers();
        }
        let writes = op(&mut self.core);
        self.sync_closed_streams();
        self.apply_writes(writes);
    }

    fn flush_streamer(&mut self, conn_id: u64) {
        let Some(socket) = self.streamer_streams.get_mut(&conn_id) else {
            return;
        };
        let res = (|| -> io::Result<()> {
            while let Some(mut msg) = self.core.next_outbound(conn_id) {
                match protocol::send_msg_nonblocking(socket.as_fd(), &mut msg) {
                    Ok(true) => {}
                    Ok(false) => {
                        self.core.requeue_outbound(conn_id, msg);
                        return Ok(());
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        })();
        if res.is_err() {
            self.disconnect_streamer(conn_id);
        }
    }

    pub(crate) fn flush_all_streamers(&mut self) {
        let ids: Vec<u64> = self.streamer_streams.keys().copied().collect();
        for conn_id in ids {
            self.flush_streamer(conn_id);
        }
    }

    pub(crate) fn set_display_config(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_hz: u32,
    ) {
        self.enqueue_control_flush(|core| core.set_display_config(width, height, dpi, refresh_hz));
    }

    fn expire_seat_promotion(&mut self) {
        let writes = self.core.expire_seat_promotion(monotonic_ns());
        if !writes.is_empty() {
            self.sync_closed_streams();
            self.apply_writes(writes);
        }
    }

    fn read_streamer_input(&mut self, conn_id: u64) -> Vec<(u32, u32, u32, u32)> {
        let mut tmp = [0u8; 4096];
        let mut received = Vec::new();
        let mut eof = false;
        if let Some(socket) = self.streamer_streams.get_mut(&conn_id) {
            loop {
                match socket.read(&mut tmp) {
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
        let mut resizes = Vec::new();
        if !received.is_empty() {
            let res = self
                .core
                .feed_streamer_bytes(conn_id, &received, monotonic_ns());
            if res.disconnected {
                self.streamer_streams.remove(&conn_id);
            }
            self.sync_closed_streams();
            self.apply_writes(res.writes);
            self.flush_vdagent();
            resizes = res.resizes;
        }
        if eof && self.core.is_connected(conn_id) {
            self.disconnect_streamer(conn_id);
        }
        resizes
    }

    #[cfg(test)]
    fn read_all_streamer_input(&mut self) -> Vec<(u32, u32, u32, u32)> {
        let ids: Vec<u64> = self.streamer_streams.keys().copied().collect();
        let mut resizes = Vec::new();
        for conn_id in ids {
            resizes.extend(self.read_streamer_input(conn_id));
        }
        resizes
    }

    #[cfg(test)]
    fn forward_input(&mut self, conn_id: u64, device: InputDevice, payload: &[u8]) {
        if let Some(write) = self.core.apply_input(conn_id, device, payload) {
            self.apply_writes(vec![write]);
        }
    }

    pub(crate) fn import_dmabuf(
        &mut self,
        id: u64,
        dmabuf: &Dmabuf,
        fd: BorrowedFd<'_>,
    ) -> io::Result<()> {
        let shared = SharedFd(Arc::new(fd.try_clone_to_owned()?));
        self.enqueue_control_flush(|core| core.import_dmabuf(id, dmabuf, shared));
        Ok(())
    }

    #[cfg(test)]
    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        self.present_with_lease(display, id, None)
    }

    pub(crate) fn present_with_lease(
        &mut self,
        display: u32,
        id: u64,
        lease: Option<SharedFd>,
    ) -> io::Result<()> {
        let writes = self
            .core
            .present_with_lease(display, id, monotonic_ns(), lease)?;
        self.sync_closed_streams();
        self.apply_writes(writes);
        self.flush_all_streamers();
        Ok(())
    }

    pub(crate) fn frame_shm(
        &mut self,
        display: u32,
        size: (u32, u32),
        msg: protocol::OutMsg<SharedFd>,
    ) {
        let writes = self.core.publish(display, size, None, msg);
        self.sync_closed_streams();
        self.apply_writes(writes);
        self.flush_all_streamers();
    }

    fn audio_pcm(&mut self, sample_rate: u32, channels: u16, pcm: &[u8]) {
        self.core.audio_pcm(sample_rate, channels, pcm);
    }

    pub(crate) fn cursor_dmabuf(
        &mut self,
        id: u64,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) -> io::Result<()> {
        self.core.cursor_dmabuf(id, x, y, hot_x, hot_y)
    }

    pub(crate) fn cursor_shm(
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

    pub(crate) fn destroy_dmabuf(&mut self, id: u64) {
        if let Some(msg) = self.core.begin_destroy_dmabuf(id) {
            self.enqueue_control_flush(|core| core.enqueue_control_all(msg));
        }
    }

    pub(crate) fn scanout_removed(&mut self, display: u32) {
        if let Some(msg) = self.core.begin_scanout_removed(display) {
            self.enqueue_control_flush(|core| core.enqueue_control_all(msg));
        }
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

pub(crate) fn bind_unix(path: &Path) -> io::Result<UnixListener> {
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub fn run_with_options(
    session_dir: &Path,
    persistent: bool,
    vmapple: bool,
    idle_refresh_hz: Option<u32>,
    ready_fd: Option<OwnedFd>,
    stop: &AtomicBool,
    power_button: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let abs = std::path::absolute(session_dir)?;
    let dir = if abs.as_os_str().len() > 70 {
        session_dir.to_path_buf()
    } else {
        abs
    };
    let scanout_path = dir.join("scanout.sock");
    let rtc_path = dir.join("rtc.sock");
    let snd_path = dir.join("snd.sock");
    let mut scanout = ScanoutServer::bind(&scanout_path)?;
    let mut vhost_rtc = VhostRtcServer::bind(rtc_path.clone())?;
    let mut vhost_snd = VhostSndServer::bind(snd_path.clone())?;

    let state = Rc::new(RefCell::new(BridgeState::new()));
    state.borrow_mut().core.vmapple = vmapple;
    state
        .borrow_mut()
        .core
        .set_initial_display_config((1920, 1080, 96, 60));

    let tablet_path = dir.join("mouse.sock");
    let mouse_path = dir.join("mouse-rel.sock");
    let trackpad_path = dir.join(if vmapple {
        vvv_bridge_proto::mac_gesture::SOCKET_NAME
    } else {
        "trackpad.sock"
    });
    let gamepad_path = dir.join("gamepad.sock");
    let touch_path = dir.join("touch.sock");
    let keyboard_path = dir.join("keyboard.sock");
    let vdagent_path = dir.join("vdagent.sock");
    let display_path = dir.join("display-control.sock");
    let streamer_path = dir.join("streamer.sock");
    let _cleanup = SocketCleanup(vec![
        scanout_path,
        rtc_path,
        snd_path,
        tablet_path.clone(),
        mouse_path.clone(),
        trackpad_path.clone(),
        gamepad_path.clone(),
        touch_path.clone(),
        keyboard_path.clone(),
        vdagent_path.clone(),
        display_path.clone(),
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

    let tablet_listener = bind_unix(&tablet_path)?;
    let mouse_listener = bind_unix(&mouse_path)?;
    let trackpad_listener = bind_unix(&trackpad_path)?;
    let gamepad_listener = bind_unix(&gamepad_path)?;
    let touch_listener = bind_unix(&touch_path)?;
    let keyboard_listener = bind_unix(&keyboard_path)?;
    let vdagent_listener = bind_unix(&vdagent_path)?;
    let mut display = if vmapple {
        None
    } else {
        Some(DisplayControl::new(bind_unix(&display_path)?))
    };
    // Bind streamer.sock last so startup probes and `--ready-fd` see all sockets ready.
    let streamer_listener = bind_unix(&streamer_path)?;

    if let Some(fd) = ready_fd {
        let mut file = fs::File::from(fd);
        let _ = file.write_all(b"1\n");
    }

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

    while !stop.load(Ordering::Acquire) && (persistent || !scanout.producer_exited()) {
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

        let (readable_streamers, writable_streamers, vdagent_readable, trackpad_events) = {
            let st = state.borrow();
            let mut fds = Vec::with_capacity(22 + st.streamer_streams.len());
            scanout.push_poll_fds(&mut fds);
            if let Some(display) = &display {
                display.push_poll_fds(&mut fds);
            }
            fds.push(PollFd::new(audio_channel.wake_fd(), PollFlags::IN));
            fds.push(PollFd::new(&tablet_listener, PollFlags::IN));
            fds.push(PollFd::new(&mouse_listener, PollFlags::IN));
            fds.push(PollFd::new(&trackpad_listener, PollFlags::IN));
            fds.push(PollFd::new(&gamepad_listener, PollFlags::IN));
            fds.push(PollFd::new(&touch_listener, PollFlags::IN));
            fds.push(PollFd::new(&keyboard_listener, PollFlags::IN));
            fds.push(PollFd::new(&vdagent_listener, PollFlags::IN));
            fds.push(PollFd::new(&streamer_listener, PollFlags::IN));
            let trackpad_idx = st.trackpad_poll_fd().map(|fd| {
                fds.push(fd);
                fds.len() - 1
            });
            for slot in [
                &st.tablet_stream,
                &st.mouse_stream,
                &st.gamepad_stream,
                &st.touch_stream,
                &st.keyboard_stream,
            ] {
                if let Some(conn) = slot
                    && conn.has_pending()
                {
                    fds.push(PollFd::new(&conn.stream, PollFlags::OUT));
                }
            }
            let vdagent_idx = st.vdagent_stream.as_ref().map(|stream| {
                let idx = fds.len();
                let mut flags = PollFlags::IN;
                if !st.core.vdagent_out.is_empty() {
                    flags |= PollFlags::OUT;
                }
                fds.push(PollFd::new(stream, flags));
                idx
            });
            let mut streamer_slots = Vec::with_capacity(st.streamer_streams.len());
            for (&conn_id, socket) in &st.streamer_streams {
                let idx = fds.len();
                let mut flags = PollFlags::IN;
                if st.core.has_pending_output(conn_id) {
                    flags |= PollFlags::OUT;
                }
                fds.push(PollFd::new(socket, flags));
                streamer_slots.push((conn_id, idx));
            }
            if let Err(err) = poll(&mut fds, Some(&timeout)) {
                if err == rustix::io::Errno::INTR {
                    continue;
                }
                return Err(err.into());
            }
            let vd_read = vdagent_idx.and_then(|idx| fds.get(idx)).is_some_and(|sfd| {
                sfd.revents()
                    .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
            });
            let mut readable = Vec::new();
            let mut writable = Vec::new();
            for (conn_id, idx) in streamer_slots {
                if let Some(sfd) = fds.get(idx) {
                    let rev = sfd.revents();
                    if rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                        readable.push(conn_id);
                    }
                    if rev.contains(PollFlags::OUT) {
                        writable.push(conn_id);
                    }
                }
            }
            let trackpad_events = trackpad_idx
                .map(|idx| fds[idx].revents())
                .unwrap_or_else(PollFlags::empty);
            (readable, writable, vd_read, trackpad_events)
        };

        let iter_t0 = (stall_thresh > 0).then(Instant::now);

        let (resizes, primary_hz) = {
            let mut st = state.borrow_mut();
            accept_latest(&tablet_listener, &mut st.tablet_stream)?;
            accept_latest(&mouse_listener, &mut st.mouse_stream)?;
            st.handle_trackpad_events(trackpad_events);
            if accept_latest(&trackpad_listener, &mut st.trackpad_stream)? {
                st.trackpad = Trackpad::default();
            }
            accept_latest(&gamepad_listener, &mut st.gamepad_stream)?;
            accept_latest(&touch_listener, &mut st.touch_stream)?;
            accept_latest(&keyboard_listener, &mut st.keyboard_stream)?;
            loop {
                match vdagent_listener.accept() {
                    Ok((stream, _)) => {
                        if let Err(err) = st.connect_vdagent(stream) {
                            eprintln!("vvv-bridge: vdagent attach failed: {err}");
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if vdagent_readable {
                st.read_vdagent_input();
            }
            st.flush_virtio();
            st.expire_seat_promotion();
            let mut resizes = Vec::new();
            for conn_id in readable_streamers {
                resizes.extend(st.read_streamer_input(conn_id));
            }
            (resizes, st.core.primary_refresh_hz())
        };

        if let Some(idle_hz) = idle_refresh_hz {
            scanout.update_idle_refresh(resizes.last().copied(), primary_hz, idle_hz);
        } else {
            for (w, h, dpi, refresh_hz) in resizes {
                scanout.request_resize(w, h, dpi, refresh_hz);
            }
        }

        let gpu_t0 = (stall_thresh > 0).then(Instant::now);
        scanout.poll_once(&mut state.borrow_mut())?;
        if let Some(display) = &mut display {
            let mut st = state.borrow_mut();
            let nits = display.poll_once(st.core.primary_hdr())?;
            st.core.set_linux_white(nits);
        }
        if let Some(t0) = gpu_t0 {
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            if ms >= stall_thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] bridge scanout.poll_once elapsed={:.1}ms",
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
            if !writable_streamers.is_empty() || st.core.has_any_pending_output() {
                let flush_t0 = (stall_thresh > 0).then(Instant::now);
                st.flush_all_streamers();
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
    use crate::core::MAX_CONTROL_QUEUE;
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use vvv_bridge_proto::protocol::read_frame;
    use vvv_bridge_proto::{SeatLayoutWire, SeatProtocol, input::encode_report};

    fn temp_fd(contents: &[u8]) -> io::Result<OwnedFd> {
        let raw =
            unsafe { libc::memfd_create(c"vvv-bridge-daemon-test".as_ptr(), libc::MFD_CLOEXEC) };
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
            color: Default::default(),
            opaque_size: None,
        };
        let fd = temp_fd(b"dmabuf-content")?;
        st.import_dmabuf(7, &dmabuf, fd.as_fd())?;
        st.frame_dmabuf(0, 7)?;
        st.cursor_dmabuf(7, 12, 34, 5, 9)?;

        let (tx, rx) = UnixStream::pair()?;
        st.connect_viewer(tx)?;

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
    fn frame_dmabuf_and_frame_shm_flush_immediately_to_writable_streamer() -> io::Result<()> {
        let mut st = BridgeState::new();
        let dmabuf = Dmabuf {
            width: 640,
            height: 480,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 2560,
            offset: 0,
            modifier: 0,
            color: Default::default(),
            opaque_size: None,
        };
        let (tx, rx) = UnixStream::pair()?;
        st.connect_viewer(tx)?;
        let _ = drain_available(&rx)?;

        let fd1 = temp_fd(b"one")?;
        st.import_dmabuf(1, &dmabuf, fd1.as_fd())?;
        st.frame_dmabuf(0, 1)?;

        // Must be flushed immediately without waiting for an end-of-loop flush_all_streamers().
        let msgs = drain_available(&rx)?;
        let tags: Vec<u8> = msgs.iter().map(|m| m.0).collect();
        assert_eq!(
            tags,
            vec![protocol::TAG_IMPORT_DMABUF, protocol::TAG_PRESENT]
        );
        assert_eq!(protocol::decode_u64(&msgs[1].2[4..12]), 1);

        let fd = vvv_bridge_proto::shm::LeasePool::default()
            .publish(&[0xaa; 16])?
            .unwrap();
        st.frame_shm(
            0,
            (2, 2),
            protocol::lease_with_format(
                0,
                2,
                2,
                0,
                SharedFd(Arc::new(fd)),
                vvv_bridge_proto::shm::Format::Bgra,
            ),
        );
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, protocol::TAG_SHM_FRAME);
        Ok(())
    }

    #[test]
    fn coalesces_presents_and_purges_destroyed_buffer_before_present() -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let mut st = BridgeState::new();
        let dmabuf = Dmabuf {
            width: 640,
            height: 480,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 2560,
            offset: 0,
            modifier: 0,
            color: Default::default(),
            opaque_size: None,
        };
        let (tx, rx) = UnixStream::pair()?;
        let sndbuf: libc::c_int = 4096;
        let rc = unsafe {
            libc::setsockopt(
                tx.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&sndbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0);
        st.connect_viewer(tx)?;

        let fd1 = temp_fd(b"one")?;
        let fd2 = temp_fd(b"two")?;
        st.import_dmabuf(1, &dmabuf, fd1.as_fd())?;
        st.import_dmabuf(2, &dmabuf, fd2.as_fd())?;

        // Fill the streamer send buffer so subsequent frames stay queued under backpressure.
        let fd = vvv_bridge_proto::shm::LeasePool::default()
            .publish(&[0; 16])?
            .unwrap();
        let frame = protocol::lease_with_format(
            0,
            2,
            2,
            0,
            SharedFd(Arc::new(fd)),
            vvv_bridge_proto::shm::Format::Bgra,
        );
        for _ in 0..64 {
            st.frame_shm(0, (2, 2), frame.clone());
            if st.core.has_any_pending_output() {
                break;
            }
        }
        assert!(st.core.has_any_pending_output());

        st.frame_dmabuf(0, 1)?;
        st.frame_dmabuf(0, 2)?;
        st.frame_dmabuf(0, 1)?;
        st.destroy_dmabuf(1);

        // Drain rx on a helper thread so queued descriptors can finish flushing.
        let reader = std::thread::spawn(
            move || -> io::Result<Vec<(u8, u8, Vec<u8>, Option<OwnedFd>)>> {
                let mut out = Vec::new();
                while let Some(item) = read_frame(rx.as_fd())? {
                    out.push(item);
                }
                Ok(out)
            },
        );
        while st.core.has_any_pending_output() {
            st.flush_all_streamers();
            std::thread::yield_now();
        }

        st.frame_dmabuf(0, 2)?;
        while st.core.has_any_pending_output() {
            st.flush_all_streamers();
            std::thread::yield_now();
        }
        drop(st);

        let msgs = reader.join().unwrap()?;
        let tags: Vec<u8> = msgs
            .iter()
            .map(|m| m.0)
            .filter(|&t| t != protocol::TAG_SHM_FRAME)
            .collect();
        assert_eq!(
            tags,
            vec![
                protocol::TAG_DISPLAY_CONFIG,
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_DESTROY_DMABUF,
                protocol::TAG_PRESENT,
            ]
        );
        let destroy_msg = msgs
            .iter()
            .find(|m| m.0 == protocol::TAG_DESTROY_DMABUF)
            .unwrap();
        assert_eq!(protocol::decode_u64(&destroy_msg.2[0..8]), 1);
        let present_msg = msgs.iter().find(|m| m.0 == protocol::TAG_PRESENT).unwrap();
        assert_eq!(protocol::decode_u64(&present_msg.2[4..12]), 2);
        Ok(())
    }

    #[test]
    fn decodes_resize_and_replays_display_config_to_multiple_streamers() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (tx, rx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        st.connect_viewer(tx)?;
        let initial = drain_available(&rx)?;
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].0, protocol::TAG_DISPLAY_CONFIG);

        protocol::send_msg_blocking(rx.as_fd(), protocol::encode_resize(864, 1024, 192, 120))?;
        protocol::send_msg_blocking(rx.as_fd(), protocol::encode_resize(1280, 720, 96, 60))?;

        let resizes = st.read_all_streamer_input();
        assert_eq!(resizes, vec![(864, 1024, 192, 120), (1280, 720, 96, 60)]);
        st.set_display_config(864, 1024, 192, 120);
        st.flush_all_streamers();
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&msgs[0].2[0..4]), 864);
        assert_eq!(protocol::decode_u32(&msgs[0].2[4..8]), 1024);
        assert_eq!(protocol::decode_u32(&msgs[0].2[8..12]), 192);
        assert_eq!(protocol::decode_u32(&msgs[0].2[12..16]), 120);

        // Second streamer attaches concurrently WITHOUT disconnecting the first!
        let (tx2, rx2) = UnixStream::pair()?;
        rx2.set_nonblocking(true)?;
        st.connect_viewer(tx2)?;
        assert_eq!(st.streamer_streams.len(), 2);
        let replay = drain_available(&rx2)?;
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&replay[0].2[0..4]), 864);
        assert_eq!(protocol::decode_u32(&replay[0].2[12..16]), 120);
        Ok(())
    }

    #[test]
    fn disconnect_releases_only_disconnected_streamer_keys() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (kb_tx, mut kb_rx) = UnixStream::pair()?;
        kb_rx.set_nonblocking(true)?;
        st.keyboard_stream = Some(VirtioStream::new(kb_tx));

        let (tx1, _rx1) = UnixStream::pair()?;
        let (tx2, _rx2) = UnixStream::pair()?;
        let c1 = st.connect_viewer(tx1)?;
        let c2 = st.connect_viewer(tx2)?;

        let mut press = Vec::new();
        for (code, val) in [(30u16, 1i32), (42, 1), (30, 0)] {
            press.extend_from_slice(&1u16.to_le_bytes());
            press.extend_from_slice(&code.to_le_bytes());
            press.extend_from_slice(&val.to_le_bytes());
        }
        press.extend_from_slice(&[0u8; 8]);
        st.forward_input(c1, InputDevice::Keyboard, &press);
        st.forward_input(
            c2,
            InputDevice::Keyboard,
            &encode_report(&[VirtioInputEvent::key(50, true)]),
        );
        let mut sink = [0u8; 64];
        let _ = kb_rx.read(&mut sink)?;

        // Disconnecting c1 releases key 42, leaving c2's key 50 intact.
        st.disconnect_streamer(c1);

        let mut release = [0u8; 32];
        let n = kb_rx.read(&mut release)?;
        assert_eq!(n, 16);
        assert_eq!(&release[0..8], &[1, 0, 42, 0, 0, 0, 0, 0]);
        assert_eq!(&release[8..16], &[0; 8]);
        assert!(!st.core.is_connected(c1));
        assert!(st.core.is_connected(c2));
        assert!(st.core.streamers[&c2].pressed_keys.contains(&50));
        Ok(())
    }

    fn drain_core<F: Clone>(
        core: &mut BridgeCore<F>,
        conn_id: u64,
    ) -> Vec<crate::core::Outbound<F>> {
        let mut out = Vec::new();
        while let Some(msg) = core.next_outbound(conn_id) {
            out.push(msg);
        }
        out
    }

    #[test]
    fn linux_white_replays_only_pq_and_preserves_reader_leases() {
        use protocol::{PreviewRequest, Subscription, next_frame, subscribe};
        let mut core = BridgeCore::<u32>::new();
        let mut info = Dmabuf {
            width: 1280,
            height: 720,
            fourcc: u32::from_le_bytes(*b"XR30"),
            stride: 5120,
            offset: 0,
            modifier: 0,
            color: vvv_bridge_proto::ScanoutColor::Bt2020Pq,
            opaque_size: None,
        };
        core.import_dmabuf(7, &info, 42);
        core.present_with_lease(0, 7, 99, Some(8)).unwrap();
        core.set_linux_white(203); // No negotiated color support yet.
        let viewer = core.connect_viewer();
        let original = drain_core(&mut core, viewer).pop().unwrap();
        let raw = protocol::encode_present(0, 7, 99).bytes;
        assert_eq!(*original.bytes, raw);

        let preview = core.connect_streamer();
        core.feed_streamer_bytes(preview, &subscribe(Subscription::Preview).bytes, 0);
        drain_core(&mut core, preview);
        core.edr_capable = true;
        core.set_linux_white(203);
        assert!(!core.has_pending_output(preview));
        core.feed_streamer_bytes(preview, &next_frame(PreviewRequest::Next).bytes, 1);
        let late = core.connect_viewer();
        for id in [viewer, preview, late] {
            let calibrated = drain_core(&mut core, id).pop().unwrap();
            assert_eq!(
                *calibrated.bytes,
                protocol::encode_present_with_white(0, 7, 99, 203).bytes
            );
            assert_eq!(calibrated.fd, Some(8));
        }
        assert_eq!(*original.bytes, raw);
        core.set_linux_white(203);
        assert!(!core.has_pending_output(viewer));
        core.set_linux_white(0);
        assert_eq!(*core.next_outbound(viewer).unwrap().bytes, raw);

        info.color = vvv_bridge_proto::ScanoutColor::Srgb;
        core.import_dmabuf(8, &info, 43);
        core.frame_dmabuf(0, 8, 100).unwrap();
        drain_core(&mut core, viewer);
        core.set_linux_white(220);
        assert!(!core.has_pending_output(viewer));
        core.frame_dmabuf(0, 8, 101).unwrap();
        assert_eq!(
            *core.next_outbound(viewer).unwrap().bytes,
            protocol::encode_present(0, 8, 101).bytes
        );
        core.frame_dmabuf(0, 7, 102).unwrap();
        assert_eq!(
            *core.next_outbound(viewer).unwrap().bytes,
            protocol::encode_present_with_white(0, 7, 102, 220).bytes
        );
        core.vmapple = true;
        core.set_linux_white(220);
        assert_eq!(
            *core.next_outbound(viewer).unwrap().bytes,
            protocol::encode_present(0, 7, 102).bytes
        );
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
            color: Default::default(),
            opaque_size: None,
        };
        assert!(core.import_dmabuf(10, &dmabuf, 777).is_empty());
        core.frame_dmabuf(0, 10, 10_000).unwrap();
        core.cursor_dmabuf(10, 50, 60, 14, 22).unwrap();

        let c1 = core.connect_viewer();
        assert!(core.has_pending_output(c1));
        let msgs = drain_core(&mut core, c1);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].bytes[0], protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(msgs[1].bytes[0], protocol::TAG_IMPORT_DMABUF);
        assert_eq!(msgs[1].fd, Some(777));
        assert_eq!(msgs[2].bytes[0], protocol::TAG_PRESENT);
        assert_eq!(
            protocol::decode_u64(&msgs[2].bytes[protocol::HEADER_LEN + 12..]),
            10_000
        );
        assert_eq!(msgs[3].bytes[0], protocol::TAG_CURSOR_DMABUF);
        assert_eq!(msgs[3].bytes[1], protocol::CURSOR_FLAG_HOTSPOT);
        assert!(!core.has_pending_output(c1));

        // Partial outbound write requeue stays ahead of coalesced presents.
        core.frame_dmabuf(0, 10, 20_000).unwrap();
        core.frame_dmabuf(0, 10, 30_000).unwrap();
        let blocked = core.enqueue_control_to(c1, protocol::encode_scanout_removed(1).cast_no_fd());
        assert!(blocked.is_empty());
        let mut first = core.next_outbound(c1).unwrap();
        assert_eq!(first.bytes[0], protocol::TAG_SCANOUT_REMOVED);
        first.offset = 2;
        core.requeue_outbound(c1, first);
        let resumed = core.next_outbound(c1).unwrap();
        assert_eq!(
            (resumed.bytes[0], resumed.offset),
            (protocol::TAG_SCANOUT_REMOVED, 2)
        );
        let coalesced = drain_core(&mut core, c1);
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
        let after_destroy = drain_core(&mut core, c1);
        assert_eq!(
            after_destroy.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            vec![protocol::TAG_DESTROY_DMABUF, protocol::TAG_CURSOR_HIDE]
        );

        // Connect a healthy second streamer c2 alongside c1; stalling c1 leaves c2 connected!
        let c2 = core.connect_viewer();
        let _ = drain_core(&mut core, c2);

        let key_down = [
            1u16.to_le_bytes(),
            30u16.to_le_bytes(),
            1u16.to_le_bytes(),
            0u16.to_le_bytes(),
        ]
        .concat();
        let btn_down = [
            1u16.to_le_bytes(),
            272u16.to_le_bytes(),
            1u16.to_le_bytes(),
            0u16.to_le_bytes(),
        ]
        .concat();
        let mut kframe = protocol::encode_input(InputDevice::Keyboard, &key_down).bytes;
        kframe.extend_from_slice(&protocol::encode_input(InputDevice::Tablet, &btn_down).bytes);
        let split = kframe.len() / 2;
        let f1 = core.feed_streamer_bytes(c1, &kframe[..split], 0);
        assert!(!f1.disconnected);
        let f2 = core.feed_streamer_bytes(c1, &kframe[split..], 0);
        assert_eq!(f1.writes.len() + f2.writes.len(), 2);

        for _ in 0..MAX_CONTROL_QUEUE {
            assert!(
                core.enqueue_control_to(c1, protocol::encode_scanout_removed(0).cast_no_fd())
                    .is_empty()
            );
        }
        let overflow_writes =
            core.enqueue_control_to(c1, protocol::encode_scanout_removed(0).cast_no_fd());
        assert!(!core.is_connected(c1));
        assert!(core.is_connected(c2));
        assert_eq!(overflow_writes.len(), 2);
        assert_eq!(overflow_writes[0].device, InputDevice::Keyboard);
        assert_eq!(overflow_writes[1].device, InputDevice::Tablet);
    }

    #[test]
    fn guest_hdr_tracks_the_controlling_viewer_not_the_lease_format() {
        let mut core = BridgeCore::<u32>::new();
        let apple = core.connect_viewer();
        let rdp = core.connect_viewer();
        let join = |id| protocol::encode_seat_join(id, SeatProtocol::Apple).bytes;
        let hdr = |id, enabled| protocol::encode_seat_hdr(id, enabled).bytes;
        let take = |id| protocol::encode_seat_take_control(id).bytes;
        core.feed_streamer_bytes(apple, &join(1), 0);
        core.feed_streamer_bytes(apple, &join(2), 1);
        core.feed_streamer_bytes(apple, &hdr(2, true), 2);
        core.feed_streamer_bytes(
            apple,
            &protocol::request_format(vvv_bridge_proto::shm::Format::Bt2020Pq10).bytes,
            3,
        );
        core.edr_capable = true;
        assert_eq!(core.primary_hdr(), None);
        core.feed_streamer_bytes(apple, &take(2), 4);
        assert_eq!(core.primary_hdr(), Some(true));
        assert_eq!(core.scanout_format(), vvv_bridge_proto::shm::Format::Bgra);
        core.feed_streamer_bytes(apple, &hdr(2, false), 5);
        assert_eq!(core.primary_hdr(), Some(false));
        core.feed_streamer_bytes(apple, &hdr(2, true), 6);
        core.edr_capable = false;
        assert_eq!(core.primary_hdr(), None);
        core.edr_capable = true;
        assert_eq!(core.primary_hdr(), Some(true));
        core.feed_streamer_bytes(
            rdp,
            &protocol::encode_seat_join(2, SeatProtocol::Rdp).bytes,
            7,
        );
        core.feed_streamer_bytes(rdp, &hdr(2, true), 8);
        core.feed_streamer_bytes(rdp, &take(2), 9);
        assert_eq!(core.primary_hdr(), Some(false));
        core.disconnect_streamer(rdp, 10);
        assert_eq!(core.primary_hdr(), Some(true));
        core.feed_streamer_bytes(apple, &protocol::encode_seat_leave(2).bytes, 11);
        assert_eq!(core.primary_hdr(), None);
        core.feed_streamer_bytes(apple, &join(2), 12);
        core.feed_streamer_bytes(apple, &take(2), 13);
        assert_eq!(core.primary_hdr(), None);
        core.feed_streamer_bytes(apple, &hdr(2, true), 14);
        core.disconnect_streamer(apple, 15);
        assert_eq!(core.primary_hdr(), None);

        let next = core.connect_viewer();
        core.feed_streamer_bytes(next, &join(1), 16);
        assert_eq!(core.primary_hdr(), None);
        core.feed_streamer_bytes(next, &hdr(1, false), 17);
        assert_eq!(core.primary_hdr(), Some(false));
    }

    #[test]
    fn refresh_follows_primary_until_last_viewer_leaves() {
        let mut core = BridgeCore::<u32>::new();
        let apple = core.connect_viewer();
        let rdp = core.connect_viewer();
        assert_eq!(core.primary_refresh_hz(), None);
        let join = protocol::encode_seat_join(1, SeatProtocol::Apple);
        core.feed_streamer_bytes(apple, &join.bytes, 1);
        assert_eq!(core.primary_refresh_hz(), Some(60));
        let layout = protocol::encode_seat_layout(
            1,
            SeatLayoutWire {
                backing: (1952, 1664),
                logical: (976, 832),
                refresh_hz: 120,
            },
        );
        core.feed_streamer_bytes(apple, &layout.bytes, 2);
        let join_rdp = protocol::encode_seat_join(1, SeatProtocol::Rdp);
        core.feed_streamer_bytes(rdp, &join_rdp.bytes, 3);
        assert_eq!(core.primary_refresh_hz(), Some(120));
        core.feed_streamer_bytes(rdp, &protocol::encode_seat_take_control(1).bytes, 4);
        assert_eq!(core.primary_refresh_hz(), Some(60));
        core.disconnect_streamer(rdp, 5);
        assert_eq!(core.primary_refresh_hz(), Some(120));
        core.feed_streamer_bytes(apple, &protocol::encode_seat_leave(1).bytes, 6);
        assert_eq!(core.primary_refresh_hz(), None);
    }

    #[test]
    fn sans_io_multi_streamer_seat_arbitration_and_promotion() {
        let mut core = BridgeCore::<u32>::new();
        core.set_initial_display_config((1280, 720, 96, 60));
        let vnc = core.connect_viewer();
        let rdp = core.connect_viewer();
        let _ = drain_core(&mut core, vnc);
        let _ = drain_core(&mut core, rdp);

        // VNC viewer joins first (primary), presses key 30, moves pointer to (100, 200).
        let mut vnc_in = protocol::encode_seat_join(1, SeatProtocol::Apple).bytes;
        vnc_in.extend_from_slice(
            &protocol::encode_input(
                InputDevice::Keyboard,
                &encode_report(&[VirtioInputEvent::key(30, true)]),
            )
            .bytes,
        );
        vnc_in.extend_from_slice(&protocol::encode_pointer_pos(100, 200).bytes);
        let res = core.feed_streamer_bytes(vnc, &vnc_in, 1_000);
        assert_eq!(res.writes.len(), 1);
        let _ = drain_core(&mut core, vnc);
        let _ = drain_core(&mut core, rdp);

        // RDP viewer joins second (observer) and sets preferred layout 864x1024; its input/resize are gated!
        let mut rdp_in = protocol::encode_seat_join(1, SeatProtocol::Rdp).bytes;
        rdp_in.extend_from_slice(
            &protocol::encode_seat_layout(
                1,
                SeatLayoutWire {
                    backing: (864, 1024),
                    logical: (864, 1024),
                    refresh_hz: 60,
                },
            )
            .bytes,
        );
        rdp_in.extend_from_slice(
            &protocol::encode_input(
                InputDevice::Keyboard,
                &encode_report(&[VirtioInputEvent::key(44, true)]),
            )
            .bytes,
        );
        rdp_in.extend_from_slice(&protocol::encode_resize(864, 1024, 96, 60).bytes);
        let res_rdp = core.feed_streamer_bytes(rdp, &rdp_in, 2_000);
        assert!(
            res_rdp.writes.is_empty(),
            "observer input must be blocked at bridge"
        );
        assert!(
            res_rdp.resizes.is_empty(),
            "observer resize must be blocked at bridge"
        );
        // Observer receives primary pointer (100, 200) once 2 viewers are active.
        let rdp_msgs = drain_core(&mut core, rdp);
        assert!(
            rdp_msgs
                .iter()
                .any(|m| m.bytes[0] == protocol::TAG_PRIMARY_POINTER)
        );
        let _ = drain_core(&mut core, vnc);

        // RDP takes control: releases VNC's held key 30, sets promoting=true, allows RDP resize!
        let mut take = protocol::encode_seat_take_control(1).bytes;
        take.extend_from_slice(&protocol::encode_resize(864, 1024, 96, 60).bytes);
        let res_take = core.feed_streamer_bytes(rdp, &take, 3_000);
        assert_eq!(res_take.writes.len(), 1);
        assert_eq!(&res_take.writes[0].bytes[..8], &[1, 0, 30, 0, 0, 0, 0, 0]);
        assert_eq!(res_take.resizes, vec![(864, 1024, 96, 60)]);
        assert!(core.seat_promoting.is_some());

        let vnc_take_msgs = drain_core(&mut core, vnc);
        let seat_msg = vnc_take_msgs
            .iter()
            .rfind(|m| m.bytes[0] == protocol::TAG_SEAT_STATE)
            .unwrap();
        assert_eq!(seat_msg.bytes[1], protocol::SEAT_FLAG_PROMOTING);
        let _ = drain_core(&mut core, rdp);

        // Presenting 864x1024 scanout clears promoting=false and broadcasts updated SeatState!
        core.publish(
            0,
            (864, 1024),
            None,
            protocol::lease_with_format(0, 864, 1024, 4000, 1, vvv_bridge_proto::shm::Format::Bgra),
        );
        assert!(core.seat_promoting.is_none());
        let post_present = drain_core(&mut core, vnc);
        let cleared = post_present
            .iter()
            .find(|m| m.bytes[0] == protocol::TAG_SEAT_STATE)
            .unwrap();
        assert_eq!(cleared.bytes[1], 0);
    }

    #[test]
    fn previews_keep_native_pixels_without_selecting_hdr() {
        use protocol::{Subscription, subscribe};
        use vvv_bridge_proto::shm::Format;
        let mut core = BridgeCore::<u32>::new();
        let preview = core.connect_streamer();
        core.feed_streamer_bytes(preview, &subscribe(Subscription::Preview).bytes, 0);
        assert_eq!(core.scanout_format(), Format::Bgra);
        core.edr_capable = true;
        assert_eq!(core.scanout_format(), Format::Bt2020Pq10);
        assert_eq!(core.primary_hdr(), None);
        let viewer = core.connect_viewer();
        core.feed_streamer_bytes(viewer, &protocol::request_format(Format::Nv12).bytes, 1);
        assert_eq!(core.scanout_format(), Format::Nv12);
        core.disconnect_streamer(viewer, 2);
        assert_eq!(core.scanout_format(), Format::Bt2020Pq10);
        assert_eq!(core.primary_hdr(), None);
    }

    #[test]
    fn preview_pulls_only_the_latest_and_never_votes_or_joins() {
        use protocol::{PreviewRequest::*, Subscription, next_frame, subscribe};
        use vvv_bridge_proto::shm::Format;
        let mut core = BridgeCore::<u32>::new();
        let viewer = core.connect_viewer();
        core.feed_streamer_bytes(viewer, &protocol::request_format(Format::Nv12).bytes, 0);
        let id = core.connect_streamer();
        let frame = |n| protocol::lease_with_format(0, 4, 2, n as u64, n, Format::Nv12);
        core.publish(0, (4, 2), None, frame(1));
        assert!(!core.has_pending_output(id));
        core.feed_streamer_bytes(id, &subscribe(Subscription::Preview).bytes, 0);
        core.audio_pcm(48_000, 2, &[1, 2]);
        core.cursor_shm(1, 1, &[0; 4], 0, 0, 0, 0);
        assert_eq!(drain_core(&mut core, id).len(), 1); // config only
        assert_eq!(core.scanout_format(), Format::Nv12);
        core.feed_streamer_bytes(id, &next_frame(Replay).bytes, 0);
        assert_eq!(core.next_outbound(id).unwrap().fd, Some(1));
        core.feed_streamer_bytes(id, &next_frame(Next).bytes, 0);
        assert!(!core.has_pending_output(id));
        core.publish(0, (4, 2), None, frame(2));
        core.publish(0, (4, 2), None, frame(3));
        assert_eq!(core.next_outbound(id).unwrap().fd, Some(3));
        assert!(core.next_outbound(id).is_none());
        core.feed_streamer_bytes(id, &next_frame(Next).bytes, 0);
        core.feed_streamer_bytes(id, &next_frame(Pause).bytes, 0);
        assert_eq!(
            core.next_outbound(id).unwrap().bytes.as_slice(),
            next_frame(Pause).bytes
        );
        core.publish(0, (4, 2), None, frame(4));
        assert!(!core.has_pending_output(id));
        for _ in 0..2 {
            core.feed_streamer_bytes(id, &next_frame(Replay).bytes, 0);
            assert_eq!(core.next_outbound(id).unwrap().fd, Some(4));
        }
        assert!(
            core.feed_streamer_bytes(
                id,
                &protocol::encode_seat_join(1, protocol::SeatProtocol::Apple).bytes,
                0
            )
            .disconnected
        );
        assert_eq!(core.scanout_format(), Format::Nv12);
    }

    #[test]
    fn late_viewer_receives_removal_until_a_new_scanout_is_live() {
        let mut core = BridgeCore::<u32>::new();
        let present = |core: &mut BridgeCore<u32>, fd| {
            core.publish(
                0,
                (2, 1),
                None,
                protocol::lease_with_format(0, 2, 1, 555, fd, vvv_bridge_proto::shm::Format::Bgra),
            );
        };
        present(&mut core, 1);
        core.scanout_removed(0);
        let viewer = core.connect_viewer();
        let messages = drain_core(&mut core, viewer);
        assert_eq!(
            messages.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            [protocol::TAG_DISPLAY_CONFIG, protocol::TAG_SCANOUT_REMOVED]
        );
        present(&mut core, 2);
        assert_eq!(core.next_outbound(viewer).unwrap().fd, Some(2));
        let next = core.connect_viewer();
        let messages = drain_core(&mut core, next);
        assert_eq!(
            messages.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            [protocol::TAG_DISPLAY_CONFIG, protocol::TAG_SHM_FRAME]
        );
    }

    #[test]
    fn sans_io_bridge_core_shm_cursor_and_malformed_streamer_disconnect() {
        let mut core = BridgeCore::<u32>::new();
        let c1 = core.connect_viewer();
        core.publish(
            0,
            (2, 1),
            None,
            protocol::lease_with_format(0, 2, 1, 555, 1, vvv_bridge_proto::shm::Format::Bgra),
        );
        core.cursor_shm(1, 1, &[1, 2, 3, 4], 9, -3, 1, 0);
        let msgs = drain_core(&mut core, c1);
        assert_eq!(
            msgs.iter().map(|m| m.bytes[0]).collect::<Vec<_>>(),
            vec![
                protocol::TAG_DISPLAY_CONFIG,
                protocol::TAG_SHM_FRAME,
                protocol::TAG_CURSOR_SHM,
            ]
        );
        core.publish(
            0,
            (2, 1),
            None,
            protocol::lease_with_format(0, 2, 1, 777, 1, vvv_bridge_proto::shm::Format::Bgra),
        );
        assert!(core.scanout_removed(0).is_empty());
        let after_rm = drain_core(&mut core, c1);
        assert_eq!(after_rm.len(), 1);
        assert_eq!(after_rm[0].bytes[0], protocol::TAG_SCANOUT_REMOVED);

        let mut combined =
            protocol::encode_input(InputDevice::Keyboard, &[1, 0, 45, 0, 1, 0, 0, 0]).bytes;
        combined.extend_from_slice(&protocol::encode_resize(1600, 900, 96, 60).bytes);
        let ok = core.feed_streamer_bytes(c1, &combined, 0);
        assert!(!ok.disconnected);
        assert_eq!(ok.resizes, vec![(1600, 900, 96, 60)]);
        assert_eq!(ok.writes.len(), 1);

        let bad = [250u8, 0, 0, 0, 0, 0, 0, 0];
        let fail = core.feed_streamer_bytes(c1, &bad, 0);
        assert!(fail.disconnected);
        assert!(fail.resizes.is_empty());
        assert_eq!(fail.writes.len(), 1);
        assert_eq!(fail.writes[0].device, InputDevice::Keyboard);
        assert_eq!(&fail.writes[0].bytes[..8], &[1, 0, 45, 0, 0, 0, 0, 0]);
        assert!(!core.is_connected(c1));
    }

    #[test]
    fn power_button_packet_and_delivery() -> io::Result<()> {
        let packet = build_power_button_packet();
        assert_eq!(packet.len(), 32);
        assert_eq!(&packet[0..8], &[1, 0, 116, 0, 1, 0, 0, 0]);
        assert_eq!(&packet[8..16], &[0; 8]);
        assert_eq!(&packet[16..24], &[1, 0, 116, 0, 0, 0, 0, 0]);
        assert_eq!(&packet[24..32], &[0; 8]);

        let mut st = BridgeState::new();
        assert!(!st.press_power_button());

        let (kb_tx, mut kb_rx) = UnixStream::pair()?;
        kb_rx.set_nonblocking(true)?;
        st.keyboard_stream = Some(VirtioStream::new(kb_tx));
        let c1 = st.core.connect_viewer();
        st.core
            .streamers
            .get_mut(&c1)
            .unwrap()
            .pressed_keys
            .insert(KEY_POWER);
        assert!(st.press_power_button());
        assert!(!st.core.streamers[&c1].pressed_keys.contains(&KEY_POWER));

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
    fn mouse_owns_both_wheel_resolutions_even_in_mixed_tablet_reports() -> io::Result<()> {
        for vmapple in [false, true] {
            let mut st = BridgeState::new();
            st.core.vmapple = vmapple;
            let (tx, _rx) = UnixStream::pair()?;
            let viewer = st.connect_viewer(tx)?;
            let (tablet, mut tablet_rx) = UnixStream::pair()?;
            let (mouse, mut mouse_rx) = UnixStream::pair()?;
            tablet_rx.set_nonblocking(true)?;
            mouse_rx.set_nonblocking(true)?;
            st.tablet_stream = Some(VirtioStream::new(tablet));
            st.mouse_stream = Some(VirtioStream::new(mouse));

            let fine = VirtioInputEvent::rel(11, 120);
            let click = VirtioInputEvent::rel(8, 1);
            let wheel = encode_report(&[fine, click]);
            let gesture = encode_report(&[VirtioInputEvent::SCROLL_GESTURE, fine, click]);
            let mut buf = [0; 128];
            st.forward_input(viewer, InputDevice::Tablet, &gesture);
            let n = mouse_rx.read(&mut buf)?;
            assert_eq!(&buf[..n], if vmapple { &gesture } else { &wheel });

            let x = VirtioInputEvent::abs(0, 200);
            let button = VirtioInputEvent::key(0x110, true);
            let horizontal = VirtioInputEvent::rel(6, -1);
            let mut mixed = encode_report(&[x, button, fine, click]);
            mixed.extend(encode_report(&[horizontal]));
            st.forward_input(viewer, InputDevice::Tablet, &mixed);
            let n = tablet_rx.read(&mut buf)?;
            assert_eq!(&buf[..n], encode_report(&[x, button]));
            let n = mouse_rx.read(&mut buf)?;
            assert_eq!(&buf[..n], [wheel, encode_report(&[horizontal])].concat());
            for rx in [&mut tablet_rx, &mut mouse_rx] {
                assert_eq!(
                    rx.read(&mut buf).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
        }
        Ok(())
    }

    #[test]
    fn phased_scroll_uses_trackpad_only_and_releases_on_disconnect() -> io::Result<()> {
        use vvv_bridge_proto::input::{BTN_TOUCH, ScrollPhase, iter_events};
        let mut st = BridgeState::new();
        let (tx, _rx) = UnixStream::pair()?;
        let viewer = st.connect_viewer(tx)?;
        let (mouse, mut mouse_rx) = UnixStream::pair()?;
        let (pad, mut pad_rx) = UnixStream::pair()?;
        mouse_rx.set_nonblocking(true)?;
        pad_rx.set_nonblocking(true)?;
        st.mouse_stream = Some(VirtioStream::new(mouse));
        let fine = VirtioInputEvent::rel(11, 8);
        let gesture = |phase: ScrollPhase| {
            encode_report(&[VirtioInputEvent::SCROLL_GESTURE, phase.marker(), fine])
        };
        let mut buf = [0; 512];
        // A regular guest retains momentum without the additional marker.
        st.forward_input(viewer, InputDevice::Tablet, &gesture(ScrollPhase::Momentum));
        let n = mouse_rx.read(&mut buf)?;
        assert_eq!(&buf[..n], encode_report(&[fine]));
        st.trackpad_stream = Some(VirtioStream::new(pad));
        // Unphased precision wheel input (including RDP) stays on the mouse.
        let unphased = encode_report(&[VirtioInputEvent::SCROLL_GESTURE, fine]);
        st.forward_input(viewer, InputDevice::Tablet, &unphased);
        let n = mouse_rx.read(&mut buf)?;
        assert_eq!(&buf[..n], encode_report(&[fine]));
        st.forward_input(viewer, InputDevice::Tablet, &gesture(ScrollPhase::Momentum));
        assert_eq!(
            pad_rx.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        st.forward_input(viewer, InputDevice::Tablet, &gesture(ScrollPhase::Begin));
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, true)));
        st.forward_input(viewer, InputDevice::Tablet, &gesture(ScrollPhase::End));
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, false)));
        st.forward_input(viewer, InputDevice::Tablet, &gesture(ScrollPhase::Begin));
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, true)));
        st.disconnect_streamer(viewer);
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, false)));
        assert_eq!(
            mouse_rx.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn unavailable_virtual_mac_drops_gestures_but_keeps_wheel_input() -> io::Result<()> {
        use vvv_bridge_proto::{input::ScrollPhase, mac_gesture::MacGesture};
        let mut st = BridgeState::new();
        st.core.vmapple = true;
        let (mouse, mut mouse_rx) = UnixStream::pair()?;
        mouse_rx.set_nonblocking(true)?;
        st.mouse_stream = Some(VirtioStream::new(mouse));
        let (tx, rx) = UnixStream::pair()?;
        let viewer = st.connect_viewer(tx)?;
        // The viewer must choose the Mac route even before the guest opens HID.
        assert!(drain_available(&rx)?.iter().any(|(tag, flags, _, _)| {
            *tag == protocol::TAG_DISPLAY_CONFIG
                && flags & protocol::DISPLAY_FLAG_MAC_GESTURES != 0
                && flags & protocol::DISPLAY_FLAG_TRACKPAD == 0
        }));

        let fine = VirtioInputEvent::rel(11, 8);
        let precise = encode_report(&[VirtioInputEvent::SCROLL_GESTURE, fine]);
        let click = encode_report(&[VirtioInputEvent::rel(8, -1)]);
        for reset in [false, true] {
            if reset {
                let (pad, _pad_rx) = UnixStream::pair()?;
                st.trackpad_stream = Some(VirtioStream::new(pad));
                st.flush_virtio();
                st.handle_trackpad_events(PollFlags::HUP);
                st.flush_virtio();
                st.flush_all_streamers();
                assert!(
                    !drain_available(&rx)?
                        .iter()
                        .any(|(tag, _, _, _)| { *tag == protocol::TAG_DISPLAY_CONFIG })
                );
            }
            for sample in [
                MacGesture::Scroll {
                    phase: 1,
                    momentum: 0,
                    x: 1,
                    y: 0,
                },
                MacGesture::Scroll {
                    phase: 0,
                    momentum: 2,
                    x: 0,
                    y: -2,
                },
                MacGesture::Magnify {
                    phase: 1,
                    delta: 0.2,
                },
                MacGesture::Rotate {
                    phase: 1,
                    degrees: 15.0,
                },
            ] {
                assert!(
                    st.core
                        .apply_input(viewer, InputDevice::MacGesture, &sample.to_le_bytes())
                        .is_none()
                );
            }
            // A legacy streamer can still send a phase marker in a tablet report.
            for phase in [ScrollPhase::Begin, ScrollPhase::Momentum] {
                let packet =
                    encode_report(&[VirtioInputEvent::SCROLL_GESTURE, phase.marker(), fine]);
                st.forward_input(viewer, InputDevice::Tablet, &packet);
            }
            let mut buf = [0; 128];
            assert_eq!(
                mouse_rx.read(&mut buf).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            for packet in [&precise, &click] {
                st.forward_input(viewer, InputDevice::Tablet, packet);
                mouse_rx.read_exact(&mut buf[..packet.len()])?;
                assert_eq!(&buf[..packet.len()], packet);
            }
        }
        Ok(())
    }

    #[test]
    fn virtual_mac_keeps_adjacent_motion_lift_and_momentum_in_order() -> io::Result<()> {
        use vvv_bridge_proto::mac_gesture::MacGesture;
        let mut st = BridgeState::new();
        st.core.vmapple = true;
        let (pad, mut pad_rx) = UnixStream::pair()?;
        pad_rx.set_nonblocking(true)?;
        st.trackpad_stream = Some(VirtioStream::new(pad));
        st.flush_virtio();
        let (tx, rx) = UnixStream::pair()?;
        let viewer = st.connect_viewer(tx)?;
        assert!(drain_available(&rx)?.iter().any(|(tag, flags, _, _)| {
            *tag == protocol::TAG_DISPLAY_CONFIG
                && flags & protocol::DISPLAY_FLAG_MAC_GESTURES != 0
                && flags & protocol::DISPLAY_FLAG_TRACKPAD == 0
        }));
        let scroll = |phase, momentum, y| {
            MacGesture::Scroll {
                phase,
                momentum,
                x: 0,
                y,
            }
            .to_le_bytes()
        };
        let expected = [
            scroll(1, 0, 1),
            scroll(2, 0, 5),
            scroll(4, 0, 0),
            scroll(0, 1, 3),
        ];
        // Contact reports and invalid phase combinations must never share
        // the virtual device stream.
        st.forward_input(
            viewer,
            InputDevice::Trackpad,
            &TrackpadTransform::END.to_le_bytes(),
        );
        st.forward_input(viewer, InputDevice::MacGesture, &scroll(4, 1, 5));
        for packet in expected {
            st.forward_input(viewer, InputDevice::MacGesture, &packet);
        }
        let mut got = [0; MacGesture::SIZE * 4];
        pad_rx.read_exact(&mut got)?;
        assert_eq!(got.as_slice(), expected.concat());
        st.disconnect_streamer(viewer);
        let mut tail = [0; MacGesture::SIZE];
        pad_rx.read_exact(&mut tail)?;
        assert_eq!(tail, scroll(0, 3, 0));
        Ok(())
    }

    #[test]
    fn advertises_transforms_only_while_connected_and_lifts_on_viewer_exit() -> io::Result<()> {
        use vvv_bridge_proto::input::{BTN_TOUCH, iter_events};
        let mut st = BridgeState::new();
        let (tx, rx) = UnixStream::pair()?;
        let viewer = st.connect_viewer(tx)?;
        let check_config = |rx: &UnixStream, enabled| -> io::Result<()> {
            let frames = drain_available(rx)?;
            assert!(frames.iter().any(|(tag, flags, _, _)| {
                *tag == protocol::TAG_DISPLAY_CONFIG
                    && (flags & protocol::DISPLAY_FLAG_TRACKPAD != 0) == enabled
            }));
            Ok(())
        };
        check_config(&rx, false)?;
        let (pad, mut pad_rx) = UnixStream::pair()?;
        pad_rx.set_nonblocking(true)?;
        st.trackpad_stream = Some(VirtioStream::new(pad));
        st.flush_virtio();
        st.flush_all_streamers();
        check_config(&rx, true)?;
        let mut buf = [0; 512];
        let sample = TrackpadTransform {
            scale: 1.2,
            rotation_degrees: 15.0,
        };
        st.forward_input(viewer, InputDevice::Trackpad, &sample.to_le_bytes());
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, true)));
        let (next_tx, next_rx) = UnixStream::pair()?;
        st.connect_viewer(next_tx)?;
        check_config(&next_rx, true)?;
        st.disconnect_streamer(viewer);
        let n = pad_rx.read(&mut buf)?;
        assert!(iter_events(&buf[..n]).any(|ev| ev == VirtioInputEvent::key(BTN_TOUCH, false)));
        // No more writes are queued. Closing the peer must still withdraw
        // the capability before the next viewer gesture.
        let mut fds = [st.trackpad_poll_fd().unwrap()];
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        assert_eq!(poll(&mut fds, Some(&now))?, 0);
        drop(pad_rx);
        assert_eq!(poll(&mut fds, Some(&now))?, 1);
        let events = fds[0].revents();
        st.handle_trackpad_events(events);
        st.flush_virtio();
        st.flush_all_streamers();
        check_config(&next_rx, false)
    }

    #[test]
    fn routes_relative_mouse_gamepad_and_bounded_audio() -> io::Result<()> {
        let mut st = BridgeState::new();
        let (rel_tx, mut rel_rx) = UnixStream::pair()?;
        let (gp_tx, mut gp_rx) = UnixStream::pair()?;
        rel_rx.set_nonblocking(true)?;
        gp_rx.set_nonblocking(true)?;
        st.mouse_stream = Some(VirtioStream::new(rel_tx));
        st.gamepad_stream = Some(VirtioStream::new(gp_tx));

        let (tx, rx) = UnixStream::pair()?;
        let c1 = st.connect_viewer(tx)?;

        let mouse_pkt = encode_report(&[
            VirtioInputEvent::rel(vvv_bridge_proto::input::REL_X, 5),
            VirtioInputEvent::key(272, true),
        ]);
        let gamepad_pkt = encode_report(&[
            VirtioInputEvent::abs(vvv_bridge_proto::input::ABS_X, 40000),
            VirtioInputEvent::key(vvv_bridge_proto::input::BTN_SOUTH, true),
        ]);
        st.forward_input(c1, InputDevice::Mouse, &mouse_pkt);
        st.forward_input(c1, InputDevice::Gamepad, &gamepad_pkt);

        let mut buf = [0u8; 128];
        let n_rel = rel_rx.read(&mut buf)?;
        assert_eq!(&buf[..n_rel], mouse_pkt.as_slice());
        let n_gp = gp_rx.read(&mut buf)?;
        assert_eq!(&buf[..n_gp], gamepad_pkt.as_slice());

        let _ = drain_available(&rx)?;
        for i in 0..(MAX_AUDIO_QUEUE + 4) {
            st.audio_pcm(48_000, 2, &[i as u8; 8]);
        }
        assert!(st.core.is_connected(c1));
        st.flush_all_streamers();
        let msgs = drain_available(&rx)?;
        assert_eq!(msgs.len(), MAX_AUDIO_QUEUE);
        assert_eq!(msgs[0].0, protocol::TAG_AUDIO_PCM);
        assert_eq!(&msgs[0].2[8..], &[4u8; 8]);
        assert_eq!(
            &msgs[MAX_AUDIO_QUEUE - 1].2[8..],
            &[(MAX_AUDIO_QUEUE + 3) as u8; 8]
        );

        st.disconnect_streamer(c1);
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
    fn routes_touch_and_releases_active_mt_slots_on_disconnect() -> io::Result<()> {
        use vvv_bridge_proto::input::{
            ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_SLOT, ABS_MT_TRACKING_ID, BTN_TOUCH,
        };
        let mut st = BridgeState::new();
        let (touch_tx, mut touch_rx) = UnixStream::pair()?;
        touch_rx.set_nonblocking(true)?;
        st.touch_stream = Some(VirtioStream::new(touch_tx));

        let (tx, _rx) = UnixStream::pair()?;
        let c1 = st.connect_viewer(tx)?;

        let touch_pkt = encode_report(&[
            VirtioInputEvent::abs(ABS_MT_SLOT, 0),
            VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 0),
            VirtioInputEvent::abs(ABS_MT_POSITION_X, 1000),
            VirtioInputEvent::abs(ABS_MT_POSITION_Y, 2000),
            VirtioInputEvent::abs(ABS_MT_SLOT, 2),
            VirtioInputEvent::abs(ABS_MT_TRACKING_ID, 2),
            VirtioInputEvent::abs(ABS_MT_POSITION_X, 3000),
            VirtioInputEvent::abs(ABS_MT_POSITION_Y, 4000),
            VirtioInputEvent::key(BTN_TOUCH, true),
        ]);
        st.forward_input(c1, InputDevice::Touch, &touch_pkt);

        let mut buf = [0u8; 256];
        let n = touch_rx.read(&mut buf)?;
        assert_eq!(&buf[..n], touch_pkt.as_slice());

        st.disconnect_streamer(c1);
        let n_rel = touch_rx.read(&mut buf)?;
        let expected_release = encode_report(&[
            VirtioInputEvent::abs(ABS_MT_SLOT, 0),
            VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
            VirtioInputEvent::abs(ABS_MT_SLOT, 2),
            VirtioInputEvent::abs(ABS_MT_TRACKING_ID, -1),
            VirtioInputEvent::key(BTN_TOUCH, false),
        ]);
        assert_eq!(&buf[..n_rel], expected_release.as_slice());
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

    #[test]
    fn clipboard_routes_bidirectionally_and_enforces_primary_seat() -> io::Result<()> {
        use vvv_bridge_proto::{
            ClipboardFormat,
            vdagent::{
                VD_AGENT_CLIPBOARD_IMAGE_PNG, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                VD_AGENT_CLIPBOARD_UTF8_TEXT, VDP_CLIENT_PORT, VdagentCodec, VdagentMessage,
                default_linux_guest_caps,
            },
        };

        let mut st = BridgeState::new();
        let (vd_bridge, mut vd_guest) = UnixStream::pair()?;
        vd_guest.set_nonblocking(true)?;
        st.connect_vdagent(vd_bridge)?;

        let mut guest_codec = VdagentCodec::new(default_linux_guest_caps());
        let mut raw = [0u8; 4096];
        let n = vd_guest.read(&mut raw)?;
        let init_msgs = guest_codec.feed(&raw[..n]).unwrap();
        assert!(matches!(
            init_msgs.as_slice(),
            [VdagentMessage::AnnounceCapabilities { request: true, .. }]
        ));

        // Guest announces capabilities.
        let guest_hello = guest_codec.encode_announce(VDP_CLIENT_PORT, true);
        vd_guest.write_all(&guest_hello)?;
        st.read_vdagent_input();
        let n = vd_guest.read(&mut raw)?;
        let host_replies = guest_codec.feed(&raw[..n]).unwrap();
        assert!(host_replies.iter().any(|m| matches!(
            m,
            VdagentMessage::AnnounceCapabilities { request: false, .. }
        )));

        // Connect two streamers: primary (Apple viewer 10) and observer (RDP viewer 20).
        let (s1_bridge, s1_client) = UnixStream::pair()?;
        let (s2_bridge, s2_client) = UnixStream::pair()?;
        let c1 = st.connect_viewer(s1_bridge)?;
        let c2 = st.connect_viewer(s2_bridge)?;
        protocol::send_msg_blocking(
            s1_client.as_fd(),
            protocol::encode_seat_join(10, SeatProtocol::Apple),
        )?;
        protocol::send_msg_blocking(
            s2_client.as_fd(),
            protocol::encode_seat_join(20, SeatProtocol::Rdp),
        )?;
        st.read_all_streamer_input();
        st.flush_all_streamers();
        let _ = drain_available(&s1_client)?;
        let _ = drain_available(&s2_client)?;

        // 1. Observer attempts to grab guest clipboard -> ignored.
        protocol::send_msg_blocking(
            s2_client.as_fd(),
            protocol::encode_viewer_clipboard_grab(20, ClipboardFormat::Utf8Text.bit()),
        )?;
        st.read_all_streamer_input();
        assert!(matches!(
            vd_guest.read(&mut raw),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        ));

        // 2. Primary grabs guest clipboard -> guest receives VD_AGENT_CLIPBOARD_GRAB, requests UTF8, gets data.
        let both_mask = ClipboardFormat::Utf8Text.bit() | ClipboardFormat::ImagePng.bit();
        protocol::send_msg_blocking(
            s1_client.as_fd(),
            protocol::encode_viewer_clipboard_grab(10, both_mask),
        )?;
        st.read_all_streamer_input();
        let n = vd_guest.read(&mut raw)?;
        let g_msgs = guest_codec.feed(&raw[..n]).unwrap();
        assert_eq!(
            g_msgs,
            vec![VdagentMessage::ClipboardGrab {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_CLIPBOARD_IMAGE_PNG],
            }]
        );

        let g_req = guest_codec.encode(
            VDP_CLIENT_PORT,
            &VdagentMessage::ClipboardRequest {
                selection: 0,
                data_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
            },
        );
        vd_guest.write_all(&g_req)?;
        st.read_vdagent_input();
        st.flush_all_streamers();

        let s1_msgs = drain_available(&s1_client)?;
        assert_eq!(s1_msgs.len(), 1);
        assert_eq!(s1_msgs[0].0, protocol::TAG_CLIPBOARD_REQUEST);
        assert_eq!(protocol::decode_u64(&s1_msgs[0].2[0..8]), 10);
        let bridge_req_id = protocol::decode_u32(&s1_msgs[0].2[8..12]);
        assert_eq!(s1_msgs[0].2[12], ClipboardFormat::Utf8Text as u8);

        protocol::send_msg_blocking(
            s1_client.as_fd(),
            protocol::encode_viewer_clipboard_data(
                10,
                bridge_req_id,
                Some(ClipboardFormat::Utf8Text),
                b"hello\r\nworld\0",
            ),
        )?;
        st.read_all_streamer_input();
        let n = vd_guest.read(&mut raw)?;
        assert_eq!(
            guest_codec.feed(&raw[..n]).unwrap(),
            vec![VdagentMessage::ClipboardData {
                selection: 0,
                data_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
                data: b"hello\nworld".to_vec(),
            }]
        );

        // 3. Guest grabs clipboard -> primary receives TAG_CLIPBOARD_GRAB (observer gets nothing).
        let g_grab = guest_codec.encode(
            VDP_CLIENT_PORT,
            &VdagentMessage::ClipboardGrab {
                selection: 0,
                types: vec![VD_AGENT_CLIPBOARD_IMAGE_PNG],
            },
        );
        vd_guest.write_all(&g_grab)?;
        st.read_vdagent_input();
        st.flush_all_streamers();

        let s1_msgs = drain_available(&s1_client)?;
        assert_eq!(s1_msgs.len(), 1);
        assert_eq!(s1_msgs[0].0, protocol::TAG_CLIPBOARD_GRAB);
        assert_eq!(protocol::decode_u64(&s1_msgs[0].2[0..8]), 10);
        assert_eq!(s1_msgs[0].2[8], ClipboardFormat::ImagePng.bit());
        assert!(drain_available(&s2_client)?.is_empty());

        // 4. Observer takes control -> old primary gets grab(0), new primary gets grab(PNG) and fetches PNG!
        protocol::send_msg_blocking(s2_client.as_fd(), protocol::encode_seat_take_control(20))?;
        st.read_all_streamer_input();
        st.flush_all_streamers();

        let s1_after = drain_available(&s1_client)?;
        assert!(
            s1_after
                .iter()
                .any(|(t, _, p, _)| *t == protocol::TAG_CLIPBOARD_GRAB && p[8] == 0)
        );
        let s2_after = drain_available(&s2_client)?;
        assert!(s2_after.iter().any(|(t, _, p, _)| {
            *t == protocol::TAG_CLIPBOARD_GRAB
                && protocol::decode_u64(&p[0..8]) == 20
                && p[8] == ClipboardFormat::ImagePng.bit()
        }));

        protocol::send_msg_blocking(
            s2_client.as_fd(),
            protocol::encode_viewer_clipboard_request(20, 99, ClipboardFormat::ImagePng),
        )?;
        st.read_all_streamer_input();
        let n = vd_guest.read(&mut raw)?;
        assert_eq!(
            guest_codec.feed(&raw[..n]).unwrap(),
            vec![VdagentMessage::ClipboardRequest {
                selection: 0,
                data_type: VD_AGENT_CLIPBOARD_IMAGE_PNG,
            }]
        );

        let png_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let g_data = guest_codec.encode(
            VDP_CLIENT_PORT,
            &VdagentMessage::ClipboardData {
                selection: 0,
                data_type: VD_AGENT_CLIPBOARD_IMAGE_PNG,
                data: png_bytes.clone(),
            },
        );
        vd_guest.write_all(&g_data)?;
        st.read_vdagent_input();
        st.flush_all_streamers();

        let s2_data = drain_available(&s2_client)?;
        assert_eq!(s2_data.len(), 1);
        assert_eq!(s2_data[0].0, protocol::TAG_CLIPBOARD_DATA);
        assert_eq!(protocol::decode_u64(&s2_data[0].2[0..8]), 20);
        assert_eq!(protocol::decode_u32(&s2_data[0].2[8..12]), 99);
        assert_eq!(s2_data[0].2[12], ClipboardFormat::ImagePng as u8);
        assert_eq!(&s2_data[0].2[13..], png_bytes.as_slice());

        let _ = (c1, c2);
        Ok(())
    }

    #[test]
    fn clear_held_inputs_resets_tracked_inputs_without_disconnecting_streamers() -> io::Result<()> {
        let mut st = BridgeState::new();
        st.core.set_initial_display_config((1920, 1080, 192, 120));
        let (s_tx, s_rx) = UnixStream::pair()?;
        let conn_id = st.connect_viewer(s_tx)?;
        let _ = drain_available(&s_rx)?;

        protocol::send_msg_blocking(
            s_rx.as_fd(),
            protocol::encode_seat_join(10, SeatProtocol::Apple),
        )?;
        st.read_all_streamer_input();
        st.flush_all_streamers();
        let _ = drain_available(&s_rx)?;

        let (kb_tx, _kb_rx) = UnixStream::pair()?;
        let (tab_tx, _tab_rx) = UnixStream::pair()?;
        let (mouse_tx, _mouse_rx) = UnixStream::pair()?;
        let (gp_tx, _gp_rx) = UnixStream::pair()?;
        let (touch_tx, _touch_rx) = UnixStream::pair()?;
        st.keyboard_stream = Some(VirtioStream::new(kb_tx));
        st.tablet_stream = Some(VirtioStream::new(tab_tx));
        st.mouse_stream = Some(VirtioStream::new(mouse_tx));
        st.gamepad_stream = Some(VirtioStream::new(gp_tx));
        st.touch_stream = Some(VirtioStream::new(touch_tx));

        st.forward_input(
            conn_id,
            InputDevice::Keyboard,
            &encode_report(&[VirtioInputEvent::key(30, true)]),
        );
        st.forward_input(
            conn_id,
            InputDevice::Tablet,
            &encode_report(&[VirtioInputEvent::key(0x110, true)]),
        );
        st.forward_input(
            conn_id,
            InputDevice::Mouse,
            &encode_report(&[VirtioInputEvent::key(0x111, true)]),
        );
        st.forward_input(
            conn_id,
            InputDevice::Gamepad,
            &encode_report(&[VirtioInputEvent::key(0x130, true)]),
        );
        st.forward_input(
            conn_id,
            InputDevice::Touch,
            &encode_report(&[
                VirtioInputEvent::abs(vvv_bridge_proto::input::ABS_MT_SLOT, 2),
                VirtioInputEvent::abs(vvv_bridge_proto::input::ABS_MT_TRACKING_ID, 7),
                VirtioInputEvent::key(vvv_bridge_proto::input::BTN_TOUCH, true),
            ]),
        );
        assert!(st.core.streamers[&conn_id].has_held_inputs());

        st.core.clear_held_inputs();

        assert!(!st.core.streamers[&conn_id].has_held_inputs());
        assert!(st.core.is_connected(conn_id));

        // Verify display config and seat membership remain preserved for new observers too.
        let (s2_tx, s2_rx) = UnixStream::pair()?;
        st.connect_viewer(s2_tx)?;
        let s2_msgs = drain_available(&s2_rx)?;
        assert_eq!(s2_msgs[0].0, protocol::TAG_DISPLAY_CONFIG);
        assert_eq!(protocol::decode_u32(&s2_msgs[0].2[0..4]), 1920);
        assert_eq!(protocol::decode_u32(&s2_msgs[0].2[4..8]), 1080);
        assert_eq!(s2_msgs[1].0, protocol::TAG_SEAT_STATE);

        // Subsequent disconnect emits no stale release packets for cleared inputs.
        assert!(st.core.disconnect_streamer(conn_id, 100).is_empty());
        Ok(())
    }
}
