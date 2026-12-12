//! Native XDG Desktop Portal (`RemoteDesktop` + `Clipboard`) SPICE `vdagent` daemon for GNOME Wayland guests.
mod dbus;
mod portal;

use portal::{PortalEvent, PortalSession, default_token_path};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    fs::File,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use vvv_bridge_proto::{
    ClipboardFormat, MAX_CLIPBOARD_PAYLOAD,
    vdagent::{
        VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, VD_AGENT_CLIPBOARD_NONE,
        VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, VDP_CLIENT_PORT, VdagentCodec, VdagentMessage,
        default_linux_guest_caps,
    },
};

const DEFAULT_DEVICE_PATH: &str = "/dev/virtio-ports/com.redhat.spice.0";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CONCURRENT_TRANSFERS: usize = 16;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

fn set_nonblocking(raw_fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_virtio_port(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

struct ActivePipeRead {
    data_type: u32,
    file: File,
    buf: Vec<u8>,
    deadline: Instant,
}

struct PendingSelectionWriteCall {
    transfer_serial: u32,
    format: ClipboardFormat,
    deadline: Instant,
}

struct WaitingHostPaste {
    transfer_serial: u32,
    format: ClipboardFormat,
    file: File,
    deadline: Instant,
}

struct ActivePipeWrite {
    transfer_serial: u32,
    file: File,
    data: Vec<u8>,
    offset: usize,
    deadline: Instant,
}

struct BridgeEngine {
    codec: VdagentCodec,
    virtio_out: VecDeque<u8>,
    /// MIME strings most recently advertised by a native guest Wayland application.
    local_offered_mimes: Vec<String>,
    /// Formats most recently grabbed by the remote viewer via `vdagent`.
    remote_formats_mask: u8,
    /// `SelectionRead` D-Bus call serial -> `(vdagent data_type, deadline)`.
    pending_read_calls: BTreeMap<u32, (u32, Instant)>,
    active_reads: Vec<ActivePipeRead>,
    /// `SelectionWrite` D-Bus call serial -> pending transfer metadata.
    pending_write_calls: BTreeMap<u32, PendingSelectionWriteCall>,
    /// Ordered FIFO of paste requests waiting for `VdagentMessage::ClipboardData` from host.
    waiting_host_pastes: VecDeque<WaitingHostPaste>,
    active_writes: Vec<ActivePipeWrite>,
}

impl BridgeEngine {
    fn new() -> Self {
        Self {
            codec: VdagentCodec::new(default_linux_guest_caps()),
            virtio_out: VecDeque::new(),
            local_offered_mimes: Vec::new(),
            remote_formats_mask: 0,
            pending_read_calls: BTreeMap::new(),
            active_reads: Vec::new(),
            pending_write_calls: BTreeMap::new(),
            waiting_host_pastes: VecDeque::new(),
            active_writes: Vec::new(),
        }
    }

    fn on_virtio_attached(&mut self) {
        self.codec.reset();
        self.virtio_out.clear();
        let hello = self.codec.encode_announce(VDP_CLIENT_PORT, true);
        self.virtio_out.extend(&hello);
    }

    fn on_virtio_detached(&mut self, portal: &mut PortalSession) {
        self.codec.reset();
        self.virtio_out.clear();
        self.pending_read_calls.clear();
        self.active_reads.clear();
        for (_, w) in std::mem::take(&mut self.pending_write_calls) {
            let _ = portal.selection_write_done(w.transfer_serial, false);
        }
        while let Some(w) = self.waiting_host_pastes.pop_front() {
            drop(w.file);
            let _ = portal.selection_write_done(w.transfer_serial, false);
        }
        if self.remote_formats_mask != 0 {
            self.remote_formats_mask = 0;
            let _ = portal.set_selection(Vec::new());
        }
    }

    fn queue_vdagent(&mut self, msg: &VdagentMessage) {
        let bytes = self.codec.encode(VDP_CLIENT_PORT, msg);
        if self.virtio_out.len() + bytes.len() <= MAX_CLIPBOARD_PAYLOAD + 1024 * 1024 {
            self.virtio_out.extend(&bytes);
        }
    }

    fn advertise_local_mimes_to_host(&mut self) {
        if !self.codec.negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND) {
            return;
        }
        let mut mask = 0u8;
        let mut types = Vec::new();
        for mime in &self.local_offered_mimes {
            if let Some(fmt) = ClipboardFormat::from_mime(mime)
                && (mask & fmt.bit()) == 0
            {
                mask |= fmt.bit();
                types.push(fmt.vdagent_type());
            }
        }
        if types.is_empty() {
            self.queue_vdagent(&VdagentMessage::ClipboardRelease {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            });
        } else {
            self.queue_vdagent(&VdagentMessage::ClipboardGrab {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                types,
            });
        }
    }

    fn pick_local_mime_for(&self, format: ClipboardFormat) -> &'static str {
        for offered in &self.local_offered_mimes {
            if ClipboardFormat::from_mime(offered) == Some(format) {
                for &cand in format.offered_mimes() {
                    if offered.eq_ignore_ascii_case(cand) {
                        return cand;
                    }
                }
            }
        }
        format.canonical_mime()
    }

    fn handle_portal_event(&mut self, portal: &mut PortalSession, event: PortalEvent) -> bool {
        let now = Instant::now();
        match event {
            PortalEvent::SessionClosed => return false,
            PortalEvent::SelectionOwnerChanged {
                session_is_owner,
                mime_types,
            } => {
                if session_is_owner {
                    // Ignore our own `SetSelection` calls to prevent clipboard echo loops.
                    return true;
                }
                self.remote_formats_mask = 0;
                self.local_offered_mimes = mime_types;
                self.advertise_local_mimes_to_host();
            }
            PortalEvent::SelectionTransfer { mime_type, serial } => {
                let Some(fmt) = ClipboardFormat::from_mime(&mime_type) else {
                    let _ = portal.selection_write_done(serial, false);
                    return true;
                };
                if (self.remote_formats_mask & fmt.bit()) == 0
                    || !self.codec.negotiated_cap(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
                    || self.pending_write_calls.len()
                        + self.waiting_host_pastes.len()
                        + self.active_writes.len()
                        >= MAX_CONCURRENT_TRANSFERS
                {
                    let _ = portal.selection_write_done(serial, false);
                    return true;
                }
                match portal.selection_write(serial) {
                    Ok(call_serial) => {
                        self.pending_write_calls.insert(
                            call_serial,
                            PendingSelectionWriteCall {
                                transfer_serial: serial,
                                format: fmt,
                                deadline: now + TRANSFER_TIMEOUT,
                            },
                        );
                    }
                    Err(_) => {
                        let _ = portal.selection_write_done(serial, false);
                    }
                }
            }
            PortalEvent::SelectionReadReply { call_serial, fd } => {
                let Some((data_type, _)) = self.pending_read_calls.remove(&call_serial) else {
                    return true;
                };
                let Some(fd) = fd else {
                    self.queue_vdagent(&VdagentMessage::ClipboardData {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                        data_type: VD_AGENT_CLIPBOARD_NONE,
                        data: Vec::new(),
                    });
                    return true;
                };
                if set_nonblocking(fd.as_raw_fd()).is_err() {
                    self.queue_vdagent(&VdagentMessage::ClipboardData {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                        data_type: VD_AGENT_CLIPBOARD_NONE,
                        data: Vec::new(),
                    });
                    return true;
                }
                self.active_reads.push(ActivePipeRead {
                    data_type,
                    file: File::from(fd),
                    buf: Vec::new(),
                    deadline: now + TRANSFER_TIMEOUT,
                });
            }
            PortalEvent::SelectionWriteReply { call_serial, fd } => {
                let Some(meta) = self.pending_write_calls.remove(&call_serial) else {
                    return true;
                };
                let Some(fd) = fd else {
                    let _ = portal.selection_write_done(meta.transfer_serial, false);
                    return true;
                };
                if set_nonblocking(fd.as_raw_fd()).is_err() {
                    drop(fd);
                    let _ = portal.selection_write_done(meta.transfer_serial, false);
                    return true;
                }
                self.waiting_host_pastes.push_back(WaitingHostPaste {
                    transfer_serial: meta.transfer_serial,
                    format: meta.format,
                    file: File::from(fd),
                    deadline: now + TRANSFER_TIMEOUT,
                });
                self.queue_vdagent(&VdagentMessage::ClipboardRequest {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type: meta.format.vdagent_type(),
                });
            }
        }
        true
    }

    fn handle_vdagent_bytes(
        &mut self,
        portal: &mut PortalSession,
        bytes: &[u8],
    ) -> Result<(), String> {
        let now = Instant::now();
        let messages = self.codec.feed(bytes)?;
        for msg in messages {
            match msg {
                VdagentMessage::AnnounceCapabilities { request, .. } => {
                    if request {
                        let reply = self.codec.encode_announce(VDP_CLIENT_PORT, false);
                        self.virtio_out.extend(&reply);
                    }
                    if !self.local_offered_mimes.is_empty() && self.remote_formats_mask == 0 {
                        self.advertise_local_mimes_to_host();
                    }
                }
                VdagentMessage::ClipboardGrab { selection, types } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    let mask = ClipboardFormat::mask_from_vdagent_types(&types);
                    self.remote_formats_mask = mask;
                    self.local_offered_mimes.clear();
                    let mut mimes = Vec::new();
                    for fmt in ClipboardFormat::formats_from_mask(mask) {
                        for &m in fmt.offered_mimes() {
                            if !mimes.iter().any(|existing: &String| existing == m) {
                                mimes.push(m.to_owned());
                            }
                        }
                    }
                    let _ = portal.set_selection(mimes);
                }
                VdagentMessage::ClipboardRelease { selection } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    if self.remote_formats_mask != 0 {
                        self.remote_formats_mask = 0;
                        let _ = portal.set_selection(Vec::new());
                    }
                    while let Some(w) = self.waiting_host_pastes.pop_front() {
                        drop(w.file);
                        let _ = portal.selection_write_done(w.transfer_serial, false);
                    }
                }
                VdagentMessage::ClipboardRequest {
                    selection,
                    data_type,
                } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        self.queue_vdagent(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    }
                    let Some(fmt) = ClipboardFormat::from_vdagent_type(data_type) else {
                        self.queue_vdagent(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    };
                    if self.pending_read_calls.len() + self.active_reads.len()
                        >= MAX_CONCURRENT_TRANSFERS
                    {
                        self.queue_vdagent(&VdagentMessage::ClipboardData {
                            selection,
                            data_type: VD_AGENT_CLIPBOARD_NONE,
                            data: Vec::new(),
                        });
                        continue;
                    }
                    let mime = self.pick_local_mime_for(fmt);
                    match portal.selection_read(mime) {
                        Ok(call_serial) => {
                            self.pending_read_calls
                                .insert(call_serial, (data_type, now + TRANSFER_TIMEOUT));
                        }
                        Err(_) => {
                            self.queue_vdagent(&VdagentMessage::ClipboardData {
                                selection,
                                data_type: VD_AGENT_CLIPBOARD_NONE,
                                data: Vec::new(),
                            });
                        }
                    }
                }
                VdagentMessage::ClipboardData {
                    selection,
                    data_type,
                    data,
                } => {
                    if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                        continue;
                    }
                    let pos = if data_type == VD_AGENT_CLIPBOARD_NONE {
                        (!self.waiting_host_pastes.is_empty()).then_some(0)
                    } else {
                        self.waiting_host_pastes
                            .iter()
                            .position(|w| w.format.vdagent_type() == data_type)
                    };
                    let Some(idx) = pos else {
                        continue;
                    };
                    let waiting = self.waiting_host_pastes.remove(idx).unwrap();
                    if data_type == VD_AGENT_CLIPBOARD_NONE || data.len() > MAX_CLIPBOARD_PAYLOAD {
                        drop(waiting.file);
                        let _ = portal.selection_write_done(waiting.transfer_serial, false);
                    } else if data.is_empty() {
                        drop(waiting.file);
                        let _ = portal.selection_write_done(waiting.transfer_serial, true);
                    } else {
                        self.active_writes.push(ActivePipeWrite {
                            transfer_serial: waiting.transfer_serial,
                            file: waiting.file,
                            data,
                            offset: 0,
                            deadline: now + TRANSFER_TIMEOUT,
                        });
                    }
                }
                VdagentMessage::ClientDisconnected => {
                    if self.remote_formats_mask != 0 {
                        self.remote_formats_mask = 0;
                        let _ = portal.set_selection(Vec::new());
                    }
                    while let Some(w) = self.waiting_host_pastes.pop_front() {
                        drop(w.file);
                        let _ = portal.selection_write_done(w.transfer_serial, false);
                    }
                }
                VdagentMessage::MaxClipboard { .. } | VdagentMessage::Unknown { .. } => {}
            }
        }
        Ok(())
    }

    fn step_pipes_and_timeouts(&mut self, portal: &mut PortalSession) {
        let now = Instant::now();

        // 1. Drain active `SelectionRead` pipes.
        let mut tmp = [0u8; 32768];
        let mut completed_reads = Vec::new();
        let mut i = 0;
        while i < self.active_reads.len() {
            let r = &mut self.active_reads[i];
            let mut finished = None;
            loop {
                match r.file.read(&mut tmp) {
                    Ok(0) => {
                        let payload = std::mem::take(&mut r.buf);
                        finished = Some(Some(payload));
                        break;
                    }
                    Ok(n) => {
                        if r.buf.len() + n > MAX_CLIPBOARD_PAYLOAD {
                            finished = Some(None);
                            break;
                        }
                        r.buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        finished = Some(None);
                        break;
                    }
                }
            }
            if finished.is_none() && now >= r.deadline {
                finished = Some(None);
            }
            if let Some(outcome) = finished {
                let done = self.active_reads.swap_remove(i);
                completed_reads.push((done.data_type, outcome));
            } else {
                i += 1;
            }
        }
        for (data_type, outcome) in completed_reads {
            match outcome {
                Some(data) => self.queue_vdagent(&VdagentMessage::ClipboardData {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type,
                    data,
                }),
                None => self.queue_vdagent(&VdagentMessage::ClipboardData {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                    data_type: VD_AGENT_CLIPBOARD_NONE,
                    data: Vec::new(),
                }),
            }
        }

        // 2. Pump active `SelectionWrite` pipes.
        let mut i = 0;
        while i < self.active_writes.len() {
            let w = &mut self.active_writes[i];
            let mut finished = None;
            while w.offset < w.data.len() {
                match w.file.write(&w.data[w.offset..]) {
                    Ok(0) => {
                        finished = Some(false);
                        break;
                    }
                    Ok(n) => w.offset += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        finished = Some(false);
                        break;
                    }
                }
            }
            if w.offset >= w.data.len() {
                finished = Some(true);
            } else if finished.is_none() && now >= w.deadline {
                finished = Some(false);
            }
            if let Some(success) = finished {
                let done = self.active_writes.swap_remove(i);
                // Close write end BEFORE calling SelectionWriteDone so pasting client sees EOF.
                drop(done.file);
                let _ = portal.selection_write_done(done.transfer_serial, success);
            } else {
                i += 1;
            }
        }

        // 3. Expire stalled D-Bus calls or host paste fetches.
        let expired_reads: Vec<u32> = self
            .pending_read_calls
            .iter()
            .filter(|(_, (_, dl))| now >= *dl)
            .map(|(&s, _)| s)
            .collect();
        for s in expired_reads {
            self.pending_read_calls.remove(&s);
            self.queue_vdagent(&VdagentMessage::ClipboardData {
                selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                data_type: VD_AGENT_CLIPBOARD_NONE,
                data: Vec::new(),
            });
        }

        let expired_writes: Vec<u32> = self
            .pending_write_calls
            .iter()
            .filter(|(_, m)| now >= m.deadline)
            .map(|(&s, _)| s)
            .collect();
        for s in expired_writes {
            if let Some(m) = self.pending_write_calls.remove(&s) {
                let _ = portal.selection_write_done(m.transfer_serial, false);
            }
        }

        while let Some(front) = self.waiting_host_pastes.front() {
            if now < front.deadline {
                break;
            }
            let expired = self.waiting_host_pastes.pop_front().unwrap();
            drop(expired.file);
            let _ = portal.selection_write_done(expired.transfer_serial, false);
        }
    }
}

fn flush_virtio(port: &mut File, out: &mut VecDeque<u8>) -> io::Result<()> {
    while !out.is_empty() {
        let slice = out.as_slices().0;
        match port.write(slice) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                out.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn run_portal_loop(
    portal: &mut PortalSession,
    device_path: &Path,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut engine = BridgeEngine::new();
    let mut virtio: Option<File> = None;
    let mut next_open_attempt = Instant::now();
    let mut logged_missing_port = false;

    while !stop.load(Ordering::Acquire) {
        if virtio.is_none() && Instant::now() >= next_open_attempt {
            match open_virtio_port(device_path) {
                Ok(file) => {
                    logged_missing_port = false;
                    eprintln!("vvv-vdagent: attached to {}", device_path.display());
                    virtio = Some(file);
                    engine.on_virtio_attached();
                }
                Err(err) => {
                    if !logged_missing_port {
                        eprintln!(
                            "vvv-vdagent: waiting for virtio port {} ({err})",
                            device_path.display()
                        );
                        logged_missing_port = true;
                    }
                    next_open_attempt = Instant::now() + Duration::from_secs(1);
                }
            }
        }

        if let Some(port) = virtio.as_mut()
            && let Err(err) = flush_virtio(port, &mut engine.virtio_out)
        {
            eprintln!("vvv-vdagent: virtio write closed ({err}), reconnecting");
            virtio = None;
            engine.on_virtio_detached(portal);
            next_open_attempt = Instant::now() + Duration::from_secs(1);
        }

        // Poll D-Bus, virtio port, and any in-flight pipe FDs.
        {
            let mut fds = Vec::with_capacity(
                2 + engine.active_reads.len() + engine.active_writes.len(),
            );
            let mut dbus_flags = PollFlags::IN;
            if portal.conn.has_pending_write() {
                dbus_flags |= PollFlags::OUT;
            }
            fds.push(PollFd::new(&portal.conn, dbus_flags));

            let virtio_idx = virtio.as_ref().map(|port| {
                let idx = fds.len();
                let mut flags = PollFlags::IN;
                if !engine.virtio_out.is_empty() {
                    flags |= PollFlags::OUT;
                }
                fds.push(PollFd::new(port, flags));
                idx
            });

            for r in &engine.active_reads {
                fds.push(PollFd::new(&r.file, PollFlags::IN));
            }
            for w in &engine.active_writes {
                fds.push(PollFd::new(&w.file, PollFlags::OUT));
            }

            let timeout_ns = if portal.conn.has_queued_messages() {
                0
            } else {
                250_000_000
            };
            let ts = Timespec {
                tv_sec: 0,
                tv_nsec: timeout_ns,
            };
            if let Err(err) = poll(&mut fds, Some(&ts))
                && err != rustix::io::Errno::INTR
            {
                return Err(err.into());
            }

            let virtio_ready = virtio_idx
                .and_then(|idx| fds.get(idx))
                .map(|pfd| pfd.revents());

            if let Some(rev) = virtio_ready
                && rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                && let Some(port) = virtio.as_mut()
            {
                let mut buf = [0u8; 16384];
                let mut incoming = Vec::new();
                let mut detach = false;
                loop {
                    match port.read(&mut buf) {
                        Ok(0) => {
                            detach = true;
                            break;
                        }
                        Ok(n) => incoming.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            detach = true;
                            break;
                        }
                    }
                }
                if !incoming.is_empty()
                    && let Err(err) = engine.handle_vdagent_bytes(portal, &incoming)
                {
                    eprintln!("vvv-vdagent: vdagent protocol error ({err}), resetting");
                    detach = true;
                }
                if detach {
                    virtio = None;
                    engine.on_virtio_detached(portal);
                    next_open_attempt = Instant::now() + Duration::from_secs(1);
                }
            }
        }

        let events = portal.poll_events()?;
        for ev in events {
            if !engine.handle_portal_event(portal, ev) {
                eprintln!("vvv-vdagent: XDG portal clipboard session closed");
                return Ok(());
            }
        }

        engine.step_pipes_and_timeouts(portal);
        let _ = portal.conn.flush();
        if let Some(port) = virtio.as_mut()
            && flush_virtio(port, &mut engine.virtio_out).is_err()
        {
            virtio = None;
            engine.on_virtio_detached(portal);
            next_open_attempt = Instant::now() + Duration::from_secs(1);
        }
    }

    Ok(())
}

const USAGE: &str = "usage: vvv-vdagent [--device PATH] [--token-file PATH] [--once]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }

    let mut device_path = PathBuf::from(DEFAULT_DEVICE_PATH);
    let mut token_file = default_token_path();
    let mut once = false;

    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--device" {
            device_path = PathBuf::from(args.next().ok_or(USAGE)?);
        } else if arg == "--token-file" {
            token_file = Some(PathBuf::from(args.next().ok_or(USAGE)?));
        } else if arg == "--once" {
            once = true;
        } else if arg == "--help" || arg == "-h" {
            println!("{USAGE}");
            return Ok(());
        } else {
            return Err(USAGE.into());
        }
    }

    // Wait for virtio port to exist before triggering the first-time XDG Portal dialog on guests
    // booted without a spice virtio-serial port.
    let mut logged_wait = false;
    while !STOP.load(Ordering::Acquire) && !device_path.exists() {
        if once {
            return Err(format!("virtio port {} not present", device_path.display()).into());
        }
        if !logged_wait {
            eprintln!(
                "vvv-vdagent: waiting for {} before requesting XDG Clipboard portal",
                device_path.display()
            );
            logged_wait = true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    while !STOP.load(Ordering::Acquire) {
        match PortalSession::connect_session(token_file.as_deref()) {
            Ok(mut session) => {
                eprintln!(
                    "vvv-vdagent: XDG Clipboard portal active (session={})",
                    session.session_handle()
                );
                let res = run_portal_loop(&mut session, &device_path, &STOP);
                session.close();
                if let Err(err) = res {
                    eprintln!("vvv-vdagent: portal loop exited: {err}");
                }
                if once || STOP.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
            Err(err) => {
                eprintln!("vvv-vdagent: XDG Clipboard portal setup failed: {err}");
                if once || STOP.load(Ordering::Acquire) {
                    return Err(err.into());
                }
                // Back off gently so user cancellation does not spam consent popups.
                for _ in 0..30 {
                    if STOP.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::{
        BodyEncoder, DbusMessage, DbusValue, MSG_METHOD_CALL, MSG_METHOD_RETURN, MSG_SIGNAL,
        decode_message,
    };
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn pad8(buf: &mut Vec<u8>) {
        let t = (buf.len() + 7) & !7;
        buf.resize(t, 0);
    }

    fn build_server_msg(
        msg_type: u8,
        serial: u32,
        reply_serial: Option<u32>,
        path: Option<&str>,
        iface: Option<&str>,
        member: Option<&str>,
        sig: &str,
        args: &[DbusValue],
        num_fds: u32,
    ) -> Vec<u8> {
        let mut enc = BodyEncoder::new();
        for a in args {
            enc.write_value(a).unwrap();
        }
        let body = enc.into_bytes();

        let mut out = vec![b'l', msg_type, 0, 1];
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        let flen_pos = out.len();
        out.extend_from_slice(&0u32.to_le_bytes());
        let fstart = out.len();

        fn push_str(out: &mut Vec<u8>, code: u8, fsig: &[u8], s: &str) {
            pad8(out);
            out.push(code);
            out.push(fsig.len() as u8);
            out.extend_from_slice(fsig);
            out.push(0);
            let t = (out.len() + 3) & !3;
            out.resize(t, 0);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        fn push_u32(out: &mut Vec<u8>, code: u8, v: u32) {
            pad8(out);
            out.push(code);
            out.extend_from_slice(&[1, b'u', 0]);
            out.extend_from_slice(&v.to_le_bytes());
        }

        if let Some(p) = path {
            push_str(&mut out, 1, b"o", p);
        }
        if let Some(i) = iface {
            push_str(&mut out, 2, b"s", i);
        }
        if let Some(m) = member {
            push_str(&mut out, 3, b"s", m);
        }
        if let Some(rs) = reply_serial {
            push_u32(&mut out, 5, rs);
        }
        if !sig.is_empty() {
            pad8(&mut out);
            out.push(8);
            out.extend_from_slice(&[1, b'g', 0]);
            out.push(sig.len() as u8);
            out.extend_from_slice(sig.as_bytes());
            out.push(0);
        }
        if num_fds > 0 {
            push_u32(&mut out, 9, num_fds);
        }

        let flen = (out.len() - fstart) as u32;
        out[flen_pos..flen_pos + 4].copy_from_slice(&flen.to_le_bytes());
        pad8(&mut out);
        out.extend_from_slice(&body);
        out
    }

    fn send_with_optional_fd(sock: BorrowedFd<'_>, bytes: &[u8], fd: Option<i32>) {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        #[repr(C)]
        union Cbuf {
            align: libc::cmsghdr,
            b: [u8; 64],
        }
        let mut cbuf = Cbuf { b: [0; 64] };
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        if let Some(raw_fd) = fd {
            let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<i32>() as u32) as usize };
            hdr.msg_control = unsafe { cbuf.b.as_mut_ptr().cast() };
            hdr.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&hdr);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<i32>() as u32) as _;
                std::ptr::copy_nonoverlapping(
                    &raw_fd as *const i32 as *const u8,
                    libc::CMSG_DATA(cmsg),
                    std::mem::size_of::<i32>(),
                );
            }
        }
        let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) };
        assert_eq!(n as usize, bytes.len());
    }

    fn read_one_call(stream: &mut UnixStream) -> DbusMessage {
        let mut hdr = [0u8; 16];
        stream.read_exact(&mut hdr).unwrap();
        let body_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let fields_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let padded = (16 + fields_len + 7) & !7;
        let total = padded + body_len;
        let mut full = vec![0u8; total];
        full[..16].copy_from_slice(&hdr);
        stream.read_exact(&mut full[16..]).unwrap();
        let msg = decode_message(&full, Vec::new()).unwrap();
        assert_eq!(msg.msg_type, MSG_METHOD_CALL);
        msg
    }

    #[test]
    fn full_xdg_portal_handshake_and_bidirectional_text_and_png_clipboard() {
        let dir = env::temp_dir().join(format!("vvv-vdagent-mock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bus_path = dir.join("bus.sock");
        let virtio_path = dir.join("spice.sock");
        let tok_path = dir.join("restore_token");

        let listener = UnixListener::bind(&bus_path).unwrap();
        let (virtio_agent, virtio_host) = UnixStream::pair().unwrap();
        // Write virtio_agent behind a symlink/socket? `open_virtio_port` uses `open(O_RDWR)`, which
        // fails on AF_UNIX sockets, so test `PortalSession` + `BridgeEngine` directly over `virtio_agent`!
        let _ = virtio_path;

        let server_thread = std::thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            let mut nul = [0u8; 1];
            srv.read_exact(&mut nul).unwrap();
            assert_eq!(nul, [0]);
            let line = dbus::read_sasl_line(&mut srv).unwrap();
            assert!(line.starts_with("AUTH EXTERNAL "));
            srv.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            let line = dbus::read_sasl_line(&mut srv).unwrap();
            assert_eq!(line, "NEGOTIATE_UNIX_FD\r\n");
            srv.write_all(b"AGREE_UNIX_FD\r\n").unwrap();
            let line = dbus::read_sasl_line(&mut srv).unwrap();
            assert_eq!(line, "BEGIN\r\n");

            let mut srv_serial = 100u32;
            let session_path = "/org/freedesktop/portal/desktop/session/1_7/vvv";

            // Expect Hello, 4 AddMatch, Register, CreateSession, SelectDevices, RequestClipboard, Start
            loop {
                let call = read_one_call(&mut srv);
                let member = call.member.as_deref().unwrap();
                match member {
                    "Hello" => {
                        let m = build_server_msg(
                            MSG_METHOD_RETURN,
                            srv_serial,
                            Some(call.serial),
                            None,
                            None,
                            None,
                            "s",
                            &[DbusValue::String(":1.7".into())],
                            0,
                        );
                        srv_serial += 1;
                        srv.write_all(&m).unwrap();
                    }
                    "AddMatch" | "Register" | "RequestClipboard" => {
                        let m = build_server_msg(
                            MSG_METHOD_RETURN,
                            srv_serial,
                            Some(call.serial),
                            None,
                            None,
                            None,
                            "",
                            &[],
                            0,
                        );
                        srv_serial += 1;
                        srv.write_all(&m).unwrap();
                    }
                    "CreateSession" => {
                        let tok = call.body[0]
                            .as_vardict()
                            .unwrap()
                            .get("handle_token")
                            .unwrap()
                            .as_str()
                            .unwrap();
                        let req_path =
                            format!("/org/freedesktop/portal/desktop/request/1_7/{tok}");
                        // Deliberately emit Request::Response BEFORE METHOD_RETURN in one burst
                        // to verify our D-Bus client handles the classic XDG Portal race!
                        let mut res = BTreeMap::new();
                        res.insert(
                            "session_handle".into(),
                            DbusValue::variant_str(session_path),
                        );
                        let sig = build_server_msg(
                            MSG_SIGNAL,
                            srv_serial,
                            None,
                            Some(&req_path),
                            Some("org.freedesktop.portal.Request"),
                            Some("Response"),
                            "ua{sv}",
                            &[DbusValue::Uint32(0), DbusValue::Dict(res)],
                            0,
                        );
                        srv_serial += 1;
                        let ret = build_server_msg(
                            MSG_METHOD_RETURN,
                            srv_serial,
                            Some(call.serial),
                            None,
                            None,
                            None,
                            "o",
                            &[DbusValue::ObjectPath(req_path)],
                            0,
                        );
                        srv_serial += 1;
                        srv.write_all(&sig).unwrap();
                        srv.write_all(&ret).unwrap();
                    }
                    "SelectDevices" => {
                        let opts = call.body[1].as_vardict().unwrap();
                        assert_eq!(opts.get("types").unwrap().as_u32(), Some(0));
                        assert_eq!(opts.get("persist_mode").unwrap().as_u32(), Some(2));
                        let tok = opts.get("handle_token").unwrap().as_str().unwrap();
                        let req_path =
                            format!("/org/freedesktop/portal/desktop/request/1_7/{tok}");
                        let ret = build_server_msg(
                            MSG_METHOD_RETURN,
                            srv_serial,
                            Some(call.serial),
                            None,
                            None,
                            None,
                            "o",
                            &[DbusValue::ObjectPath(req_path.clone())],
                            0,
                        );
                        srv_serial += 1;
                        let sig = build_server_msg(
                            MSG_SIGNAL,
                            srv_serial,
                            None,
                            Some(&req_path),
                            Some("org.freedesktop.portal.Request"),
                            Some("Response"),
                            "ua{sv}",
                            &[DbusValue::Uint32(0), DbusValue::Dict(BTreeMap::new())],
                            0,
                        );
                        srv_serial += 1;
                        srv.write_all(&ret).unwrap();
                        srv.write_all(&sig).unwrap();
                    }
                    "Start" => {
                        let tok = call.body[2]
                            .as_vardict()
                            .unwrap()
                            .get("handle_token")
                            .unwrap()
                            .as_str()
                            .unwrap();
                        let req_path =
                            format!("/org/freedesktop/portal/desktop/request/1_7/{tok}");
                        let ret = build_server_msg(
                            MSG_METHOD_RETURN,
                            srv_serial,
                            Some(call.serial),
                            None,
                            None,
                            None,
                            "o",
                            &[DbusValue::ObjectPath(req_path.clone())],
                            0,
                        );
                        srv_serial += 1;
                        let mut res = BTreeMap::new();
                        res.insert("clipboard_enabled".into(), DbusValue::variant_bool(true));
                        res.insert(
                            "restore_token".into(),
                            DbusValue::variant_str("123e4567-e89b-12d3-a456-426614174000"),
                        );
                        let sig = build_server_msg(
                            MSG_SIGNAL,
                            srv_serial,
                            None,
                            Some(&req_path),
                            Some("org.freedesktop.portal.Request"),
                            Some("Response"),
                            "ua{sv}",
                            &[DbusValue::Uint32(0), DbusValue::Dict(res)],
                            0,
                        );
                        srv_serial += 1;
                        srv.write_all(&ret).unwrap();
                        srv.write_all(&sig).unwrap();
                        break;
                    }
                    other => panic!("unexpected startup call {other}"),
                }
            }

            // 1. Emit SelectionOwnerChanged (guest copied PNG + UTF8).
            let mut owner_opts = BTreeMap::new();
            owner_opts.insert("session_is_owner".into(), DbusValue::variant_bool(false));
            owner_opts.insert(
                "mime_types".into(),
                DbusValue::variant_string_array(vec![
                    "text/plain;charset=utf-8".into(),
                    "image/png".into(),
                ]),
            );
            let owner_sig = build_server_msg(
                MSG_SIGNAL,
                srv_serial,
                None,
                Some("/org/freedesktop/portal/desktop"),
                Some("org.freedesktop.portal.Clipboard"),
                Some("SelectionOwnerChanged"),
                "oa{sv}",
                &[
                    DbusValue::ObjectPath(session_path.into()),
                    DbusValue::Dict(owner_opts),
                ],
                0,
            );
            srv_serial += 1;
            srv.write_all(&owner_sig).unwrap();

            // Expect SelectionRead("image/png") and return a pipe FD containing PNG bytes!
            let read_call = read_one_call(&mut srv);
            assert_eq!(read_call.member.as_deref(), Some("SelectionRead"));
            assert_eq!(read_call.body[1].as_str(), Some("image/png"));
            let mut pfds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(pfds.as_mut_ptr()) }, 0);
            let png_payload: Vec<u8> = (0..12_000).map(|i| (i % 253) as u8).collect();
            let ret = build_server_msg(
                MSG_METHOD_RETURN,
                srv_serial,
                Some(read_call.serial),
                None,
                None,
                None,
                "h",
                &[DbusValue::UnixFd(0)],
                1,
            );
            srv_serial += 1;
            send_with_optional_fd(srv.as_fd(), &ret, Some(pfds[0]));
            unsafe { libc::close(pfds[0]) };
            let mut writer = unsafe { File::from_raw_fd(pfds[1]) };
            writer.write_all(&png_payload).unwrap();
            drop(writer);

            // 2. Expect SetSelection from host grab, echo SelectionOwnerChanged(session_is_owner=true),
            // then emit SelectionTransfer("text/plain;charset=utf-8", serial=77) and verify pipe write!
            let set_call = read_one_call(&mut srv);
            assert_eq!(set_call.member.as_deref(), Some("SetSelection"));
            let offered = set_call.body[1]
                .as_vardict()
                .unwrap()
                .get("mime_types")
                .unwrap()
                .as_string_vec()
                .unwrap();
            assert!(offered.iter().any(|m| m == "text/plain;charset=utf-8"));

            let mut self_owner = BTreeMap::new();
            self_owner.insert("session_is_owner".into(), DbusValue::variant_bool(true));
            self_owner.insert("mime_types".into(), DbusValue::variant_string_array(offered));
            let echo_sig = build_server_msg(
                MSG_SIGNAL,
                srv_serial,
                None,
                Some("/org/freedesktop/portal/desktop"),
                Some("org.freedesktop.portal.Clipboard"),
                Some("SelectionOwnerChanged"),
                "oa{sv}",
                &[
                    DbusValue::ObjectPath(session_path.into()),
                    DbusValue::Dict(self_owner),
                ],
                0,
            );
            srv_serial += 1;
            let xfer_sig = build_server_msg(
                MSG_SIGNAL,
                srv_serial,
                None,
                Some("/org/freedesktop/portal/desktop"),
                Some("org.freedesktop.portal.Clipboard"),
                Some("SelectionTransfer"),
                "osu",
                &[
                    DbusValue::ObjectPath(session_path.into()),
                    DbusValue::String("text/plain;charset=utf-8".into()),
                    DbusValue::Uint32(77),
                ],
                0,
            );
            srv.write_all(&echo_sig).unwrap();
            srv.write_all(&xfer_sig).unwrap();

            let write_call = read_one_call(&mut srv);
            assert_eq!(write_call.member.as_deref(), Some("SelectionWrite"));
            assert_eq!(write_call.body[1].as_u32(), Some(77));
            let mut wfds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(wfds.as_mut_ptr()) }, 0);
            let wret = build_server_msg(
                MSG_METHOD_RETURN,
                srv_serial + 1,
                Some(write_call.serial),
                None,
                None,
                None,
                "h",
                &[DbusValue::UnixFd(0)],
                1,
            );
            send_with_optional_fd(srv.as_fd(), &wret, Some(wfds[1]));
            unsafe { libc::close(wfds[1]) };

            let mut reader = unsafe { File::from_raw_fd(wfds[0]) };
            let mut pasted = Vec::new();
            reader.read_to_end(&mut pasted).unwrap();
            assert_eq!(pasted, b"pasted from macOS/RDP!");

            let done_call = read_one_call(&mut srv);
            assert_eq!(done_call.member.as_deref(), Some("SelectionWriteDone"));
            assert_eq!(done_call.body[1].as_u32(), Some(77));
            assert_eq!(done_call.body[2].as_bool(), Some(true));
        });

        let dbus_conn = dbus::DbusConn::connect_path(&bus_path).unwrap();
        let mut portal = PortalSession::establish(dbus_conn, Some(&tok_path)).unwrap();
        assert_eq!(
            portal::load_restore_token(&tok_path).as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );

        let mut engine = BridgeEngine::new();
        let mut host_codec = VdagentCodec::new(vvv_bridge_proto::vdagent::default_host_caps());
        virtio_agent.set_nonblocking(true).unwrap();
        virtio_host.set_nonblocking(true).unwrap();

        engine.on_virtio_attached();
        let mut host_in = Vec::new();
        // Exchange capability announcements.
        let hello_bytes: Vec<u8> = engine.virtio_out.drain(..).collect();
        let h_msgs = host_codec.feed(&hello_bytes).unwrap();
        assert_eq!(h_msgs.len(), 1);
        let host_reply = host_codec.encode_announce(VDP_CLIENT_PORT, false);
        engine.handle_vdagent_bytes(&mut portal, &host_reply).unwrap();

        // Pump until guest sends ClipboardGrab([UTF8, PNG]), then request PNG and read response.
        let mut got_png = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut requested_png = false;
        let mut sent_host_grab = false;
        let mut answered_host_req = false;
        while Instant::now() < deadline {
            for ev in portal.poll_events().unwrap() {
                engine.handle_portal_event(&mut portal, ev);
            }
            engine.step_pipes_and_timeouts(&mut portal);
            if !engine.virtio_out.is_empty() {
                let bytes: Vec<u8> = engine.virtio_out.drain(..).collect();
                host_in.extend_from_slice(&bytes);
                for m in host_codec.feed(&bytes).unwrap() {
                    match m {
                        VdagentMessage::ClipboardGrab { types, .. } if !requested_png => {
                            assert_eq!(types, vec![1, 2]);
                            requested_png = true;
                            let req = host_codec.encode(
                                VDP_CLIENT_PORT,
                                &VdagentMessage::ClipboardRequest {
                                    selection: 0,
                                    data_type: 2,
                                },
                            );
                            engine.handle_vdagent_bytes(&mut portal, &req).unwrap();
                        }
                        VdagentMessage::ClipboardGrab { .. } => {
                            panic!("echo loop detected: guest echoed host SetSelection back as Grab!");
                        }
                        VdagentMessage::ClipboardData {
                            data_type: 2, data, ..
                        } => {
                            got_png = Some(data);
                            if !sent_host_grab {
                                sent_host_grab = true;
                                let hgrab = host_codec.encode(
                                    VDP_CLIENT_PORT,
                                    &VdagentMessage::ClipboardGrab {
                                        selection: 0,
                                        types: vec![1],
                                    },
                                );
                                engine.handle_vdagent_bytes(&mut portal, &hgrab).unwrap();
                            }
                        }
                        VdagentMessage::ClipboardRequest { data_type: 1, .. }
                            if !answered_host_req =>
                        {
                            answered_host_req = true;
                            let hdata = host_codec.encode(
                                VDP_CLIENT_PORT,
                                &VdagentMessage::ClipboardData {
                                    selection: 0,
                                    data_type: 1,
                                    data: b"pasted from macOS/RDP!".to_vec(),
                                },
                            );
                            engine.handle_vdagent_bytes(&mut portal, &hdata).unwrap();
                        }
                        _ => {}
                    }
                }
            }
            if answered_host_req && engine.active_writes.is_empty() {
                // Give mock server thread a moment to read SelectionWriteDone.
                let _ = portal.conn.flush();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(got_png.as_ref().map(Vec::len), Some(12_000));
        server_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_virtio_port_sets_nonblock_and_cloexec_and_rejects_invalid_paths() {
        let dir = std::env::temp_dir().join(format!(
            "vvv-vdagent-open-port-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("port");
        File::create(&path).unwrap();

        let f = open_virtio_port(&path).unwrap();
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        assert!(fl >= 0);
        assert_ne!(fl & libc::O_NONBLOCK, 0, "expected O_NONBLOCK");
        assert_eq!(fl & libc::O_ACCMODE, libc::O_RDWR, "expected O_RDWR");
        let fd_flags = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0);
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "expected FD_CLOEXEC");
        drop(f);

        let missing = open_virtio_port(&dir.join("missing")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let nul = open_virtio_port(Path::new("/tmp/bad\0path")).unwrap_err();
        assert_eq!(nul.kind(), io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
