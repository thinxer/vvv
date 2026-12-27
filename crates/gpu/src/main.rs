//! Standalone `vhost-user-gpu` + Venus daemon exporting scanouts to `vvv-bridge` over `scanout.sock`.
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{self, AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType};
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    error::Error,
    fs,
    io::{self, Read, Write},
    os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use venus_renderer::VramBudget;
use vhost_gpu::{DisplaySink, DmabufInfo, VenusBackend, VhostGpuServer};
use vvv_bridge_proto::{
    Dmabuf,
    gmem::{self, Backend as GraphicsBackend, Snapshot},
    protocol::{self, DecodeFrame, OutMsg, StreamerCommand},
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

const USAGE: &str = "usage: vvv-gpu SESSION_DIR [--shm] [--persistent] [--vram-mib N] [--ready-fd FD] [--no-scanout]";
const MAX_CONTROL_QUEUE: usize = 4096;
const MAX_READ_BUF: usize = 64 * 1024;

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
        env::var("VVV_TRACE_STALL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    })
}

enum PendingCursor {
    Dmabuf {
        id: u64,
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
    Hide,
}

struct ScanoutConn {
    stream: UnixStream,
    read_buf: Vec<u8>,
    out_queue: VecDeque<OutMsg>,
    pending_presents: BTreeMap<u32, (u64, u64)>,
    pending_shm: BTreeMap<u32, (u32, u32, u64, Vec<u8>)>,
    pending_cursor: Option<PendingCursor>,
    leases: vvv_bridge_proto::shm::LeasePool,
    waiting_for_lease: bool,
    follow_viewer: bool,
    pending_hdr: Option<bool>,
}

impl ScanoutConn {
    fn new(stream: UnixStream, display_config: (u32, u32, u32, u32)) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let mut conn = Self {
            stream,
            read_buf: Vec::with_capacity(256),
            out_queue: VecDeque::new(),
            pending_presents: BTreeMap::new(),
            pending_shm: BTreeMap::new(),
            pending_cursor: None,
            leases: Default::default(),
            waiting_for_lease: false,
            follow_viewer: false,
            pending_hdr: None,
        };
        let (w, h, dpi, hz) = display_config;
        conn.out_queue
            .push_back(protocol::encode_display_config(w, h, dpi, hz));
        let _ = conn.flush();
        Ok(conn)
    }

    fn has_pending_output(&self) -> bool {
        !self.out_queue.is_empty()
            || !self.pending_presents.is_empty()
            || (!self.waiting_for_lease && !self.pending_shm.is_empty())
            || self.pending_cursor.is_some()
    }

    // Only payloads still owned by the renderer. Imported scanouts
    // refer to existing backing and are never added to this sum.
    fn retained_pixels(&self) -> u64 {
        let frames = self
            .pending_shm
            .values()
            .map(|(_, _, _, v)| v.capacity() as u64)
            .sum::<u64>();
        let cursor = match &self.pending_cursor {
            Some(PendingCursor::Shm { pixels, .. }) => pixels.capacity() as u64,
            _ => 0,
        };
        // Only the front message can be a partially written pixel payload.
        let queued = self
            .out_queue
            .front()
            .filter(|m| m.bytes.first() == Some(&protocol::TAG_CURSOR_SHM))
            .map_or(0, |m| m.bytes.capacity() as u64);
        frames + cursor + queued + self.leases.allocated_bytes() as u64
    }

    fn pop_next_msg(&mut self) -> Option<OutMsg> {
        if let Some(front) = self.out_queue.pop_front() {
            return Some(front);
        }
        if let Some(&scanout_id) = self.pending_presents.keys().next() {
            let (buf_id, ts) = self.pending_presents.remove(&scanout_id).unwrap();
            return Some(protocol::encode_present(scanout_id, buf_id, ts));
        }
        self.waiting_for_lease = false;
        if let Some((&id, (w, h, ts, pixels))) = self.pending_shm.first_key_value() {
            match self.leases.publish(pixels) {
                Ok(Some(fd)) => {
                    let msg = protocol::leased_frame(id, *w, *h, *ts, fd);
                    self.pending_shm.remove(&id);
                    return Some(msg);
                }
                Ok(None) => self.waiting_for_lease = true,
                Err(e) => {
                    eprintln!("vvv-gpu: cannot lease scanout: {e}");
                    self.pending_shm.remove(&id);
                }
            }
        }
        match self.pending_cursor.take()? {
            PendingCursor::Dmabuf {
                id,
                x,
                y,
                hot_x,
                hot_y,
            } => Some(protocol::encode_cursor_dmabuf(id, x, y, hot_x, hot_y)),
            PendingCursor::Shm {
                width,
                height,
                x,
                y,
                hot_x,
                hot_y,
                pixels,
            } => Some(protocol::encode_cursor_shm(
                width, height, x, y, hot_x, hot_y, &pixels,
            )),
            PendingCursor::Hide => Some(protocol::encode_cursor_hide()),
        }
    }

    fn flush(&mut self) -> bool {
        while let Some(mut msg) = self.pop_next_msg() {
            match protocol::send_msg_nonblocking(self.stream.as_fd(), &mut msg) {
                Ok(true) => {}
                Ok(false) => {
                    self.out_queue.push_front(msg);
                    return true;
                }
                Err(_) => return false,
            }
        }
        true
    }

    fn enqueue_control(&mut self, msg: OutMsg) -> bool {
        if self.out_queue.len() >= MAX_CONTROL_QUEUE {
            return false;
        }
        self.out_queue.push_back(msg);
        self.flush()
    }

    fn read_commands(&mut self) -> Result<Vec<(u32, u32, u32, u32)>, ()> {
        let mut scratch = [0u8; 4096];
        loop {
            match self.stream.read(&mut scratch) {
                Ok(0) => return Err(()),
                Ok(n) => {
                    if self.read_buf.len() + n > MAX_READ_BUF {
                        return Err(());
                    }
                    self.read_buf.extend_from_slice(&scratch[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(()),
            }
        }
        let mut resizes = Vec::new();
        let mut consumed_total = 0usize;
        loop {
            let input = &self.read_buf[consumed_total..];
            if let Some(header) = input.first_chunk::<{ protocol::HEADER_LEN }>()
                && header[0] == protocol::TAG_SCANOUT_FORMAT
            {
                let Ok((_, flags, 0)) = protocol::decode_header(header) else {
                    return Err(());
                };
                let Some((_, hdr)) = protocol::decode_scanout_request(flags) else {
                    return Err(());
                };
                // A pending negotiation or disconnect preserves the last range.
                if self.follow_viewer && hdr.is_some() {
                    self.pending_hdr = hdr;
                }
                consumed_total += protocol::HEADER_LEN;
                continue;
            }
            match protocol::decode_streamer_command(input) {
                DecodeFrame::Incomplete => break,
                DecodeFrame::Complete { value, consumed } => {
                    consumed_total += consumed;
                    if let StreamerCommand::Resize {
                        width,
                        height,
                        dpi,
                        refresh_hz,
                    } = value
                    {
                        resizes.push((width, height, dpi, refresh_hz));
                    }
                }
                DecodeFrame::Invalid(_) => return Err(()),
            }
        }
        if consumed_total > 0 {
            self.read_buf.drain(..consumed_total);
        }
        Ok(resizes)
    }
}

struct ScanoutSink {
    path: Option<PathBuf>,
    conn: Option<ScanoutConn>,
    live_dmabufs: BTreeMap<u64, (Dmabuf, OwnedFd)>,
}

impl ScanoutSink {
    fn new(path: Option<PathBuf>, initial_config: (u32, u32, u32, u32)) -> io::Result<Self> {
        let mut sink = Self {
            path,
            conn: None,
            live_dmabufs: BTreeMap::new(),
        };
        if let Some(scanout_path) = sink.path.clone() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match UnixStream::connect(&scanout_path) {
                    Ok(stream) => {
                        sink.conn = Some(ScanoutConn::new(stream, initial_config)?);
                        break;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                        ) && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("connecting to {}: {e}", scanout_path.display()),
                        ));
                    }
                }
            }
        }
        Ok(sink)
    }

    fn ensure_connected(&mut self, display_config: (u32, u32, u32, u32)) {
        if self.conn.is_some() {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        let Ok(stream) = UnixStream::connect(path) else {
            return;
        };
        let Ok(mut conn) = ScanoutConn::new(stream, display_config) else {
            return;
        };
        // Replay active DMA-BUF imports if `vvv-bridge` restarted while the guest kept running.
        for (&id, (dmabuf, fd)) in &self.live_dmabufs {
            let Ok(dup) = fd.try_clone() else {
                return;
            };
            if !conn.enqueue_control(protocol::encode_import_dmabuf_with_fd(id, dmabuf, dup)) {
                return;
            }
        }
        self.conn = Some(conn);
    }

    fn cycle_on_guest_disconnect(&mut self, display_config: (u32, u32, u32, u32)) {
        self.live_dmabufs.clear();
        if let Some(mut old) = self.conn.take() {
            let _ = old.flush();
            drop(old);
        }
        self.ensure_connected(display_config);
    }

    fn set_display_config(&mut self, w: u32, h: u32, dpi: u32, hz: u32) {
        if let Some(conn) = &mut self.conn {
            let mut msg = protocol::encode_display_config(w, h, dpi, hz);
            if conn.follow_viewer {
                msg.bytes[1] |= protocol::DISPLAY_FLAG_EDR;
            }
            if !conn.enqueue_control(msg) {
                self.conn = None;
            }
        }
    }

    fn poll_fd<'a>(&'a self, fds: &mut Vec<PollFd<'a>>) -> Option<usize> {
        let conn = self.conn.as_ref()?;
        let idx = fds.len();
        let mut flags = PollFlags::IN;
        if conn.has_pending_output() {
            flags |= PollFlags::OUT;
        }
        fds.push(PollFd::new(&conn.stream, flags));
        Some(idx)
    }

    fn handle_io(&mut self, readable: bool, writable: bool) -> Vec<(u32, u32, u32, u32)> {
        let mut resizes = Vec::new();
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            if readable {
                match conn.read_commands() {
                    Ok(cmds) => resizes = cmds,
                    Err(()) => drop_conn = true,
                }
            }
            if !drop_conn
                && (writable || conn.has_pending_output() || conn.waiting_for_lease)
                && !conn.flush()
            {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
        resizes
    }
}

impl DisplaySink for ScanoutSink {
    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_presents.remove(&display);
            conn.pending_shm
                .insert(display, (width, height, monotonic_ns(), pixels));
            if !conn.flush() {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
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
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_cursor = Some(if width == 0 || height == 0 || pixels.is_empty() {
                PendingCursor::Hide
            } else {
                PendingCursor::Shm {
                    width,
                    height,
                    x,
                    y,
                    hot_x,
                    hot_y,
                    pixels: pixels.to_vec(),
                }
            });
            if !conn.flush() {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
    }

    fn import_dmabuf(
        &mut self,
        id: u64,
        dmabuf: &DmabufInfo,
        fd: BorrowedFd<'_>,
    ) -> io::Result<()> {
        let info = *dmabuf;
        let owned = fd.try_clone_to_owned()?;
        let copy_for_wire = owned.try_clone()?;
        self.live_dmabufs.insert(id, (info, owned));
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn
            && !conn.enqueue_control(protocol::encode_import_dmabuf_with_fd(
                id,
                &info,
                copy_for_wire,
            ))
        {
            drop_conn = true;
        }
        if drop_conn {
            self.conn = None;
        }
        Ok(())
    }

    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown dmabuf id {id}"),
            ));
        }
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_shm.remove(&display);
            conn.pending_presents.insert(display, (id, monotonic_ns()));
            if !conn.flush() {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
        Ok(())
    }

    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()> {
        if !self.live_dmabufs.contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown cursor dmabuf id {id}"),
            ));
        }
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_cursor = Some(PendingCursor::Dmabuf {
                id,
                x,
                y,
                hot_x,
                hot_y,
            });
            if !conn.flush() {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
        Ok(())
    }

    fn destroy_dmabuf(&mut self, id: u64) {
        if self.live_dmabufs.remove(&id).is_none() {
            return;
        }
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_presents.retain(|_, (buf_id, _)| *buf_id != id);
            if matches!(conn.pending_cursor, Some(PendingCursor::Dmabuf { id: cid, .. }) if cid == id)
            {
                conn.pending_cursor = None;
            }
            if !conn.enqueue_control(protocol::encode_destroy_dmabuf(id)) {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
    }

    fn scanout_removed(&mut self, display: u32) {
        let mut drop_conn = false;
        if let Some(conn) = &mut self.conn {
            conn.pending_presents.remove(&display);
            conn.pending_shm.remove(&display);
            if !conn.enqueue_control(protocol::encode_scanout_removed(display)) {
                drop_conn = true;
            }
        }
        if drop_conn {
            self.conn = None;
        }
    }
}

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A connection receives a single JSON packet [used_bytes, limit_bytes].
/// Keep the writable budget mapping private to the renderer and its workers.
struct VramStats {
    listener: OwnedFd,
    budget: Arc<VramBudget>,
    _cleanup: SocketCleanup,
}

impl VramStats {
    fn bind(dir: &Path, budget: Arc<VramBudget>) -> io::Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        let path = dir.join("vram.sock");
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            fs::remove_file(&path)?;
        }
        let listener = net::socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        net::bind(&listener, &SocketAddrUnix::new(&path)?)?;
        let cleanup = SocketCleanup(path);
        net::listen(&listener, 8)?;
        Ok(Self {
            listener,
            budget,
            _cleanup: cleanup,
        })
    }

    fn reply(&self) {
        let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
        if let Ok(client) = net::accept_with(&self.listener, flags) {
            let stats = format!(
                "[{},{}]",
                self.budget.total_used(),
                self.budget.limit_bytes()
            );
            let _ = net::send(client, stats.as_bytes(), SendFlags::NOSIGNAL);
        }
    }
}

struct Renderer {
    backend: Box<dyn VenusBackend + Send>,
    budget: Option<Arc<VramBudget>>,
}

fn open_venus_backend(vram_limit_bytes: Option<u64>) -> Result<Renderer, Box<dyn Error>> {
    let in_process = match env::var("VVV_VENUS_BACKEND").as_deref() {
        Ok("virgl") => return Ok(Renderer {
            backend: Box::new(vhost_gpu::VirglVenusBackend::new()?),
            budget: None,
        }),
        Ok("rust-inproc") => true,
        Ok("rust" | "rust-mp") | Err(env::VarError::NotPresent) => false,
        Ok(val) => return Err(format!(
            "unsupported VVV_VENUS_BACKEND={val:?} (expected \"rust\", \"rust-mp\", \"rust-inproc\", or \"virgl\")"
        ).into()),
        Err(err) => return Err(format!("invalid VVV_VENUS_BACKEND: {err}").into()),
    };
    let budget = VramBudget::create(vram_limit_bytes.unwrap_or(0))
        .map_err(|rc| format!("VRAM accounting init failed: {rc}"))?;
    let backend: Box<dyn VenusBackend + Send> = if in_process {
        Box::new(
            venus_renderer::RustVenusBackend::with_vram_budget(Some(budget.clone()))
                .map_err(|rc| format!("RustVenusBackend init failed: {rc}"))?,
        )
    } else {
        Box::new(
            venus_renderer::ProcessVenusBackend::with_vram_budget(Some(budget.clone()))
                .map_err(|rc| format!("ProcessVenusBackend init failed: {rc}"))?,
        )
    };
    Ok(Renderer {
        backend,
        budget: Some(budget),
    })
}

fn run_daemon(
    session_dir: &Path,
    shm: bool,
    persistent: bool,
    vram_mib: Option<u32>,
    mut ready_fd: Option<OwnedFd>,
    no_scanout: bool,
    stop: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let abs = std::path::absolute(session_dir)?;
    let dir = if abs.as_os_str().len() > 70 {
        session_dir.to_path_buf()
    } else {
        abs
    };
    let gpu_path = dir.join("gpu.sock");
    let scanout_path = (!no_scanout).then(|| dir.join("scanout.sock"));
    let vram_limit_bytes = vram_mib.map(|m| u64::from(m) * 1024 * 1024);
    let Renderer { backend, budget } = open_venus_backend(vram_limit_bytes)?;
    let stats = budget.as_ref().and_then(|budget| {
        VramStats::bind(&dir, budget.clone())
            .inspect_err(|err| eprintln!("vvv-gpu: VRAM stats unavailable: {err}"))
            .ok()
    });
    let graphics = budget.as_ref().and_then(|budget| {
        gmem::Listener::bind(&dir)
            .inspect_err(|err| eprintln!("vvv-gpu: graphics stats unavailable: {err}"))
            .ok()
            .map(|listener| (listener, budget))
    });
    let mut vhost_gpu = VhostGpuServer::bind_with_backend(gpu_path.clone(), backend, shm)?;
    if !shm && !no_scanout {
        match env::var("VVV_LINUX_HDR").as_deref() {
            Ok("1") => vhost_gpu.offer_color_scanout(true),
            Ok("manual") => vhost_gpu.offer_color_scanout(false),
            _ => {}
        }
    }
    let _cleanup = SocketCleanup(gpu_path);

    let mut sink = ScanoutSink::new(scanout_path, vhost_gpu.display_config())?;

    if let Some(fd) = ready_fd.take() {
        let mut file = fs::File::from(fd);
        let _ = file.write_all(b"1\n");
    }

    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 250_000_000,
    };
    let stall_thresh = stall_threshold_ms();

    while !stop.load(Ordering::Acquire) && (persistent || !vhost_gpu.guest_exited()) {
        sink.ensure_connected(vhost_gpu.display_config());

        let (scanout_readable, scanout_writable) = {
            let mut fds = Vec::with_capacity(8);
            vhost_gpu.push_poll_fds(&mut fds);
            let scanout_idx = sink.poll_fd(&mut fds);
            let legacy_idx = fds.len();
            if let Some(stats) = &stats {
                fds.push(PollFd::new(&stats.listener, PollFlags::IN));
            }
            let memory_idx = fds.len();
            if let Some((listener, _)) = &graphics {
                fds.push(PollFd::new(&listener.fd, PollFlags::IN));
            }
            // Flock releases have no pollable fd. Retry the last pending frame
            // even when the guest stops presenting, without spinning on POLLOUT.
            let retry = Timespec {
                tv_sec: 0,
                tv_nsec: 4_000_000,
            };
            let wait = if sink.conn.as_ref().is_some_and(|c| c.waiting_for_lease) {
                &retry
            } else {
                &timeout
            };
            if let Err(err) = poll(&mut fds, Some(wait)) {
                if err == rustix::io::Errno::INTR {
                    continue;
                }
                return Err(err.into());
            }
            if let Some(stats) = &stats
                && fds[legacy_idx].revents().contains(PollFlags::IN)
            {
                stats.reply();
            }
            if let Some((listener, budget)) = &graphics
                && fds[memory_idx].revents().contains(PollFlags::IN)
            {
                let host = budget.host_gpu_bytes()
                    + vhost_gpu.pixel_bytes()
                    + sink.conn.as_ref().map_or(0, ScanoutConn::retained_pixels);
                listener.reply(Snapshot {
                    backend: GraphicsBackend::Venus,
                    vram: Some((budget.total_used(), budget.limit_bytes())),
                    host_gpu: Some(host),
                });
            }
            match scanout_idx.and_then(|idx| fds.get(idx)) {
                Some(pfd) => {
                    let rev = pfd.revents();
                    (
                        rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR),
                        rev.contains(PollFlags::OUT),
                    )
                }
                None => (false, false),
            }
        };

        for (w, h, dpi, refresh_hz) in sink.handle_io(scanout_readable, scanout_writable) {
            if let Err(err) = vhost_gpu.resize(w, h, dpi, refresh_hz) {
                eprintln!("vvv-gpu: display resize to {w}x{h}@{dpi}/{refresh_hz}Hz failed: {err}");
            } else {
                sink.set_display_config(w, h, dpi, refresh_hz);
            }
        }

        let gpu_t0 = (stall_thresh > 0).then(Instant::now);
        if let Some(hdr) = sink.conn.as_mut().and_then(|c| c.pending_hdr.take()) {
            vhost_gpu.set_viewer_hdr(hdr)?;
        }
        vhost_gpu.poll_once(&mut sink)?;
        if let Some(conn) = &mut sink.conn
            && conn.follow_viewer != vhost_gpu.follows_viewer()
        {
            conn.follow_viewer = vhost_gpu.follows_viewer();
            let (w, h, dpi, hz) = vhost_gpu.display_config();
            sink.set_display_config(w, h, dpi, hz);
        }
        if vhost_gpu.take_guest_disconnected() && (persistent || !vhost_gpu.guest_exited()) {
            sink.cycle_on_guest_disconnect(vhost_gpu.display_config());
        }
        if let Some(t0) = gpu_t0 {
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            if ms >= stall_thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] vvv-gpu vhost_gpu.poll_once elapsed={:.1}ms",
                    monotonic_ns() as f64 / 1e9,
                    ms,
                );
            }
        }
    }

    if let Some(mut conn) = sink.conn.take() {
        let _ = conn.flush();
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--venus-worker")) {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        venus_renderer::run_worker_from_inherited_fds(
            venus_renderer::WORKER_CTRL_FD,
            venus_renderer::WORKER_FENCE_FD,
        )?;
        return Ok(());
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let prev_int = libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
        if prev_int == libc::SIG_IGN {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
    }
    let mut session_dir: Option<PathBuf> = None;
    let mut shm = false;
    let mut persistent = false;
    let mut no_scanout = false;
    let mut vram_mib: Option<u32> = None;
    let mut ready_fd: Option<OwnedFd> = None;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--shm" {
            shm = true;
        } else if arg == "--persistent" {
            persistent = true;
        } else if arg == "--no-scanout" {
            no_scanout = true;
        } else if arg == "--vram-mib" {
            let val_str = args.next().ok_or(USAGE)?;
            let mib: u32 = val_str.to_str().ok_or(USAGE)?.parse().map_err(|_| USAGE)?;
            vram_mib = (mib > 0).then_some(mib);
        } else if arg == "--ready-fd" {
            let raw_str = args.next().ok_or(USAGE)?;
            let raw: RawFd = raw_str.to_str().ok_or(USAGE)?.parse().map_err(|_| USAGE)?;
            if raw < 3 || unsafe { libc::fcntl(raw, libc::F_GETFD) } < 0 {
                return Err(format!("invalid --ready-fd {raw}").into());
            }
            unsafe {
                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            ready_fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        } else if session_dir.is_none() {
            session_dir = Some(PathBuf::from(arg));
        } else {
            return Err(USAGE.into());
        }
    }
    let session_dir = session_dir.ok_or(USAGE)?;
    run_daemon(
        &session_dir,
        shm,
        persistent,
        vram_mib,
        ready_fd,
        no_scanout,
        &STOP,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn vram_socket_reports_the_cap_and_closes_with_the_backend() -> io::Result<()> {
        let dir = PathBuf::from(format!("target/vram-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("vram.sock");
        for limit in [0, 1 << 32] {
            let stats = VramStats::bind(&dir, VramBudget::create(limit).unwrap())?;
            let client = net::socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)?;
            net::connect(&client, &SocketAddrUnix::new(&path)?)?;
            stats.reply();
            let mut buf = [0; 64];
            let (_, n) = net::recv(client, &mut buf[..], net::RecvFlags::DONTWAIT)?;
            assert_eq!(&buf[..n], format!("[0,{limit}]").as_bytes());
            drop(stats);
            assert!(!path.exists());
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    fn temp_fd(contents: &[u8]) -> io::Result<OwnedFd> {
        let raw = unsafe { libc::memfd_create(c"vvv-gpu-test".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { fs::File::from_raw_fd(raw) };
        file.write_all(contents)?;
        Ok(file.into())
    }

    type DecodedFrame = (u8, u8, Vec<u8>, Option<OwnedFd>);

    fn drain_frames(rx: &UnixStream) -> io::Result<Vec<DecodedFrame>> {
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
            match protocol::read_frame(rx.as_fd())? {
                Some(item) => out.push(item),
                None => break,
            }
        }
        Ok(out)
    }

    #[test]
    fn retry_only_latest_idle_frame_when_a_scanout_lease_returns() -> io::Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        let mut sink = ScanoutSink {
            path: None,
            conn: Some(ScanoutConn::new(tx, (2, 1, 96, 60))?),
            live_dmabufs: BTreeMap::new(),
        };
        drain_frames(&rx)?;
        for color in 1..=6 {
            sink.frame_shm(0, 2, 1, vec![color; 8]);
        }
        let mut held = drain_frames(&rx)?;
        assert_eq!(held.len(), 4);
        let conn = sink.conn.as_ref().unwrap();
        assert!(conn.waiting_for_lease && !conn.has_pending_output());
        assert_eq!(conn.retained_pixels(), 4 * 8 + 8);
        held.pop();
        sink.handle_io(false, false);
        assert_eq!(sink.conn.as_ref().unwrap().retained_pixels(), 4 * 8);
        let mut latest = drain_frames(&rx)?;
        assert_eq!(latest.len(), 1);
        let (tag, _, header, lease) = latest.pop().unwrap();
        assert_eq!((tag, header.len()), (protocol::TAG_SHM_FRAME, 20));
        // SAFETY: the producer retains the pool and this FD holds the read lock.
        let pixels = unsafe {
            vvv_bridge_proto::shm::Mapping::with_format(
                lease.unwrap(),
                2,
                1,
                vvv_bridge_proto::shm::Format::Bgra,
            )?
        };
        assert_eq!(pixels.as_ref(), &[6; 8]);
        assert!(!sink.conn.as_ref().unwrap().waiting_for_lease);
        Ok(())
    }

    #[test]
    fn viewer_range_requires_negotiation_and_survives_disconnect() -> io::Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        let mut conn = ScanoutConn::new(tx, (1280, 720, 96, 60))?;
        let send = |hdr| {
            protocol::send_msg_blocking(
                rx.as_fd(),
                protocol::request_scanout(vvv_bridge_proto::shm::Format::Bgra, hdr),
            )
        };
        send(Some(true))?;
        assert_eq!(conn.read_commands(), Ok(vec![]));
        assert_eq!(conn.pending_hdr, None);
        conn.follow_viewer = true;
        send(Some(true))?;
        send(None)?;
        protocol::send_msg_blocking(rx.as_fd(), protocol::encode_resize(1920, 1080, 96, 60))?;
        assert_eq!(conn.read_commands(), Ok(vec![(1920, 1080, 96, 60)]));
        assert_eq!(conn.pending_hdr.take(), Some(true));
        send(Some(false))?;
        assert_eq!(conn.read_commands(), Ok(vec![]));
        assert_eq!(conn.pending_hdr.take(), Some(false));
        Ok(())
    }

    #[test]
    fn scanout_sink_flushes_immediately_coalesces_under_backpressure_and_reads_resize()
    -> io::Result<()> {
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

        let mut sink = ScanoutSink {
            path: None,
            conn: Some(ScanoutConn::new(tx, (1920, 1080, 96, 60))?),
            live_dmabufs: BTreeMap::new(),
        };

        let initial = drain_frames(&rx)?;
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].0, protocol::TAG_DISPLAY_CONFIG);

        let info = DmabufInfo {
            width: 640,
            height: 480,
            fourcc: u32::from_le_bytes(*b"AB24"),
            stride: 2560,
            offset: 0,
            modifier: 0,
            color: Default::default(),
            opaque_size: None,
        };
        let fd1 = temp_fd(b"one")?;
        let fd2 = temp_fd(b"two")?;
        sink.import_dmabuf(1, &info, fd1.as_fd())?;
        sink.import_dmabuf(2, &info, fd2.as_fd())?;
        sink.frame_dmabuf(0, 1)?;

        let immediate = drain_frames(&rx)?;
        let tags: Vec<u8> = immediate.iter().map(|m| m.0).collect();
        assert_eq!(
            tags,
            vec![
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_IMPORT_DMABUF,
                protocol::TAG_PRESENT,
            ]
        );

        // Exhaust the lease pool, then coalesce newer presents.
        for _ in 0..64 {
            sink.frame_shm(0, 16, 16, vec![0x33; 16 * 16 * 4]);
            if !sink.conn.as_ref().unwrap().out_queue.is_empty() {
                break;
            }
        }
        sink.frame_dmabuf(0, 1)?;
        sink.frame_dmabuf(0, 2)?;
        sink.frame_dmabuf(0, 1)?;
        sink.destroy_dmabuf(1);

        let mut all = Vec::new();
        for _ in 0..32 {
            let _ = sink.handle_io(false, true);
            all.extend(drain_frames(&rx)?);
            if !sink.conn.as_ref().unwrap().has_pending_output() {
                break;
            }
        }
        // Buffer 1 was destroyed while queued, so no TAG_PRESENT for buf 1 may appear afterTAG_DESTROY_DMABUF.
        let destroy_pos = all
            .iter()
            .position(|m| m.0 == protocol::TAG_DESTROY_DMABUF)
            .unwrap();
        for msg in &all[destroy_pos + 1..] {
            if msg.0 == protocol::TAG_PRESENT {
                assert_ne!(protocol::decode_u64(&msg.2[4..12]), 1);
            }
        }

        // Send reverse Resize from bridge -> gpu.
        protocol::send_msg_blocking(rx.as_fd(), protocol::encode_resize(2560, 1440, 144, 120))?;
        let resizes = sink.handle_io(true, false);
        assert_eq!(resizes, vec![(2560, 1440, 144, 120)]);
        Ok(())
    }
}
