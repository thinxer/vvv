//! vhost-user wire protocol (`FrontendReq` server + `BackendReq` client).

use crate::pod::{Pod, as_pod_bytes, read_pod};
use crate::vring::{GuestMemory, SplitVring};
use std::io;
use std::mem::{self, size_of};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::ptr;

pub const MAX_ATTACHED_FD_ENTRIES: usize = 32;

const FLAG_VERSION_1: u32 = 0x1;
const FLAG_REPLY: u32 = 0x4;
const FLAG_NEED_REPLY: u32 = 0x8;

// FrontendReq codes (subset used by crosvm's VhostUserFrontend)
const FE_GET_FEATURES: u32 = 1;
const FE_SET_FEATURES: u32 = 2;
const FE_SET_OWNER: u32 = 3;
const FE_RESET_OWNER: u32 = 4;
const FE_SET_MEM_TABLE: u32 = 5;
const FE_SET_LOG_BASE: u32 = 6;
const FE_SET_LOG_FD: u32 = 7;
const FE_SET_VRING_NUM: u32 = 8;
const FE_SET_VRING_ADDR: u32 = 9;
const FE_SET_VRING_BASE: u32 = 10;
const FE_GET_VRING_BASE: u32 = 11;
const FE_SET_VRING_KICK: u32 = 12;
const FE_SET_VRING_CALL: u32 = 13;
const FE_SET_VRING_ERR: u32 = 14;
const FE_GET_PROTOCOL_FEATURES: u32 = 15;
const FE_SET_PROTOCOL_FEATURES: u32 = 16;
const FE_GET_QUEUE_NUM: u32 = 17;
const FE_SET_VRING_ENABLE: u32 = 18;
const FE_SET_BACKEND_REQ_FD: u32 = 21;
const FE_GET_CONFIG: u32 = 24;
const FE_SET_CONFIG: u32 = 25;
const FE_RESET_DEVICE: u32 = 34;
const FE_SET_STATUS: u32 = 39;
const FE_GET_STATUS: u32 = 40;
const FE_GET_SHMEM_CONFIG: u32 = 44;

// BackendReq codes
const BE_CONFIG_CHANGE_MSG: u32 = 2;
const BE_SHMEM_MAP: u32 = 9;
const BE_SHMEM_UNMAP: u32 = 10;

// VirtIO feature bits shared by vhost-user backends.
pub const VHOST_USER_F_PROTOCOL_FEATURES: u32 = 30;
pub const VIRTIO_F_VERSION_1: u32 = 32;

// Protocol feature bits
pub const PROTO_MQ: u64 = 0x0000_0001;
pub const PROTO_REPLY_ACK: u64 = 0x0000_0008;
pub const PROTO_BACKEND_REQ: u64 = 0x0000_0020;
pub const PROTO_CONFIG: u64 = 0x0000_0200;
pub const PROTO_RESET_DEVICE: u64 = 0x0000_2000;
pub const PROTO_SHMEM: u64 = 0x0040_0000;

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VhostUserMsgHeader {
    pub request: u32,
    pub flags: u32,
    pub size: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserU64 {
    value: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserMemory {
    num_regions: u32,
    padding1: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserMemoryRegion {
    guest_phys_addr: u64,
    memory_size: u64,
    user_addr: u64,
    mmap_offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserVringState {
    index: u32,
    num: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserVringAddr {
    index: u32,
    flags: u32,
    descriptor: u64,
    used: u64,
    available: u64,
    log: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserConfig {
    offset: u32,
    size: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
struct VhostUserShMemConfig {
    nregions: u32,
    padding: u32,
    sizes: [u64; 256],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
struct VhostUserMMap {
    shmid: u8,
    padding: [u8; 7],
    fd_offset: u64,
    shm_offset: u64,
    len: u64,
    flags: u64,
}

unsafe impl Pod for VhostUserMsgHeader {}
unsafe impl Pod for VhostUserU64 {}
unsafe impl Pod for VhostUserMemory {}
unsafe impl Pod for VhostUserMemoryRegion {}
unsafe impl Pod for VhostUserVringState {}
unsafe impl Pod for VhostUserVringAddr {}
unsafe impl Pod for VhostUserConfig {}
unsafe impl Pod for VhostUserShMemConfig {}
unsafe impl Pod for VhostUserMMap {}

#[repr(C)]
union CmsgFds {
    align: libc::cmsghdr,
    bytes: [u8; 256],
}

fn recv_exact_with_fds(
    fd: BorrowedFd<'_>,
    buf: &mut [u8],
    allow_eof_at_zero: bool,
) -> io::Result<Option<Vec<OwnedFd>>> {
    let mut read = 0usize;
    let mut fds = Vec::new();
    while read < buf.len() {
        let mut iov = libc::iovec {
            iov_base: buf[read..].as_mut_ptr().cast(),
            iov_len: buf.len() - read,
        };
        let mut cbuf = CmsgFds { bytes: [0; 256] };
        let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = unsafe { cbuf.bytes.as_mut_ptr().cast() };
        hdr.msg_controllen = mem::size_of::<CmsgFds>() as _;

        let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock && read > 0 {
                // Wait briefly until socket is readable since header/body are partially read.
                let mut pfd = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, -1) };
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            if read == 0 && allow_eof_at_zero {
                return Ok(None);
            }
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }

        // Collect received SCM_RIGHTS FDs.
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&hdr) };
        while !cmsg.is_null() {
            unsafe {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                {
                    let data_len = (*cmsg).cmsg_len as usize
                        - libc::CMSG_LEN(0) as usize;
                    let count = data_len / size_of::<RawFd>();
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    for i in 0..count {
                        let mut raw: RawFd = -1;
                        ptr::copy_nonoverlapping(
                            data_ptr.add(i * size_of::<RawFd>()),
                            (&mut raw as *mut RawFd).cast(),
                            size_of::<RawFd>(),
                        );
                        if raw >= 0 {
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
            }
        }
        if hdr.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "vhost-user SCM_RIGHTS truncated",
            ));
        }
        read += n as usize;
    }
    Ok(Some(fds))
}

fn recv_message(fd: BorrowedFd<'_>) -> io::Result<Option<(VhostUserMsgHeader, Vec<u8>, Vec<OwnedFd>)>> {
    let mut hdr_bytes = [0u8; size_of::<VhostUserMsgHeader>()];
    let Some(mut fds) = recv_exact_with_fds(fd, &mut hdr_bytes, true)? else {
        return Ok(None);
    };
    let hdr: VhostUserMsgHeader = read_pod(&hdr_bytes).unwrap();
    if hdr.flags & 0x3 != FLAG_VERSION_1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid vhost-user header flags {:#x}", hdr.flags),
        ));
    }
    if hdr.size as usize > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("oversized vhost-user message {}", hdr.size),
        ));
    }
    let mut payload = vec![0u8; hdr.size as usize];
    if !payload.is_empty() {
        let extra = recv_exact_with_fds(fd, &mut payload, false)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        fds.extend(extra);
    }
    Ok(Some((hdr, payload, fds)))
}

fn send_message(
    fd: BorrowedFd<'_>,
    request: u32,
    flags: u32,
    payload: &[u8],
    fds: &[RawFd],
) -> io::Result<()> {
    let hdr = VhostUserMsgHeader {
        request,
        flags,
        size: payload.len() as u32,
    };
    let mut full = Vec::with_capacity(size_of::<VhostUserMsgHeader>() + payload.len());
    full.extend_from_slice(as_pod_bytes(&hdr));
    full.extend_from_slice(payload);

    let mut offset = 0usize;
    let mut fds_sent = false;
    while offset < full.len() {
        let slice = &full[offset..];
        let mut iov = libc::iovec {
            iov_base: slice.as_ptr().cast_mut().cast(),
            iov_len: slice.len(),
        };
        let mut cbuf = CmsgFds { bytes: [0; 256] };
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;

        if !fds_sent && !fds.is_empty() {
            let data_bytes = fds.len() * size_of::<RawFd>();
            let space = unsafe { libc::CMSG_SPACE(data_bytes as u32) as usize };
            if space > mem::size_of::<CmsgFds>() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many FDs"));
            }
            msg.msg_control = unsafe { cbuf.bytes.as_mut_ptr().cast() };
            msg.msg_controllen = space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(data_bytes as u32) as _;
                ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    data_bytes,
                );
            }
        }

        let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut pfd = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, -1) };
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        offset += n as usize;
        fds_sent = true;
    }
    Ok(())
}

pub trait BackendReq {
    fn shmem_map(
        &self,
        shmid: u8,
        shm_offset: u64,
        len: u64,
        fd: BorrowedFd<'_>,
        writable: bool,
    ) -> io::Result<()>;

    fn shmem_unmap(&self, shmid: u8, shm_offset: u64, len: u64) -> io::Result<()>;

    fn config_change(&self) -> io::Result<()>;
}

/// Synchronous client on the `SET_BACKEND_REQ_FD` Unix socket.
pub struct BackendReqClient {
    stream: UnixStream,
    reply_ack: bool,
}

impl BackendReqClient {
    fn wait_ack(&self, req: u32) -> io::Result<()> {
        let Some((hdr, payload, _fds)) = recv_message(borrow_stream(&self.stream))? else {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        };
        if hdr.flags & FLAG_REPLY == 0 || hdr.request != req {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected backend reply {} flags {:#x}", hdr.request, hdr.flags),
            ));
        }
        let ack: VhostUserU64 = read_pod(&payload)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short reply ack"))?;
        if ack.value != 0 {
            return Err(io::Error::other(format!(
                "backend request {req} failed with {}",
                ack.value as i64
            )));
        }
        Ok(())
    }
}

impl BackendReq for BackendReqClient {
    fn shmem_map(
        &self,
        shmid: u8,
        shm_offset: u64,
        len: u64,
        fd: BorrowedFd<'_>,
        writable: bool,
    ) -> io::Result<()> {
        let msg = VhostUserMMap {
            shmid,
            padding: [0; 7],
            fd_offset: 0,
            shm_offset,
            len,
            flags: if writable { 1 } else { 0 },
        };
        let need_reply = if self.reply_ack { FLAG_NEED_REPLY } else { 0 };
        send_message(
            borrow_stream(&self.stream),
            BE_SHMEM_MAP,
            FLAG_VERSION_1 | need_reply,
            as_pod_bytes(&msg),
            &[fd.as_raw_fd()],
        )?;
        if self.reply_ack {
            self.wait_ack(BE_SHMEM_MAP)?;
        }
        Ok(())
    }

    fn shmem_unmap(&self, shmid: u8, shm_offset: u64, len: u64) -> io::Result<()> {
        let msg = VhostUserMMap {
            shmid,
            padding: [0; 7],
            fd_offset: 0,
            shm_offset,
            len,
            flags: 0,
        };
        let need_reply = if self.reply_ack { FLAG_NEED_REPLY } else { 0 };
        send_message(
            borrow_stream(&self.stream),
            BE_SHMEM_UNMAP,
            FLAG_VERSION_1 | need_reply,
            as_pod_bytes(&msg),
            &[],
        )?;
        if self.reply_ack {
            self.wait_ack(BE_SHMEM_UNMAP)?;
        }
        Ok(())
    }

    fn config_change(&self) -> io::Result<()> {
        let need_reply = if self.reply_ack { FLAG_NEED_REPLY } else { 0 };
        send_message(
            borrow_stream(&self.stream),
            BE_CONFIG_CHANGE_MSG,
            FLAG_VERSION_1 | need_reply,
            &[],
            &[],
        )?;
        if self.reply_ack {
            self.wait_ack(BE_CONFIG_CHANGE_MSG)?;
        }
        Ok(())
    }
}

/// Shared Unix-socket listener, active connection, and cleanup for vhost-user device servers.
pub struct VhostServer {
    sock_path: std::path::PathBuf,
    pub listener: std::os::unix::net::UnixListener,
    pub conn: Option<VhostState>,
}

impl VhostServer {
    pub fn bind(sock_path: std::path::PathBuf) -> io::Result<Self> {
        let _ = std::fs::remove_file(&sock_path);
        let listener = std::os::unix::net::UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            sock_path,
            listener,
            conn: None,
        })
    }

    /// Accepts all pending connections, replacing `self.conn` with the latest one.
    /// Calls `on_replace(old_conn)` before installing each newly accepted connection.
    pub fn accept_latest(
        &mut self,
        num_queues: usize,
        mut on_replace: impl FnMut(Option<VhostState>) -> io::Result<()>,
    ) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let old = self.conn.take();
                    on_replace(old)?;
                    self.conn = Some(VhostState::new(stream, num_queues)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Appends raw file descriptors (listener, active stream, kick eventfds) to `out` for `poll(2)`.
    pub fn push_raw_poll_fds(&self, out: &mut Vec<libc::pollfd>) {
        let add = |out: &mut Vec<libc::pollfd>, fd: RawFd| {
            out.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        };
        add(out, self.listener.as_raw_fd());
        if let Some(conn) = &self.conn {
            add(out, conn.stream.as_raw_fd());
            for q in &conn.queues {
                if let Some(kfd) = &q.kick_fd {
                    add(out, kfd.as_raw_fd());
                }
            }
        }
    }

    /// Polls `fds` for up to `timeout_ms` ms, treating `EINTR` as a normal wakeup.
    pub fn poll_raw(fds: &mut [libc::pollfd], timeout_ms: i32) -> io::Result<()> {
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for VhostServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

fn borrow_stream(s: &UnixStream) -> BorrowedFd<'_> {
    use std::os::fd::AsFd;
    s.as_fd()
}

pub trait VhostHandler {
    fn advertised_features(&self) -> u64;
    fn protocol_features(&self) -> u64;
    fn queue_num(&self) -> u64;
    fn read_config(&self, offset: u32, dst: &mut [u8]);
    fn write_config(&mut self, _offset: u32, _data: &[u8]) {}
    /// Optional shared memory BAR region `(shmid, size)` for `FE_GET_SHMEM_CONFIG`.
    fn shmem_region(&self) -> Option<(u8, u64)> {
        None
    }
    fn reset(&mut self, backend_req: Option<&dyn BackendReq>);
    /// Called before guest memory regions are unmapped/replaced by `FE_SET_MEM_TABLE`.
    fn on_mem_table_changed(&mut self) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VhostReply {
    pub hdr: VhostUserMsgHeader,
    pub payload: Vec<u8>,
}

pub struct VhostState<S = UnixStream> {
    pub stream: S,
    pub mem: GuestMemory,
    pub queues: Vec<SplitVring>,
    pub acked_features: u64,
    pub protocol_features: u64,
    pub backend_req: Option<BackendReqClient>,
    pub device_status: u64,
}

impl VhostState<()> {
    pub fn in_memory(num_queues: usize) -> Self {
        Self {
            stream: (),
            mem: GuestMemory::default(),
            queues: (0..num_queues).map(|_| SplitVring::default()).collect(),
            acked_features: 0,
            protocol_features: 0,
            backend_req: None,
            device_status: 0,
        }
    }
}

impl<S> VhostState<S> {
    pub fn reply_ack_enabled(&self) -> bool {
        self.protocol_features & PROTO_REPLY_ACK != 0
    }

    pub fn backend_req(&self) -> Option<&dyn BackendReq> {
        self.backend_req.as_ref().map(|c| c as &dyn BackendReq)
    }

    fn dispatch_inner(
        &mut self,
        hdr: &VhostUserMsgHeader,
        payload: &[u8],
        mut fds: Vec<OwnedFd>,
        handler: &mut dyn VhostHandler,
    ) -> io::Result<Option<Vec<u8>>> {
        match hdr.request {
            FE_GET_FEATURES => {
                let rep = VhostUserU64 {
                    value: handler.advertised_features(),
                };
                Ok(Some(as_pod_bytes(&rep).to_vec()))
            }
            FE_SET_FEATURES => {
                let req: VhostUserU64 = read_pod(payload).ok_or_else(invalid_msg)?;
                self.acked_features = req.value & handler.advertised_features();
                Ok(None)
            }
            FE_GET_PROTOCOL_FEATURES => {
                let rep = VhostUserU64 {
                    value: handler.protocol_features(),
                };
                Ok(Some(as_pod_bytes(&rep).to_vec()))
            }
            FE_SET_PROTOCOL_FEATURES => {
                let req: VhostUserU64 = read_pod(payload).ok_or_else(invalid_msg)?;
                self.protocol_features = req.value & handler.protocol_features();
                let reply_ack = self.reply_ack_enabled();
                if let Some(client) = &mut self.backend_req {
                    client.reply_ack = reply_ack;
                }
                Ok(None)
            }
            FE_SET_OWNER | FE_RESET_OWNER | FE_SET_LOG_BASE | FE_SET_LOG_FD => Ok(None),
            FE_GET_QUEUE_NUM => {
                let rep = VhostUserU64 {
                    value: handler.queue_num(),
                };
                Ok(Some(as_pod_bytes(&rep).to_vec()))
            }
            FE_SET_MEM_TABLE => {
                let tbl: VhostUserMemory = read_pod(payload).ok_or_else(invalid_msg)?;
                let count = tbl.num_regions as usize;
                let reg_off = size_of::<VhostUserMemory>();
                let expected_len = reg_off + count * size_of::<VhostUserMemoryRegion>();
                if count == 0
                    || count > MAX_ATTACHED_FD_ENTRIES
                    || payload.len() < expected_len
                    || fds.len() != count
                {
                    return Err(invalid_msg());
                }
                let mut specs = Vec::with_capacity(count);
                for (i, fd) in fds.iter().enumerate() {
                    let start = reg_off + i * size_of::<VhostUserMemoryRegion>();
                    let reg: VhostUserMemoryRegion =
                        read_pod(&payload[start..]).ok_or_else(invalid_msg)?;
                    specs.push((
                        reg.guest_phys_addr,
                        reg.memory_size,
                        reg.user_addr,
                        reg.mmap_offset,
                        std::os::fd::AsFd::as_fd(fd),
                    ));
                }
                let new_mem = GuestMemory::from_mmap_regions(&specs)?;
                handler.on_mem_table_changed();
                for q in &mut self.queues {
                    if let Err(err) = q.resolve_ptrs(&new_mem) {
                        for q2 in &mut self.queues {
                            q2.reset();
                        }
                        return Err(err);
                    }
                }
                self.mem = new_mem;
                Ok(None)
            }
            FE_SET_VRING_NUM => {
                let st: VhostUserVringState = read_pod(payload).ok_or_else(invalid_msg)?;
                let q = self.queue_mut(st.index)?;
                q.set_size(u16::try_from(st.num).map_err(|_| invalid_msg())?)?;
                Ok(None)
            }
            FE_SET_VRING_ADDR => {
                let addr: VhostUserVringAddr = read_pod(payload).ok_or_else(invalid_msg)?;
                let mem = &self.mem;
                let q = self
                    .queues
                    .get_mut(addr.index as usize)
                    .ok_or_else(invalid_msg)?;
                q.set_addrs(mem, addr.descriptor, addr.used, addr.available)?;
                Ok(None)
            }
            FE_SET_VRING_BASE => {
                let st: VhostUserVringState = read_pod(payload).ok_or_else(invalid_msg)?;
                let q = self.queue_mut(st.index)?;
                q.next_avail = st.num as u16;
                Ok(None)
            }
            FE_GET_VRING_BASE => {
                let st: VhostUserVringState = read_pod(payload).ok_or_else(invalid_msg)?;
                let q = self.queue_mut(st.index)?;
                q.enabled = false;
                let base = q.next_avail;
                let rep = VhostUserVringState {
                    index: st.index,
                    num: u32::from(base),
                };
                Ok(Some(as_pod_bytes(&rep).to_vec()))
            }
            FE_SET_VRING_KICK => {
                let u: VhostUserU64 = read_pod(payload).ok_or_else(invalid_msg)?;
                let idx = (u.value & 0xff) as u32;
                let nofd = (u.value & 0x100) != 0;
                let q = self.queue_mut(idx)?;
                q.kick_fd = if nofd { None } else { fds.drain(..).next() };
                Ok(None)
            }
            FE_SET_VRING_CALL => {
                let u: VhostUserU64 = read_pod(payload).ok_or_else(invalid_msg)?;
                let idx = (u.value & 0xff) as u32;
                let nofd = (u.value & 0x100) != 0;
                let q = self.queue_mut(idx)?;
                q.call_fd = if nofd { None } else { fds.drain(..).next() };
                Ok(None)
            }
            FE_SET_VRING_ERR => Ok(None),
            FE_SET_VRING_ENABLE => {
                let st: VhostUserVringState = read_pod(payload).ok_or_else(invalid_msg)?;
                let q = self.queue_mut(st.index)?;
                q.enabled = st.num != 0;
                Ok(None)
            }
            FE_SET_BACKEND_REQ_FD => {
                let fd = fds.drain(..).next().ok_or_else(invalid_msg)?;
                let stream = UnixStream::from(fd);
                self.backend_req = Some(BackendReqClient {
                    stream,
                    reply_ack: self.reply_ack_enabled(),
                });
                Ok(None)
            }
            FE_GET_CONFIG => {
                let req_cfg: VhostUserConfig = read_pod(payload).ok_or_else(invalid_msg)?;
                let size = req_cfg.size as usize;
                if size > 4096 {
                    return Err(invalid_msg());
                }
                let mut out = vec![0u8; size_of::<VhostUserConfig>() + size];
                out[..size_of::<VhostUserConfig>()].copy_from_slice(as_pod_bytes(&req_cfg));
                handler.read_config(req_cfg.offset, &mut out[size_of::<VhostUserConfig>()..]);
                Ok(Some(out))
            }
            FE_SET_CONFIG => {
                let req_cfg: VhostUserConfig = read_pod(payload).ok_or_else(invalid_msg)?;
                let data = payload
                    .get(size_of::<VhostUserConfig>()..)
                    .unwrap_or(&[]);
                handler.write_config(req_cfg.offset, data);
                Ok(None)
            }
            FE_RESET_DEVICE => {
                let req = self.backend_req.as_ref().map(|c| c as &dyn BackendReq);
                handler.reset(req);
                for q in &mut self.queues {
                    q.reset();
                }
                Ok(None)
            }
            FE_SET_STATUS => {
                let req: VhostUserU64 = read_pod(payload).ok_or_else(invalid_msg)?;
                self.device_status = req.value;
                Ok(None)
            }
            FE_GET_STATUS => {
                let rep = VhostUserU64 {
                    value: self.device_status,
                };
                Ok(Some(as_pod_bytes(&rep).to_vec()))
            }
            FE_GET_SHMEM_CONFIG => {
                let mut sizes = [0u64; 256];
                let nregions = if let Some((shmid, size)) = handler.shmem_region() {
                    sizes[usize::from(shmid)] = size;
                    1
                } else {
                    0
                };
                let cfg = VhostUserShMemConfig {
                    nregions,
                    padding: 0,
                    sizes,
                };
                Ok(Some(as_pod_bytes(&cfg).to_vec()))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported vhost-user request {other}"),
            )),
        }
    }

    pub fn dispatch_message(
        &mut self,
        hdr: &VhostUserMsgHeader,
        payload: &[u8],
        fds: Vec<OwnedFd>,
        handler: &mut dyn VhostHandler,
    ) -> io::Result<Option<VhostReply>> {
        let out = self.dispatch_inner(hdr, payload, fds, handler)?;
        let need_reply = self.reply_ack_enabled() && (hdr.flags & FLAG_NEED_REPLY != 0);
        let reply_bytes = match out {
            Some(bytes) => Some(bytes),
            None if need_reply => Some(as_pod_bytes(&VhostUserU64 { value: 0 }).to_vec()),
            None => None,
        };
        Ok(reply_bytes.map(|payload| VhostReply {
            hdr: VhostUserMsgHeader {
                request: hdr.request,
                flags: FLAG_VERSION_1 | FLAG_REPLY,
                size: payload.len() as u32,
            },
            payload,
        }))
    }

    fn queue_mut(&mut self, index: u32) -> io::Result<&mut SplitVring> {
        self.queues
            .get_mut(index as usize)
            .ok_or_else(invalid_msg)
    }
}

impl VhostState<UnixStream> {
    pub fn new(stream: UnixStream, num_queues: usize) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            mem: GuestMemory::default(),
            queues: (0..num_queues).map(|_| SplitVring::default()).collect(),
            acked_features: 0,
            protocol_features: 0,
            backend_req: None,
            device_status: 0,
        })
    }

    /// Process all immediately pending vhost-user requests; returns `Ok(false)` on clean EOF.
    pub fn handle_readable(&mut self, handler: &mut impl VhostHandler) -> io::Result<bool> {
        loop {
            let mut pfd = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
            if ready < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if ready == 0 {
                return Ok(true);
            }

            let Some((hdr, payload, fds)) = recv_message(borrow_stream(&self.stream))? else {
                return Ok(false);
            };
            match self.dispatch_message(&hdr, &payload, fds, handler) {
                Ok(Some(rep)) => self.send_reply(rep.hdr.request, &rep.payload)?,
                Ok(None) => {}
                Err(err) => {
                    if self.reply_ack_enabled() && (hdr.flags & FLAG_NEED_REPLY != 0) {
                        let rep = VhostUserU64 {
                            value: (-libc::EINVAL as i64) as u64,
                        };
                        let _ = self.send_reply(hdr.request, as_pod_bytes(&rep));
                    }
                    return Err(err);
                }
            }
        }
    }

    fn send_reply(&self, request: u32, payload: &[u8]) -> io::Result<()> {
        send_message(
            borrow_stream(&self.stream),
            request,
            FLAG_VERSION_1 | FLAG_REPLY,
            payload,
            &[],
        )
    }
}

fn invalid_msg() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid vhost-user message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::FromRawFd;

    const TEST_NUM_QUEUES: usize = 2;
    const TEST_SHMEM_ID: u8 = 1;
    const TEST_SHMEM_SIZE: u64 = 1u64 << 33;
    const TEST_PROTOCOL_FEATURES: u64 =
        PROTO_MQ | PROTO_REPLY_ACK | PROTO_BACKEND_REQ | PROTO_CONFIG | PROTO_RESET_DEVICE | PROTO_SHMEM;
    const TEST_FEATURES: u64 = (1u64 << 0)
        | (1u64 << 1)
        | (1u64 << VHOST_USER_F_PROTOCOL_FEATURES)
        | (1u64 << VIRTIO_F_VERSION_1);

    #[repr(C)]
    #[derive(Copy, Clone, Debug, Default)]
    struct DummyConfig {
        events_read: u32,
        events_clear: u32,
        num_scanouts: u32,
        num_capsets: u32,
    }
    unsafe impl Pod for DummyConfig {}

    struct DummyHandler {
        events_read: u32,
        reset_called: bool,
    }

    impl VhostHandler for DummyHandler {
        fn advertised_features(&self) -> u64 {
            TEST_FEATURES
        }
        fn protocol_features(&self) -> u64 {
            TEST_PROTOCOL_FEATURES
        }
        fn queue_num(&self) -> u64 {
            TEST_NUM_QUEUES as u64
        }
        fn read_config(&self, offset: u32, dst: &mut [u8]) {
            let cfg = DummyConfig {
                events_read: self.events_read,
                events_clear: 0,
                num_scanouts: 1,
                num_capsets: 1,
            };
            crate::pod::read_pod_slice(&cfg, offset, dst);
        }
        fn write_config(&mut self, offset: u32, data: &[u8]) {
            // DummyConfig bytes 4..8 are `events_clear` (W1C into `events_read`).
            let mut clear_bytes = [0u8; 4];
            let mut any_clear = false;
            for (i, &b) in data.iter().enumerate() {
                let cfg_off = offset as usize + i;
                if (4..8).contains(&cfg_off) {
                    clear_bytes[cfg_off - 4] = b;
                    any_clear = true;
                }
            }
            if any_clear {
                self.events_read &= !u32::from_le_bytes(clear_bytes);
            }
        }
        fn shmem_region(&self) -> Option<(u8, u64)> {
            Some((TEST_SHMEM_ID, TEST_SHMEM_SIZE))
        }
        fn reset(&mut self, _backend_req: Option<&dyn BackendReq>) {
            self.reset_called = true;
        }
    }

    #[test]
    fn sans_io_vhost_dispatch_covers_features_vrings_config_and_reply_ack() {
        let mut state = VhostState::in_memory(TEST_NUM_QUEUES);
        state.mem = GuestMemory::from_in_memory_regions(&[(
            0x1000_0000,
            65536,
            0x7f00_0000_0000,
        )])
        .unwrap();
        let mut handler = DummyHandler {
            events_read: 0b101,
            reset_called: false,
        };
        let hdr = |request: u32, flags: u32, size: usize| VhostUserMsgHeader {
            request,
            flags,
            size: size as u32,
        };

        let rep = state
            .dispatch_message(&hdr(FE_GET_FEATURES, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        assert_eq!(rep.hdr.request, FE_GET_FEATURES);
        assert_eq!(rep.hdr.flags, FLAG_VERSION_1 | FLAG_REPLY);
        let feats: VhostUserU64 = read_pod(&rep.payload).unwrap();
        assert_eq!(feats.value, TEST_FEATURES);

        assert!(
            state
                .dispatch_message(
                    &hdr(FE_SET_FEATURES, FLAG_VERSION_1, 8),
                    as_pod_bytes(&VhostUserU64 {
                        value: feats.value | (1 << 60),
                    }),
                    vec![],
                    &mut handler,
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(state.acked_features, feats.value);

        // Enable PROTO_REPLY_ACK with FLAG_NEED_REPLY -> replies immediately with 0-ack.
        let rep = state
            .dispatch_message(
                &hdr(FE_SET_PROTOCOL_FEATURES, FLAG_VERSION_1 | FLAG_NEED_REPLY, 8),
                as_pod_bytes(&VhostUserU64 {
                    value: TEST_PROTOCOL_FEATURES,
                }),
                vec![],
                &mut handler,
            )
            .unwrap()
            .unwrap();
        assert_eq!(rep.hdr.request, FE_SET_PROTOCOL_FEATURES);
        assert_eq!(read_pod::<VhostUserU64>(&rep.payload).unwrap().value, 0);
        assert!(state.reply_ack_enabled());

        let rep = state
            .dispatch_message(
                &hdr(FE_SET_STATUS, FLAG_VERSION_1 | FLAG_NEED_REPLY, 8),
                as_pod_bytes(&VhostUserU64 { value: 0x0f }),
                vec![],
                &mut handler,
            )
            .unwrap()
            .unwrap();
        assert_eq!(read_pod::<VhostUserU64>(&rep.payload).unwrap().value, 0);

        let rep = state
            .dispatch_message(&hdr(FE_GET_STATUS, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        assert_eq!(read_pod::<VhostUserU64>(&rep.payload).unwrap().value, 0x0f);

        let rep = state
            .dispatch_message(&hdr(FE_GET_QUEUE_NUM, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        assert_eq!(
            read_pod::<VhostUserU64>(&rep.payload).unwrap().value,
            TEST_NUM_QUEUES as u64
        );

        let rep = state
            .dispatch_message(&hdr(FE_GET_SHMEM_CONFIG, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
            .unwrap()
            .unwrap();
        let shmem: VhostUserShMemConfig = read_pod(&rep.payload).unwrap();
        assert_eq!(shmem.nregions, 1);
        assert_eq!(
            shmem.sizes[usize::from(TEST_SHMEM_ID)],
            TEST_SHMEM_SIZE
        );

        // Configure vring 0 via NUM, ADDR, BASE, ENABLE, then GET_VRING_BASE disables and returns base.
        assert!(
            state
                .dispatch_message(
                    &hdr(FE_SET_VRING_NUM, FLAG_VERSION_1, 8),
                    as_pod_bytes(&VhostUserVringState { index: 0, num: 16 }),
                    vec![],
                    &mut handler,
                )
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .dispatch_message(
                    &hdr(FE_SET_VRING_ADDR, FLAG_VERSION_1, size_of::<VhostUserVringAddr>()),
                    as_pod_bytes(&VhostUserVringAddr {
                        index: 0,
                        flags: 0,
                        descriptor: 0x7f00_0000_0000,
                        used: 0x7f00_0000_2000,
                        available: 0x7f00_0000_1000,
                        log: 0,
                    }),
                    vec![],
                    &mut handler,
                )
                .unwrap()
                .is_none()
        );
        state
            .dispatch_message(
                &hdr(FE_SET_VRING_BASE, FLAG_VERSION_1, 8),
                as_pod_bytes(&VhostUserVringState { index: 0, num: 7 }),
                vec![],
                &mut handler,
            )
            .unwrap();
        state
            .dispatch_message(
                &hdr(FE_SET_VRING_ENABLE, FLAG_VERSION_1, 8),
                as_pod_bytes(&VhostUserVringState { index: 0, num: 1 }),
                vec![],
                &mut handler,
            )
            .unwrap();
        assert!(state.queues[0].is_ready());

        let rep = state
            .dispatch_message(
                &hdr(FE_GET_VRING_BASE, FLAG_VERSION_1, 8),
                as_pod_bytes(&VhostUserVringState { index: 0, num: 0 }),
                vec![],
                &mut handler,
            )
            .unwrap()
            .unwrap();
        let got_base: VhostUserVringState = read_pod(&rep.payload).unwrap();
        assert_eq!((got_base.index, got_base.num), (0, 7));
        assert!(!state.queues[0].enabled);

        // GET_CONFIG / SET_CONFIG / RESET_DEVICE / unsupported request
        let mut get_cfg = Vec::from(as_pod_bytes(&VhostUserConfig {
            offset: 0,
            size: 16,
            flags: 0,
        }));
        get_cfg.resize(12 + 16, 0);
        let rep = state
            .dispatch_message(&hdr(FE_GET_CONFIG, FLAG_VERSION_1, get_cfg.len()), &get_cfg, vec![], &mut handler)
            .unwrap()
            .unwrap();
        assert_eq!(read_pod::<DummyConfig>(&rep.payload[12..]).unwrap().events_read, 0b101);

        let mut clr_cfg = Vec::from(as_pod_bytes(&VhostUserConfig {
            offset: 4,
            size: 4,
            flags: 0,
        }));
        clr_cfg.extend_from_slice(&0b100u32.to_le_bytes());
        state
            .dispatch_message(&hdr(FE_SET_CONFIG, FLAG_VERSION_1, clr_cfg.len()), &clr_cfg, vec![], &mut handler)
            .unwrap();
        assert_eq!(handler.events_read, 0b001);

        state
            .dispatch_message(&hdr(FE_RESET_DEVICE, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
            .unwrap();
        assert!(handler.reset_called);
        assert_eq!(state.queues[0].size(), 16);
        assert_eq!(state.queues[0].desc_addr, 0);

        // SET_MEM_TABLE without FDs and unsupported request return errors.
        assert!(
            state
                .dispatch_message(
                    &hdr(FE_SET_MEM_TABLE, FLAG_VERSION_1, 8),
                    as_pod_bytes(&VhostUserMemory {
                        num_regions: 1,
                        padding1: 0,
                    }),
                    vec![],
                    &mut handler,
                )
                .is_err()
        );
        assert!(
            state
                .dispatch_message(&hdr(999, FLAG_VERSION_1, 0), &[], vec![], &mut handler)
                .is_err()
        );
    }

    #[test]
    fn vhost_config_shmem_and_backend_req_roundtrip() {
        let (fe, be) = UnixStream::pair().unwrap();
        let mut state = VhostState::new(be, TEST_NUM_QUEUES).unwrap();
        let mut handler = DummyHandler {
            events_read: 0x3,
            reset_called: false,
        };

        // Negotiate protocol features & query SHMEM + CONFIG.
        let fe_fd = unsafe { BorrowedFd::borrow_raw(fe.as_raw_fd()) };
        send_message(fe_fd, FE_GET_PROTOCOL_FEATURES, FLAG_VERSION_1, &[], &[]).unwrap();
        assert!(state.handle_readable(&mut handler).unwrap());
        let (hdr, payload, _) = recv_message(fe_fd).unwrap().unwrap();
        assert_eq!(hdr.request, FE_GET_PROTOCOL_FEATURES);
        let pfeats: VhostUserU64 = read_pod(&payload).unwrap();
        assert_ne!(pfeats.value & PROTO_SHMEM, 0);

        send_message(
            fe_fd,
            FE_SET_PROTOCOL_FEATURES,
            FLAG_VERSION_1 | FLAG_NEED_REPLY,
            as_pod_bytes(&VhostUserU64 {
                value: TEST_PROTOCOL_FEATURES,
            }),
            &[],
        )
        .unwrap();
        assert!(state.handle_readable(&mut handler).unwrap());
        let (hdr, _, _) = recv_message(fe_fd).unwrap().unwrap();
        assert_eq!(hdr.request, FE_SET_PROTOCOL_FEATURES);

        send_message(fe_fd, FE_GET_SHMEM_CONFIG, FLAG_VERSION_1, &[], &[]).unwrap();
        assert!(state.handle_readable(&mut handler).unwrap());
        let (_, payload, _) = recv_message(fe_fd).unwrap().unwrap();
        let shmem: VhostUserShMemConfig = read_pod(&payload).unwrap();
        assert_eq!(shmem.nregions, 1);
        assert_eq!(
            shmem.sizes[usize::from(TEST_SHMEM_ID)],
            TEST_SHMEM_SIZE
        );

        let req_cfg = VhostUserConfig {
            offset: 0,
            size: 16,
            flags: 1,
        };
        let mut cfg_req_bytes = Vec::from(as_pod_bytes(&req_cfg));
        cfg_req_bytes.resize(12 + 16, 0);
        send_message(fe_fd, FE_GET_CONFIG, FLAG_VERSION_1, &cfg_req_bytes, &[]).unwrap();
        assert!(state.handle_readable(&mut handler).unwrap());
        let (_, payload, _) = recv_message(fe_fd).unwrap().unwrap();
        let cfg: DummyConfig = read_pod(&payload[12..]).unwrap();
        assert_eq!(cfg.events_read, 0x3);
        assert_eq!(cfg.num_capsets, 1);

        // SET_CONFIG writes events_clear = 1 at offset 4.
        let set_cfg = VhostUserConfig {
            offset: 4,
            size: 4,
            flags: 0,
        };
        let mut set_bytes = Vec::from(as_pod_bytes(&set_cfg));
        set_bytes.extend_from_slice(&1u32.to_le_bytes());
        send_message(fe_fd, FE_SET_CONFIG, FLAG_VERSION_1, &set_bytes, &[]).unwrap();
        assert!(state.handle_readable(&mut handler).unwrap());
        assert_eq!(handler.events_read, 0x2);

        // BackendReq SHMEM_MAP with REPLY_ACK.
        let (be_req_fe, be_req_be) = UnixStream::pair().unwrap();
        send_message(
            fe_fd,
            FE_SET_BACKEND_REQ_FD,
            FLAG_VERSION_1,
            &[],
            &[be_req_be.as_raw_fd()],
        )
        .unwrap();
        drop(be_req_be);
        assert!(state.handle_readable(&mut handler).unwrap());

        let mfd_raw = unsafe { libc::memfd_create(c"shm-test".as_ptr(), libc::MFD_CLOEXEC) };
        let mut mfd_file = unsafe { File::from_raw_fd(mfd_raw) };
        mfd_file.write_all(&[0u8; 4096]).unwrap();
        let mfd: OwnedFd = mfd_file.into();

        let map_thread = std::thread::spawn(move || {
            let sfd = unsafe { BorrowedFd::borrow_raw(be_req_fe.as_raw_fd()) };
            let (hdr, payload, fds) = recv_message(sfd).unwrap().unwrap();
            assert_eq!(hdr.request, BE_SHMEM_MAP);
            assert_eq!(fds.len(), 1);
            let m: VhostUserMMap = read_pod(&payload).unwrap();
            assert_eq!(m.shm_offset, 0x1000);
            assert_eq!(m.len, 4096);
            send_message(
                sfd,
                BE_SHMEM_MAP,
                FLAG_VERSION_1 | FLAG_REPLY,
                as_pod_bytes(&VhostUserU64 { value: 0 }),
                &[],
            )
            .unwrap();
        });

        state
            .backend_req
            .as_ref()
            .unwrap()
            .shmem_map(TEST_SHMEM_ID, 0x1000, 4096, unsafe {
                BorrowedFd::borrow_raw(mfd.as_raw_fd())
            }, true)
            .unwrap();
        map_thread.join().unwrap();
    }
}
