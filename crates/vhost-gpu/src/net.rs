//! `vhost-user-net` device server bridging crosvm virtqueues to a `passt` UNIX stream socket.
//!
//! `passt` uses the QEMU `-netdev stream` framing: each Ethernet frame is prefixed with a
//! 4-byte big-endian unsigned length (`[len: u32 BE][raw Ethernet frame]`).

use crate::protocol::{
    Pod, VHOST_USER_F_PROTOCOL_FEATURES, VIRTIO_F_VERSION_1, as_pod_bytes,
};
use crate::vhost::{
    BackendReq, PROTO_CONFIG, PROTO_MQ, PROTO_REPLY_ACK, PROTO_RESET_DEVICE, VhostHandler,
    VhostState,
};
use crate::vring::{GuestMemory, SplitVring};
use rustix::event::{PollFd, PollFlags};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub const VIRTIO_NET_F_MTU: u32 = 3;
pub const VIRTIO_NET_F_MAC: u32 = 5;
pub const VIRTIO_NET_F_STATUS: u32 = 16;

pub const VIRTIO_NET_S_LINK_UP: u16 = 1;
pub const DEFAULT_NET_MTU: u16 = 1500;

const VIRTIO_NET_HDR_V1_LEN: usize = 12;
const VIRTIO_NET_HDR_LEGACY_LEN: usize = 10;
const MAX_FRAME_LEN: usize = 65536;
const MAX_TX_BUF_BYTES: usize = 4 * 1024 * 1024;
const MAX_RX_QUEUED_FRAMES: usize = 64;

pub const NET_ADVERTISED_FEATURES: u64 = (1u64 << VIRTIO_NET_F_MTU)
    | (1u64 << VIRTIO_NET_F_MAC)
    | (1u64 << VIRTIO_NET_F_STATUS)
    | (1u64 << VHOST_USER_F_PROTOCOL_FEATURES)
    | (1u64 << VIRTIO_F_VERSION_1);

pub const NET_PROTOCOL_FEATURES: u64 =
    PROTO_MQ | PROTO_REPLY_ACK | PROTO_CONFIG | PROTO_RESET_DEVICE;

#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VirtioNetConfig {
    pub mac: [u8; 6],
    pub status: u16,
    pub max_virtqueue_pairs: u16,
    pub mtu: u16,
}

unsafe impl Pod for VirtioNetConfig {}

/// Parse a colon-separated unicast MAC address (e.g. `52:54:00:12:34:56`).
pub fn parse_mac(text: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC address {text:?}: expected 6 colon-separated hex octets"));
    }
    let mut mac = [0u8; 6];
    for (slot, part) in mac.iter_mut().zip(parts) {
        if part.len() != 2 {
            return Err(format!("invalid MAC octet {part:?} in {text:?}"));
        }
        *slot = u8::from_str_radix(part, 16)
            .map_err(|_| format!("invalid hex MAC octet {part:?} in {text:?}"))?;
    }
    if mac == [0; 6] || (mac[0] & 1) != 0 {
        return Err(format!("MAC address {text:?} must be a non-zero unicast address"));
    }
    Ok(mac)
}

/// Derive a deterministic locally-administered unicast MAC (`52:54:00:xx:xx:xx`) from a path/label.
pub fn derive_session_mac(seed: &Path) -> [u8; 6] {
    // FNV-1a 64-bit over the path bytes.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in seed.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    [
        0x52,
        0x54,
        0x00,
        ((hash >> 16) & 0xff) as u8,
        ((hash >> 8) & 0xff) as u8,
        (hash & 0xff) as u8,
    ]
}

struct NetVhostHandler {
    config: VirtioNetConfig,
    reset_requested: bool,
}

impl VhostHandler for NetVhostHandler {
    fn advertised_features(&self) -> u64 {
        NET_ADVERTISED_FEATURES
    }

    fn protocol_features(&self) -> u64 {
        NET_PROTOCOL_FEATURES
    }

    fn read_config(&self, offset: u32, dst: &mut [u8]) {
        let cfg_bytes = as_pod_bytes(&self.config);
        let off = offset as usize;
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = cfg_bytes.get(off + i).copied().unwrap_or(0);
        }
    }

    fn reset(&mut self, _backend_req: Option<&dyn BackendReq>) {
        self.reset_requested = true;
    }
}

/// Sans-IO framing & ring pump shared by `VhostNetServer` and unit tests.
struct NetDataplane {
    tx_buf: Vec<u8>,
    tx_offset: usize,
    rx_raw: Vec<u8>,
    rx_raw_offset: usize,
    rx_frames: VecDeque<Vec<u8>>,
    scratch_tx: Vec<u8>,
}

impl NetDataplane {
    fn new() -> Self {
        Self {
            tx_buf: Vec::new(),
            tx_offset: 0,
            rx_raw: Vec::new(),
            rx_raw_offset: 0,
            rx_frames: VecDeque::new(),
            scratch_tx: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.tx_buf.clear();
        self.tx_offset = 0;
        self.rx_raw.clear();
        self.rx_raw_offset = 0;
        self.rx_frames.clear();
    }

    fn has_pending_tx(&self) -> bool {
        self.tx_offset < self.tx_buf.len()
    }

    fn pending_tx_len(&self) -> usize {
        self.tx_buf.len() - self.tx_offset
    }

    fn hdr_len(acked_features: u64) -> usize {
        if acked_features & (1u64 << VIRTIO_F_VERSION_1) != 0 {
            VIRTIO_NET_HDR_V1_LEN
        } else {
            VIRTIO_NET_HDR_LEGACY_LEN
        }
    }

    /// Drain guest TX virtqueue (queue 1) into the framed `passt` output buffer.
    fn drain_guest_tx(
        &mut self,
        mem: &GuestMemory,
        tx_vq: &mut SplitVring,
        acked_features: u64,
    ) -> io::Result<bool> {
        if !tx_vq.is_ready() {
            return Ok(false);
        }
        let hdr_len = Self::hdr_len(acked_features);
        let mut processed = false;
        while let Some(chain) = tx_vq.pop_avail(mem)? {
            processed = true;
            let (mut reader, _) = chain.split();
            let total = reader.remaining();
            if total > hdr_len {
                let frame_len = total - hdr_len;
                if frame_len <= MAX_FRAME_LEN {
                    let mut hdr = [0u8; VIRTIO_NET_HDR_V1_LEN];
                    if reader.read_exact(&mut hdr[..hdr_len]).is_ok() {
                        self.scratch_tx.resize(frame_len, 0);
                        if reader.read_exact(&mut self.scratch_tx).is_ok() {
                            let needed = 4 + frame_len;
                            if self.pending_tx_len() + needed <= MAX_TX_BUF_BYTES {
                                self.tx_buf
                                    .extend_from_slice(&(frame_len as u32).to_be_bytes());
                                self.tx_buf.extend_from_slice(&self.scratch_tx);
                            }
                        }
                    }
                }
            }
            tx_vq.push_used(chain.head, 0);
        }
        if processed {
            tx_vq.signal_used();
        }
        Ok(processed)
    }

    /// Flush buffered framed TX bytes to the non-blocking `passt` stream.
    fn flush_tx(&mut self, stream: &mut impl Write) -> io::Result<()> {
        while self.tx_offset < self.tx_buf.len() {
            match stream.write(&self.tx_buf[self.tx_offset..]) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => self.tx_offset += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        if self.tx_offset == self.tx_buf.len() {
            self.tx_buf.clear();
            self.tx_offset = 0;
        } else if self.tx_offset >= 65536 {
            self.tx_buf.drain(..self.tx_offset);
            self.tx_offset = 0;
        }
        Ok(())
    }

    /// Read framed Ethernet packets from `passt` into `rx_frames`.
    fn read_passt(&mut self, stream: &mut impl Read) -> io::Result<()> {
        let mut tmp = [0u8; 65536];
        while self.rx_frames.len() < MAX_RX_QUEUED_FRAMES {
            match stream.read(&mut tmp) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Ok(n) => {
                    self.rx_raw.extend_from_slice(&tmp[..n]);
                    self.extract_rx_frames()?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn extract_rx_frames(&mut self) -> io::Result<()> {
        loop {
            let avail = self.rx_raw.len() - self.rx_raw_offset;
            if avail < 4 {
                break;
            }
            let len_bytes: [u8; 4] = self.rx_raw[self.rx_raw_offset..self.rx_raw_offset + 4]
                .try_into()
                .unwrap();
            let frame_len = u32::from_be_bytes(len_bytes) as usize;
            if frame_len > MAX_FRAME_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("oversized passt frame {frame_len} > {MAX_FRAME_LEN}"),
                ));
            }
            if avail < 4 + frame_len {
                break;
            }
            let start = self.rx_raw_offset + 4;
            let end = start + frame_len;
            self.rx_raw_offset = end;
            if frame_len > 0 {
                self.rx_frames.push_back(self.rx_raw[start..end].to_vec());
            }
        }
        if self.rx_raw_offset == self.rx_raw.len() {
            self.rx_raw.clear();
            self.rx_raw_offset = 0;
        } else if self.rx_raw_offset >= 65536 {
            self.rx_raw.drain(..self.rx_raw_offset);
            self.rx_raw_offset = 0;
        }
        Ok(())
    }

    /// Deliver queued RX frames into the guest RX virtqueue (queue 0).
    fn deliver_guest_rx(
        &mut self,
        mem: &GuestMemory,
        rx_vq: &mut SplitVring,
        acked_features: u64,
    ) -> io::Result<bool> {
        if !rx_vq.is_ready() || self.rx_frames.is_empty() {
            return Ok(false);
        }
        let hdr_len = Self::hdr_len(acked_features);
        let hdr = [0u8; VIRTIO_NET_HDR_V1_LEN];
        let mut delivered = false;
        while !self.rx_frames.is_empty() && rx_vq.has_avail() {
            let frame = self.rx_frames.pop_front().unwrap();
            let Some(chain) = rx_vq.pop_avail(mem)? else {
                self.rx_frames.push_front(frame);
                break;
            };
            let (_, mut writer) = chain.split();
            let needed = hdr_len + frame.len();
            if writer.available() >= needed {
                writer.write_all(&hdr[..hdr_len])?;
                writer.write_all(&frame)?;
                rx_vq.push_used(chain.head, writer.written());
            } else {
                // Guest buffer too small for this frame; drop frame without losing the descriptor.
                rx_vq.push_used(chain.head, 0);
            }
            delivered = true;
        }
        if delivered {
            rx_vq.signal_used();
        }
        Ok(delivered)
    }
}

/// Configuration for spawning an unprivileged `passt` backend via a pre-connected socketpair (`-F`).
#[derive(Clone, Debug, Default)]
pub struct PasstConfig {
    pub tcp_ports: Option<String>,
    pub udp_ports: Option<String>,
}

pub struct VhostNetServer {
    sock_path: PathBuf,
    listener: UnixListener,
    conn: Option<VhostState>,
    passt: Option<UnixStream>,
    passt_child: Option<Child>,
    handler: NetVhostHandler,
    dataplane: NetDataplane,
}

impl VhostNetServer {
    /// Bind `sock_path` as a `vhost-user-net` listener backed by a freshly spawned `passt -F <fd>` child.
    pub fn bind_passt(sock_path: PathBuf, mac: [u8; 6], cfg: &PasstConfig) -> io::Result<Self> {
        let debug = std::env::var_os("VVV_NET_DEBUG").is_some();
        let (bridge_stream, passt_stream) = UnixStream::pair()?;
        let passt_fd = passt_stream.as_raw_fd();
        let mut cmd = Command::new("passt");
        cmd.args([
            "-f",
            if debug { "-d" } else { "-q" },
            "-e",
            "-m",
            &DEFAULT_NET_MTU.to_string(),
            "-F",
            &passt_fd.to_string(),
            "-P",
            "/dev/null",
            "-t",
            cfg.tcp_ports.as_deref().unwrap_or("none"),
            "-u",
            cfg.udp_ports.as_deref().unwrap_or("none"),
        ])
        .stdin(Stdio::null());
        // SAFETY: `fcntl(F_SETFD, 0)` on the already-open socketpair fd is async-signal-safe
        // and runs only in the forked child right before `exec`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(passt_fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("failed to spawn unprivileged passt backend: {err}"),
            )
        })?;
        drop(passt_stream);
        let mut server = Self::bind_with_stream(sock_path, bridge_stream, mac)?;
        server.passt_child = Some(child);
        Ok(server)
    }

    /// Bind `sock_path` as a `vhost-user-net` listener over an already-connected QEMU stream socket.
    pub fn bind_with_stream(
        sock_path: PathBuf,
        stream: UnixStream,
        mac: [u8; 6],
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            sock_path,
            listener,
            conn: None,
            passt: Some(stream),
            passt_child: None,
            handler: NetVhostHandler {
                config: VirtioNetConfig {
                    mac,
                    status: VIRTIO_NET_S_LINK_UP,
                    max_virtqueue_pairs: 1,
                    mtu: DEFAULT_NET_MTU,
                },
                reset_requested: false,
            },
            dataplane: NetDataplane::new(),
        })
    }

    pub fn mac(&self) -> [u8; 6] {
        self.handler.config.mac
    }

    fn disconnect_passt(&mut self) {
        self.passt = None;
        self.dataplane.reset();
    }

    fn rx_ready(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.queues[0].is_ready())
    }

    pub fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.listener, PollFlags::IN));
        if let Some(conn) = &self.conn {
            out.push(PollFd::new(&conn.stream, PollFlags::IN));
            for q in &conn.queues {
                if let Some(kfd) = &q.kick_fd {
                    out.push(PollFd::new(kfd, PollFlags::IN));
                }
            }
        }
        if let Some(passt) = &self.passt {
            let mut flags = PollFlags::empty();
            if self.rx_ready() && self.dataplane.rx_frames.is_empty() {
                flags |= PollFlags::IN;
            }
            if self.dataplane.has_pending_tx() {
                flags |= PollFlags::OUT;
            }
            if !flags.is_empty() {
                out.push(PollFd::new(passt, flags));
            }
        }
    }

    pub fn poll_once(&mut self) -> io::Result<()> {
        // 1. Accept incoming vhost-user-net connection from crosvm.
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(mut old) = self.conn.take() {
                        for q in &mut old.queues {
                            q.reset();
                        }
                    }
                    self.dataplane.rx_frames.clear();
                    self.conn = Some(VhostState::new(stream)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        // 2. Service vhost-user control protocol messages.
        let (alive, reset_requested, rx_ready) = if let Some(conn) = &mut self.conn {
            self.handler.reset_requested = false;
            let alive = match conn.handle_readable(&mut self.handler) {
                Ok(alive) => alive,
                Err(err) => {
                    eprintln!("vhost-net: vhost-user connection error: {err}");
                    false
                }
            };
            if alive {
                for q in &conn.queues {
                    q.drain_kick();
                }
                (true, self.handler.reset_requested, conn.queues[0].is_ready())
            } else {
                (false, false, false)
            }
        } else {
            return Ok(());
        };

        if !alive {
            self.conn = None;
            self.dataplane.rx_frames.clear();
            return Ok(());
        }
        if reset_requested {
            self.dataplane.rx_frames.clear();
        }

        // 3. Pump guest TX -> passt and passt -> guest RX.
        let mut passt_failed = false;
        if let Some(conn) = &mut self.conn {
            let acked = conn.acked_features;
            let (rx_slice, tx_slice) = conn.queues.split_at_mut(1);
            let rx_vq = &mut rx_slice[0];
            let tx_vq = &mut tx_slice[0];

            self.dataplane.drain_guest_tx(&conn.mem, tx_vq, acked)?;
            if let Some(passt) = &mut self.passt
                && let Err(err) = self.dataplane.flush_tx(passt)
            {
                eprintln!("vhost-net: passt write error: {err}");
                passt_failed = true;
            }

            if !passt_failed && rx_ready {
                if self.dataplane.rx_frames.is_empty()
                    && let Some(passt) = &mut self.passt
                    && let Err(err) = self.dataplane.read_passt(passt)
                {
                    eprintln!("vhost-net: passt read error: {err}");
                    passt_failed = true;
                }
                if !passt_failed {
                    self.dataplane.deliver_guest_rx(&conn.mem, rx_vq, acked)?;
                }
            }
        }
        if passt_failed {
            self.disconnect_passt();
        }
        Ok(())
    }
}

impl Drop for VhostNetServer {
    fn drop(&mut self) {
        self.passt = None;
        if let Some(mut child) = self.passt_child.take() {
            let pid = child.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let _ = child.wait();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_pod};
    use crate::vhost::VhostUserMsgHeader;
    use std::fs::File;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::ptr;

    const VRING_DESC_F_WRITE: u16 = 2;

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct TestDesc {
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct TestUsedElem {
        id: u32,
        len: u32,
    }

    fn make_memfd(size: usize) -> OwnedFd {
        let raw = unsafe { libc::memfd_create(c"vhost-net-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0);
        let mut f = unsafe { File::from_raw_fd(raw) };
        f.write_all(&vec![0u8; size]).unwrap();
        f.into()
    }

    fn setup_ring(mem: &GuestMemory, base_off: u64, size: u16) -> SplitVring {
        let hva_base = 0x7f00_0000_0000 + base_off;
        let mut vq = SplitVring::default();
        vq.size = size;
        vq.set_addrs(mem, hva_base, hva_base + 0x2000, hva_base + 0x1000)
            .unwrap();
        vq.enabled = true;
        vq
    }

    fn add_avail(mem: &GuestMemory, ring_gpa: u64, slot: u16, desc_idx: u16, desc: TestDesc) {
        let desc_ptr = mem
            .gpa_to_ptr_mut(ring_gpa + u64::from(desc_idx) * 16, 16)
            .unwrap()
            .cast::<TestDesc>();
        unsafe { ptr::write_volatile(desc_ptr, desc) };
        let avail_entry = mem
            .gpa_to_ptr_mut(ring_gpa + 0x1000 + 4 + u64::from(slot) * 2, 2)
            .unwrap()
            .cast::<u16>();
        unsafe { ptr::write_volatile(avail_entry, desc_idx) };
        let avail_idx = mem
            .gpa_to_ptr_mut(ring_gpa + 0x1000 + 2, 2)
            .unwrap()
            .cast::<u16>();
        unsafe { ptr::write_volatile(avail_idx, slot + 1) };
    }

    fn read_used(mem: &GuestMemory, ring_gpa: u64, slot: u16) -> (u16, TestUsedElem) {
        let used_idx = mem
            .gpa_to_ptr_mut(ring_gpa + 0x2000 + 2, 2)
            .unwrap()
            .cast::<u16>();
        let elem = mem
            .gpa_to_ptr_mut(ring_gpa + 0x2000 + 4 + u64::from(slot) * 8, 8)
            .unwrap()
            .cast::<TestUsedElem>();
        unsafe { (ptr::read_volatile(used_idx), ptr::read_volatile(elem)) }
    }

    #[test]
    fn parse_and_derive_mac() {
        assert_eq!(
            parse_mac("52:54:00:aa:bb:cc").unwrap(),
            [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc]
        );
        assert!(parse_mac("00:00:00:00:00:00").is_err());
        assert!(parse_mac("53:54:00:aa:bb:cc").is_err()); // multicast bit set
        assert!(parse_mac("52:54:00:aa:bb").is_err());
        let m1 = derive_session_mac(Path::new("/tmp/sessions/a"));
        let m2 = derive_session_mac(Path::new("/tmp/sessions/b"));
        assert_eq!(&m1[..3], &[0x52, 0x54, 0x00]);
        assert_ne!(m1, m2);
        assert_eq!(m1, derive_session_mac(Path::new("/tmp/sessions/a")));
    }

    #[test]
    fn vhost_net_handler_exposes_features_and_config() {
        let mut state = VhostState::in_memory();
        let mut handler = NetVhostHandler {
            config: VirtioNetConfig {
                mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
                status: VIRTIO_NET_S_LINK_UP,
                max_virtqueue_pairs: 1,
                mtu: DEFAULT_NET_MTU,
            },
            reset_requested: false,
        };
        let hdr = |request: u32, size: usize| VhostUserMsgHeader {
            request,
            flags: 0x1,
            size: size as u32,
        };

        // FE_GET_FEATURES = 1
        let rep = state
            .dispatch_message(&hdr(1, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        let feats: u64 = read_pod(&rep.payload).unwrap();
        assert_eq!(feats, NET_ADVERTISED_FEATURES);

        // FE_GET_QUEUE_NUM = 17
        let rep = state
            .dispatch_message(&hdr(17, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        let qnum: u64 = read_pod(&rep.payload).unwrap();
        assert_eq!(qnum, 2);

        // FE_GET_CONFIG = 24
        let mut req = Vec::new();
        req.extend_from_slice(&0u32.to_le_bytes()); // offset
        req.extend_from_slice(&12u32.to_le_bytes()); // size
        req.extend_from_slice(&0u32.to_le_bytes()); // flags
        req.resize(24, 0);
        let rep = state
            .dispatch_message(&hdr(24, req.len()), &req, vec![], &mut handler)
            .unwrap()
            .unwrap();
        let cfg: VirtioNetConfig = read_pod(&rep.payload[12..]).unwrap();
        assert_eq!(cfg.mac, [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        assert_eq!(cfg.status, VIRTIO_NET_S_LINK_UP);
        assert_eq!(cfg.mtu, 1500);
    }

    #[test]
    fn tx_and_rx_passt_stream_roundtrip_with_backpressure() {
        let fd = make_memfd(128 * 1024);
        let mem = GuestMemory::from_mmap_regions(&[(
            0x1000_0000,
            128 * 1024,
            0x7f00_0000_0000,
            0,
            fd.as_fd(),
        )])
        .unwrap();

        let mut rx_vq = setup_ring(&mem, 0x0000, 16);
        let mut tx_vq = setup_ring(&mem, 0x4000, 16);
        let acked = NET_ADVERTISED_FEATURES;

        let (mut host_side, mut passt_side) = UnixStream::pair().unwrap();
        host_side.set_nonblocking(true).unwrap();
        passt_side.set_nonblocking(true).unwrap();

        let mut dp = NetDataplane::new();

        // 1. Guest TX: 12-byte virtio_net_hdr_v1 + 60-byte Ethernet frame.
        let tx_frame: Vec<u8> = (0u8..60).collect();
        let tx_gpa = 0x1000_8000u64;
        let tx_ptr = mem.gpa_to_ptr_mut(tx_gpa, 12 + tx_frame.len()).unwrap();
        unsafe {
            ptr::write_bytes(tx_ptr, 0, 12);
            ptr::copy_nonoverlapping(tx_frame.as_ptr(), tx_ptr.add(12), tx_frame.len());
        }
        add_avail(
            &mem,
            0x1000_4000,
            0,
            0,
            TestDesc {
                addr: tx_gpa,
                len: (12 + tx_frame.len()) as u32,
                flags: 0,
                next: 0,
            },
        );
        assert!(dp.drain_guest_tx(&mem, &mut tx_vq, acked).unwrap());
        dp.flush_tx(&mut host_side).unwrap();

        let (used_idx, used_elem) = read_used(&mem, 0x1000_4000, 0);
        assert_eq!(used_idx, 1);
        assert_eq!((used_elem.id, used_elem.len), (0, 0));

        // Verify passt received 4-byte BE length + Ethernet frame.
        let mut wire = [0u8; 64];
        passt_side.read_exact(&mut wire).unwrap();
        assert_eq!(u32::from_be_bytes(wire[..4].try_into().unwrap()), 60);
        assert_eq!(&wire[4..], tx_frame.as_slice());

        // 2. Host RX with split writes and initial empty RX ring (backpressure).
        let rx_frame: Vec<u8> = (100u8..146).collect();
        let mut framed = Vec::new();
        framed.extend_from_slice(&(rx_frame.len() as u32).to_be_bytes());
        framed.extend_from_slice(&rx_frame);
        // Send first 10 bytes, read, then send remainder.
        passt_side.write_all(&framed[..10]).unwrap();
        dp.read_passt(&mut host_side).unwrap();
        assert!(dp.rx_frames.is_empty());

        passt_side.write_all(&framed[10..]).unwrap();
        dp.read_passt(&mut host_side).unwrap();
        assert_eq!(dp.rx_frames.len(), 1);

        // No guest RX descriptors yet -> frame stays buffered.
        assert!(!dp.deliver_guest_rx(&mem, &mut rx_vq, acked).unwrap());
        assert_eq!(dp.rx_frames.len(), 1);

        // Guest posts a 1526-byte RX buffer -> frame is delivered with 12-byte zeroed header.
        let rx_gpa = 0x1000_9000u64;
        add_avail(
            &mem,
            0x1000_0000,
            0,
            0,
            TestDesc {
                addr: rx_gpa,
                len: 1526,
                flags: VRING_DESC_F_WRITE,
                next: 0,
            },
        );
        assert!(dp.deliver_guest_rx(&mem, &mut rx_vq, acked).unwrap());
        assert!(dp.rx_frames.is_empty());

        let (rx_used_idx, rx_used_elem) = read_used(&mem, 0x1000_0000, 0);
        assert_eq!(rx_used_idx, 1);
        assert_eq!(rx_used_elem.id, 0);
        assert_eq!(rx_used_elem.len as usize, 12 + rx_frame.len());

        let mut got = vec![0u8; 12 + rx_frame.len()];
        mem.read_gpa(rx_gpa, &mut got).unwrap();
        assert_eq!(&got[..12], &[0u8; 12]);
        assert_eq!(&got[12..], rx_frame.as_slice());
    }
}
