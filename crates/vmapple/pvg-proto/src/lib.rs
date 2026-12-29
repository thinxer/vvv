//! Wire protocol between `crosvm-vmapple` and the standalone `vvv-pvg` daemon over `pvg.sock`.
//!
//! Startup passes guest RAM, the shared MMIO page and two KVM interrupt eventfds
//! (`0x10` IOSurface, `0x11` PVG) via `SCM_RIGHTS`. The worker replies
//! `b"OK\0\0"` for graphics or `b"VT01"` to also accept video channels.
//! Runtime MMIO uses the shared page.

pub mod gb10;
pub mod video;

use std::{
    io::{self, Read, Write},
    mem::{MaybeUninit, size_of},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence},
    time::{Duration, Instant},
};

pub const PVG_MMIO_BASE: u64 = 0x3020_0000;
pub const PVG_MMIO_SIZE: u64 = 0x0002_0000;
pub const SPI_IOSURFACE: u32 = 0x10;
pub const SPI_PVG: u32 = 0x11;

/// Stable single-panel identity for macOS touchscreen association.
pub const TOUCH_DISPLAY_UUID: &str = "8F040D72-362F-448A-9454-0B7E64C9EB46";

const INIT_MAGIC: [u8; 4] = *b"PVG1";
const READY_ACK: [u8; 4] = *b"OK\0\0";
const VIDEO_ACK: [u8; 4] = *b"VT01";
const INIT_HEADER_LEN: usize = 34;
const MAX_WORK_DIR_LEN: usize = 4096;

pub const FLAG_BRIDGED: u8 = 1 << 0;
// Bits 1 and 2 are retired. Ignore them from older VMMs.
const FLAG_TOUCHSCREEN: u8 = 1 << 3;
const FLAG_GB10_SPLIT: u8 = 1 << 4;
const FLAG_VIDEO: u8 = 1 << 5;

pub const OP_READ: u8 = 1;
pub const OP_WRITE: u8 = 2;
pub const OP_WRITE_POSTED: u8 = 3;

/// The trace marker has no device side effects. Drop it before MMIO dispatch.
pub const fn is_noop_mmio_write(address: u64) -> bool {
    address == PVG_MMIO_BASE + 0x1038
}

/// Returns true if an MMIO write to `address` is an asynchronous doorbell kick that
/// requires no synchronous reply from `vvv-pvg` (strict FIFO ordering is still preserved
/// by the stream socket before any subsequent read or synchronous write).
pub const fn is_posted_mmio_write(address: u64) -> bool {
    matches!(
        address,
        // GPU doorbells: FifoWritten, WakeFifo, ResumeFifo, ResumeChildFifo, DisplayDoorbell
        0x3020_1008 | 0x3020_1020 | 0x3020_1024 | 0x3020_1028 | 0x3020_1220
        // IOSurface doorbell: REG_RING_WR_COUNTER
        | 0x3021_1018
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PvgInit {
    pub ram_gpa: u64,
    pub ram_size: u64,
    pub ram_shm_offset: u64,
    pub refresh_hz: u16,
    pub bridged: bool,
    pub video: bool,
    pub touchscreen: bool,
    pub gb10_split: bool,
    pub work_dir: PathBuf,
}

pub struct PvgInitFds {
    pub ram_fd: OwnedFd,
    pub irq_iosurface_fd: OwnedFd,
    pub irq_gpu_fd: OwnedFd,
    pub mmio_shm_fd: OwnedFd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmioReq {
    Read { address: u64, size: u8 },
    Write { address: u64, size: u8, value: u64 },
    WritePosted { address: u64, size: u8, value: u64 },
}

impl MmioReq {
    pub const WIRE_LEN: usize = 24;

    pub fn encode(self) -> [u8; 24] {
        let mut buf = [0u8; 24];
        match self {
            Self::Read { address, size } => {
                buf[0] = OP_READ;
                buf[1] = size;
                buf[8..16].copy_from_slice(&address.to_le_bytes());
            }
            Self::Write {
                address,
                size,
                value,
            } => {
                buf[0] = OP_WRITE;
                buf[1] = size;
                buf[8..16].copy_from_slice(&address.to_le_bytes());
                buf[16..24].copy_from_slice(&value.to_le_bytes());
            }
            Self::WritePosted {
                address,
                size,
                value,
            } => {
                buf[0] = OP_WRITE_POSTED;
                buf[1] = size;
                buf[8..16].copy_from_slice(&address.to_le_bytes());
                buf[16..24].copy_from_slice(&value.to_le_bytes());
            }
        }
        buf
    }

    pub fn decode(buf: [u8; 24]) -> io::Result<Self> {
        let op = buf[0];
        let size = buf[1];
        if !matches!(size, 4 | 8) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid PVG MMIO access size {size}"),
            ));
        }
        let address = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let value = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        match op {
            OP_READ => Ok(Self::Read { address, size }),
            OP_WRITE => Ok(Self::Write {
                address,
                size,
                value,
            }),
            OP_WRITE_POSTED => Ok(Self::WritePosted {
                address,
                size,
                value,
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown PVG MMIO opcode {op}"),
            )),
        }
    }
}

pub fn create_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: `eventfd` takes an initial counter and flags and returns a new fd or -1.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a freshly created file descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

pub fn signal_eventfd(fd: BorrowedFd<'_>) -> io::Result<()> {
    let one = 1u64.to_ne_bytes();
    // SAFETY: `fd` is a valid borrowed descriptor and `one` is an 8-byte buffer.
    let rc = unsafe { libc::write(fd.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::WouldBlock {
            return Err(err);
        }
    }
    Ok(())
}

pub fn drain_eventfd(fd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut val = [0u8; 8];
    // SAFETY: `fd` is a valid borrowed descriptor and `val` is an 8-byte buffer.
    let rc = unsafe { libc::read(fd.as_raw_fd(), val.as_mut_ptr().cast(), val.len()) };
    if rc == 8 {
        return Ok(u64::from_ne_bytes(val) > 0);
    }
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(false)
}

#[repr(C)]
union CmsgSpace4 {
    buf: [MaybeUninit<u8>; unsafe { libc::CMSG_SPACE((4 * size_of::<RawFd>()) as u32) as usize }],
    align: libc::cmsghdr,
}

/// Returns whether the worker accepted the VideoToolbox device.
pub fn send_init(
    mut stream: &UnixStream,
    init: &PvgInit,
    ram_fd: BorrowedFd<'_>,
    irq_iosurface_fd: BorrowedFd<'_>,
    irq_gpu_fd: BorrowedFd<'_>,
    mmio_shm_fd: BorrowedFd<'_>,
) -> io::Result<bool> {
    let dir_str = init
        .work_dir
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "PVG work_dir must be UTF-8"))?;
    let dir_bytes = dir_str.as_bytes();
    if dir_bytes.is_empty() || dir_bytes.len() > MAX_WORK_DIR_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PVG work_dir length out of range",
        ));
    }
    let mut header = [0u8; INIT_HEADER_LEN];
    header[0..4].copy_from_slice(&INIT_MAGIC);
    header[4..12].copy_from_slice(&init.ram_gpa.to_le_bytes());
    header[12..20].copy_from_slice(&init.ram_size.to_le_bytes());
    header[20..28].copy_from_slice(&init.ram_shm_offset.to_le_bytes());
    header[28..30].copy_from_slice(&init.refresh_hz.to_le_bytes());
    let mut flags = 0u8;
    if init.bridged {
        flags |= FLAG_BRIDGED;
    }
    if init.video {
        flags |= FLAG_VIDEO;
    }
    if init.touchscreen {
        flags |= FLAG_TOUCHSCREEN;
    }
    if init.gb10_split {
        flags |= FLAG_GB10_SPLIT;
    }
    header[30] = flags;
    header[32..34].copy_from_slice(&(dir_bytes.len() as u16).to_le_bytes());

    let fds: [RawFd; 4] = [
        ram_fd.as_raw_fd(),
        irq_iosurface_fd.as_raw_fd(),
        irq_gpu_fd.as_raw_fd(),
        mmio_shm_fd.as_raw_fd(),
    ];
    let mut iov = libc::iovec {
        iov_base: header.as_ptr().cast_mut().cast(),
        iov_len: header.len(),
    };
    let mut cmsg_space = CmsgSpace4 {
        buf: [MaybeUninit::zeroed(); unsafe {
            libc::CMSG_SPACE((4 * size_of::<RawFd>()) as u32) as usize
        }],
    };
    // SAFETY: `cmsg_space` is suitably aligned and sized via `CMSG_SPACE` for 4 `RawFd`s.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_space.buf.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<CmsgSpace4>();

        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN((4 * size_of::<RawFd>()) as u32) as usize;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr(),
            libc::CMSG_DATA(cmsg).cast::<RawFd>(),
            fds.len(),
        );

        loop {
            let n = libc::sendmsg(stream.as_raw_fd(), &raw const msg, libc::MSG_NOSIGNAL);
            if n == header.len() as isize {
                break;
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short sendmsg on PVG init header",
            ));
        }
    }
    stream.write_all(dir_bytes)?;
    let mut ack = [0u8; 4];
    stream.read_exact(&mut ack)?;
    match ack {
        READY_ACK => Ok(false),
        VIDEO_ACK if init.video => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected readiness reply from vvv-pvg",
        )),
    }
}

pub fn recv_init(mut stream: &UnixStream) -> io::Result<(PvgInit, PvgInitFds)> {
    let mut header = [0u8; INIT_HEADER_LEN];
    let mut iov = libc::iovec {
        iov_base: header.as_mut_ptr().cast(),
        iov_len: header.len(),
    };
    let mut cmsg_space = CmsgSpace4 {
        buf: [MaybeUninit::zeroed(); unsafe {
            libc::CMSG_SPACE((4 * size_of::<RawFd>()) as u32) as usize
        }],
    };
    let mut received_fds: Vec<OwnedFd> = Vec::with_capacity(4);
    // SAFETY: `recvmsg` writes into `header` and `cmsg_space` with `MSG_CMSG_CLOEXEC`; any
    // received descriptors are immediately wrapped in `OwnedFd` so none leak on error.
    let first_n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_space.buf.as_mut_ptr().cast();
        msg.msg_controllen = size_of::<CmsgSpace4>();

        let n = loop {
            let rc = libc::recvmsg(stream.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC);
            if rc >= 0 {
                break rc as usize;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        };
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                let base_len = libc::CMSG_LEN(0) as usize;
                let byte_count = (*cmsg).cmsg_len.saturating_sub(base_len);
                let fd_count = byte_count / size_of::<RawFd>();
                for i in 0..fd_count {
                    let raw = std::ptr::read_unaligned(data_ptr.add(i));
                    if raw >= 0 {
                        received_fds.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated SCM_RIGHTS control message on pvg.sock",
            ));
        }
        n
    };
    if first_n == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    if first_n < INIT_HEADER_LEN {
        stream.read_exact(&mut header[first_n..])?;
    }
    if header[0..4] != INIT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad magic on pvg.sock init",
        ));
    }
    if received_fds.len() != 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected 4 descriptors on pvg.sock init, got {}",
                received_fds.len()
            ),
        ));
    }
    let dir_len = u16::from_le_bytes([header[32], header[33]]) as usize;
    if dir_len == 0 || dir_len > MAX_WORK_DIR_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid work_dir length on pvg.sock init",
        ));
    }
    let mut dir_buf = vec![0u8; dir_len];
    stream.read_exact(&mut dir_buf)?;
    let work_dir = PathBuf::from(
        String::from_utf8(dir_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 work_dir"))?,
    );

    let mut it = received_fds.into_iter();
    let fds = PvgInitFds {
        ram_fd: it.next().unwrap(),
        irq_iosurface_fd: it.next().unwrap(),
        irq_gpu_fd: it.next().unwrap(),
        mmio_shm_fd: it.next().unwrap(),
    };
    let flags = header[30];
    let init = PvgInit {
        ram_gpa: u64::from_le_bytes(header[4..12].try_into().unwrap()),
        ram_size: u64::from_le_bytes(header[12..20].try_into().unwrap()),
        ram_shm_offset: u64::from_le_bytes(header[20..28].try_into().unwrap()),
        refresh_hz: u16::from_le_bytes([header[28], header[29]]),
        video: (flags & FLAG_VIDEO) != 0,
        touchscreen: (flags & FLAG_TOUCHSCREEN) != 0,
        gb10_split: (flags & FLAG_GB10_SPLIT) != 0,
        bridged: (flags & FLAG_BRIDGED) != 0,
        work_dir,
    };
    Ok((init, fds))
}

pub fn send_ready_ack(mut stream: &UnixStream, video: bool) -> io::Result<()> {
    stream.write_all(if video { &VIDEO_ACK } else { &READY_ACK })
}

pub fn mmio_read(mut stream: &UnixStream, address: u64, data: &mut [u8]) -> io::Result<()> {
    let size = u8::try_from(data.len()).unwrap_or(0);
    let req = MmioReq::Read { address, size }.encode();
    stream.write_all(&req)?;
    let mut resp = [0u8; 8];
    stream.read_exact(&mut resp)?;
    data.copy_from_slice(&resp[..data.len()]);
    Ok(())
}

pub fn mmio_write(mut stream: &UnixStream, address: u64, data: &[u8]) -> io::Result<()> {
    let size = u8::try_from(data.len()).unwrap_or(0);
    let mut raw = [0u8; 8];
    raw[..data.len()].copy_from_slice(data);
    let req = MmioReq::Write {
        address,
        size,
        value: u64::from_le_bytes(raw),
    }
    .encode();
    stream.write_all(&req)?;
    let mut resp = [0u8; 8];
    stream.read_exact(&mut resp)?;
    Ok(())
}

pub fn mmio_write_posted(mut stream: &UnixStream, address: u64, data: &[u8]) -> io::Result<()> {
    let size = u8::try_from(data.len()).unwrap_or(0);
    let mut raw = [0u8; 8];
    raw[..data.len()].copy_from_slice(data);
    let req = MmioReq::WritePosted {
        address,
        size,
        value: u64::from_le_bytes(raw),
    }
    .encode();
    stream.write_all(&req)?;
    Ok(())
}

/// Buffered reader that drains multiple queued 24-byte MMIO requests per `read()` syscall.
pub struct MmioReader {
    buf: [u8; 24 * 128],
    pos: usize,
    len: usize,
}

impl Default for MmioReader {
    fn default() -> Self {
        Self::new()
    }
}

impl MmioReader {
    pub const fn new() -> Self {
        Self {
            buf: [0u8; 24 * 128],
            pos: 0,
            len: 0,
        }
    }

    pub fn next(&mut self, mut stream: &UnixStream) -> io::Result<Option<MmioReq>> {
        while self.len - self.pos < MmioReq::WIRE_LEN {
            let rem = self.len - self.pos;
            if rem > 0 && self.pos > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
            }
            self.pos = 0;
            self.len = rem;
            match stream.read(&mut self.buf[self.len..]) {
                Ok(0) if self.len == 0 => return Ok(None),
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                Ok(n) => self.len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let frame: [u8; 24] = self.buf[self.pos..self.pos + MmioReq::WIRE_LEN]
            .try_into()
            .unwrap();
        self.pos += MmioReq::WIRE_LEN;
        MmioReq::decode(frame).map(Some)
    }
}

pub fn recv_mmio_req(mut stream: &UnixStream) -> io::Result<Option<MmioReq>> {
    let mut buf = [0u8; 24];
    let mut off = 0;
    while off < buf.len() {
        match stream.read(&mut buf[off..]) {
            Ok(0) if off == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => off += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    MmioReq::decode(buf).map(Some)
}

pub fn send_mmio_resp(mut stream: &UnixStream, value: u64) -> io::Result<()> {
    stream.write_all(&value.to_le_bytes())
}

pub const MMIO_SHM_SIZE: usize = 4096;
const POSTED_RING_CAP: usize = 128;
const POSTED_RING_MASK: usize = POSTED_RING_CAP - 1;
const SPIN_ITERS_CLIENT: u32 = 256;
const SPIN_ITERS_SERVER: u32 = 256;

#[repr(C)]
struct PostedEntry {
    addr: AtomicU64,
    val: AtomicU64,
    size: AtomicU32,
    _pad: AtomicU32,
}

#[repr(C, align(64))]
struct MmioShmPage {
    // Cache line 0: wakeup / sequence / shutdown state
    wake_word: AtomicU32,
    pvg_sleeping: AtomicU32,
    req_seq: AtomicU32,
    resp_seq: AtomicU32,
    vcpu_sleeping: AtomicU32,
    closed: AtomicU32,
    _pad0: [u32; 10],
    // Cache line 1: synchronous MMIO request / response
    sync_op: AtomicU32,
    sync_size: AtomicU32,
    sync_addr: AtomicU64,
    sync_val: AtomicU64,
    resp_val: AtomicU64,
    _pad1: [u64; 4],
    // Cache line 2: SPSC posted-write ring indices
    ring_head: AtomicU32,
    ring_tail: AtomicU32,
    _pad2: [u32; 14],
    // Posted-write ring (128 * 24 = 3072 bytes; total = 3264 <= 4096)
    ring: [PostedEntry; POSTED_RING_CAP],
}

const _: () = assert!(size_of::<MmioShmPage>() <= MMIO_SHM_SIZE);

fn futex_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) {
    let timeout = timeout.map(|d| libc::timespec {
        tv_sec: d.as_secs().try_into().unwrap_or(libc::time_t::MAX),
        tv_nsec: d.subsec_nanos().into(),
    });
    // SAFETY: `word` points to a valid 4-byte aligned atomic in shared memory.
    // Use `FUTEX_WAIT` (not `FUTEX_WAIT_PRIVATE`) because the page is shared across processes.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAIT,
            expected,
            timeout
                .as_ref()
                .map_or(std::ptr::null(), std::ptr::from_ref),
            std::ptr::null::<u32>(),
            0u32,
        );
    }
}

fn futex_wake_all(word: &AtomicU32) {
    // SAFETY: `word` points to a valid 4-byte aligned atomic in shared memory.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAKE,
            i32::MAX,
            std::ptr::null::<libc::timespec>(),
            std::ptr::null::<u32>(),
            0u32,
        );
    }
}

/// Cross-process lock-free shared-memory MMIO channel (`memfd` + `FUTEX_WAIT`/`FUTEX_WAKE`).
pub struct MmioShm {
    ptr: *mut MmioShmPage,
    // Local to the worker. Does not change the shared page ABI.
    host_pending: AtomicBool,
}

// SAFETY: `MmioShm` owns a page-aligned `MAP_SHARED` mapping whose fields are exclusively
// accessed through atomic operations with explicit memory ordering.
unsafe impl Send for MmioShm {}
unsafe impl Sync for MmioShm {}

impl Drop for MmioShm {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                libc::munmap(self.ptr.cast(), MMIO_SHM_SIZE);
            }
        }
    }
}

impl MmioShm {
    pub fn create() -> io::Result<(Self, OwnedFd)> {
        // SAFETY: `memfd_create` returns a fresh anonymous fd or -1.
        let raw = unsafe { libc::memfd_create(c"pvg-mmio".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), MMIO_SHM_SIZE as libc::off_t) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let shm = Self::map(unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) })?;
        Ok((shm, fd))
    }

    pub fn map(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                MMIO_SHM_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: mapped.cast::<MmioShmPage>(),
            host_pending: AtomicBool::new(false),
        })
    }

    #[inline]
    fn page(&self) -> &MmioShmPage {
        // SAFETY: `self.ptr` is a valid, page-aligned, live `MAP_SHARED` mapping until `Drop`.
        unsafe { &*self.ptr }
    }

    /// Signal peer disconnect and wake any thread sleeping on either side.
    pub fn close(&self) {
        let p = self.page();
        p.closed.store(1, Ordering::Release);
        p.wake_word.fetch_add(1, Ordering::AcqRel);
        fence(Ordering::SeqCst);
        futex_wake_all(&p.wake_word);
        futex_wake_all(&p.resp_seq);
    }

    #[inline]
    fn wake_server_if_sleeping(p: &MmioShmPage) {
        fence(Ordering::SeqCst);
        if p.pvg_sleeping.load(Ordering::Relaxed) != 0 {
            p.wake_word.fetch_add(1, Ordering::Release);
            futex_wake_all(&p.wake_word);
        }
    }

    /// Enqueue a posted MMIO write without waiting for a reply.
    pub fn write_posted(&self, address: u64, data: &[u8]) -> io::Result<()> {
        let p = self.page();
        let size = u32::try_from(data.len()).unwrap_or(0);
        let mut raw = [0u8; 8];
        raw[..data.len()].copy_from_slice(data);
        let value = u64::from_le_bytes(raw);

        let head = p.ring_head.load(Ordering::Relaxed);
        while head.wrapping_sub(p.ring_tail.load(Ordering::Acquire)) >= POSTED_RING_CAP as u32 {
            if p.closed.load(Ordering::Acquire) != 0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            Self::wake_server_if_sleeping(p);
            std::hint::spin_loop();
        }
        let slot = &p.ring[(head as usize) & POSTED_RING_MASK];
        slot.addr.store(address, Ordering::Relaxed);
        slot.val.store(value, Ordering::Relaxed);
        slot.size.store(size, Ordering::Relaxed);
        p.ring_head.store(head.wrapping_add(1), Ordering::Release);
        Self::wake_server_if_sleeping(p);
        Ok(())
    }

    fn sync_call(&self, op: u8, address: u64, size: u8, value: u64) -> io::Result<u64> {
        let p = self.page();
        if p.closed.load(Ordering::Acquire) != 0 {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        p.sync_op.store(u32::from(op), Ordering::Relaxed);
        p.sync_size.store(u32::from(size), Ordering::Relaxed);
        p.sync_addr.store(address, Ordering::Relaxed);
        p.sync_val.store(value, Ordering::Relaxed);

        let prev = p.req_seq.load(Ordering::Relaxed);
        let target = prev.wrapping_add(1);
        p.req_seq.store(target, Ordering::Release);
        Self::wake_server_if_sleeping(p);

        for _ in 0..SPIN_ITERS_CLIENT {
            if p.resp_seq.load(Ordering::Acquire) == target {
                return Ok(p.resp_val.load(Ordering::Relaxed));
            }
            if p.closed.load(Ordering::Acquire) != 0 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            std::hint::spin_loop();
        }

        loop {
            p.vcpu_sleeping.store(1, Ordering::Release);
            fence(Ordering::SeqCst);
            if p.resp_seq.load(Ordering::Acquire) == target {
                p.vcpu_sleeping.store(0, Ordering::Relaxed);
                return Ok(p.resp_val.load(Ordering::Relaxed));
            }
            if p.closed.load(Ordering::Acquire) != 0 {
                p.vcpu_sleeping.store(0, Ordering::Relaxed);
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            futex_wait(&p.resp_seq, prev, None);
        }
    }

    pub fn mmio_read(&self, address: u64, data: &mut [u8]) -> io::Result<()> {
        let size = u8::try_from(data.len()).unwrap_or(0);
        let val = self.sync_call(OP_READ, address, size, 0)?;
        data.copy_from_slice(&val.to_le_bytes()[..data.len()]);
        Ok(())
    }

    pub fn mmio_write(&self, address: u64, data: &[u8]) -> io::Result<()> {
        let size = u8::try_from(data.len()).unwrap_or(0);
        let mut raw = [0u8; 8];
        raw[..data.len()].copy_from_slice(data);
        let _ = self.sync_call(OP_WRITE, address, size, u64::from_le_bytes(raw))?;
        Ok(())
    }

    /// Server-side dispatch loop: drains posted writes strictly before servicing each sync op.
    pub fn serve<R, W>(&self, on_read: R, on_write: W)
    where
        R: FnMut(u64, u8) -> u64,
        W: FnMut(u64, u8, u64),
    {
        self.serve_with_events(on_read, on_write, || {});
    }

    /// Wake this mapping's server even when guest MMIO is idle. Multiple
    /// requests can coalesce, so publish the latest state before notifying.
    pub fn notify_host_event(&self) {
        self.host_pending.store(true, Ordering::Release);
        Self::wake_server_if_sleeping(self.page());
    }

    pub fn serve_with_events<R, W, H>(&self, on_read: R, on_write: W, on_host: H)
    where
        R: FnMut(u64, u8) -> u64,
        W: FnMut(u64, u8, u64),
        H: FnMut(),
    {
        self.serve_with_timer(on_read, on_write, on_host, || None);
    }

    /// Service a local timer after each dispatch batch and just before
    /// sleeping. The timer returns the time left until its next deadline,
    /// or None to block indefinitely. It must tolerate early wakeups.
    pub fn serve_with_timer<R, W, H, T>(&self, on_read: R, on_write: W, on_host: H, timer: T)
    where
        R: FnMut(u64, u8) -> u64,
        W: FnMut(u64, u8, u64),
        H: FnMut(),
        T: FnMut() -> Option<Duration>,
    {
        self.serve_with_poll(on_read, on_write, on_host, timer, || Duration::ZERO);
    }

    /// After a batch, the server may keep polling for a bounded interval
    /// when more requests are imminent. Idle wakeups never renew the budget.
    /// Both the policy and the timer belong to this server alone.
    pub fn serve_with_poll<R, W, H, T, P>(
        &self,
        mut on_read: R,
        mut on_write: W,
        mut on_host: H,
        mut timer: T,
        mut poll: P,
    ) where
        R: FnMut(u64, u8) -> u64,
        W: FnMut(u64, u8, u64),
        H: FnMut(),
        T: FnMut() -> Option<Duration>,
        P: FnMut() -> Duration,
    {
        let p = self.page();
        let mut idle_spins = 0u32;
        let mut poll_until = None;
        loop {
            let mut did_work = false;
            // The client publishes preceding writes before req_seq. Snapshot
            // the request first, so a request arriving during dispatch waits
            // for the next ring snapshot and cannot overtake those writes.
            let req = p.req_seq.load(Ordering::Acquire);
            // 1. Drain all posted writes in strict FIFO order.
            let mut tail = p.ring_tail.load(Ordering::Relaxed);
            let head = p.ring_head.load(Ordering::Acquire);
            while tail != head {
                let slot = &p.ring[(tail as usize) & POSTED_RING_MASK];
                let addr = slot.addr.load(Ordering::Relaxed);
                let val = slot.val.load(Ordering::Relaxed);
                let size = slot.size.load(Ordering::Relaxed) as u8;
                tail = tail.wrapping_add(1);
                p.ring_tail.store(tail, Ordering::Release);
                on_write(addr, size, val);
                did_work = true;
            }
            // 2. Service pending synchronous read/write after all preceding posted writes.
            let resp = p.resp_seq.load(Ordering::Relaxed);
            if req != resp {
                let op = p.sync_op.load(Ordering::Relaxed) as u8;
                let size = p.sync_size.load(Ordering::Relaxed) as u8;
                let addr = p.sync_addr.load(Ordering::Relaxed);
                let val = p.sync_val.load(Ordering::Relaxed);
                let out = match op {
                    OP_READ => on_read(addr, size),
                    OP_WRITE => {
                        on_write(addr, size, val);
                        0
                    }
                    _ => u64::MAX,
                };
                p.resp_val.store(out, Ordering::Relaxed);
                p.resp_seq.store(req, Ordering::Release);
                fence(Ordering::SeqCst);
                if p.vcpu_sleeping.load(Ordering::Relaxed) != 0 {
                    futex_wake_all(&p.resp_seq);
                }
                did_work = true;
            }

            if self.host_pending.load(Ordering::Acquire)
                && self.host_pending.swap(false, Ordering::AcqRel)
            {
                on_host();
                did_work = true;
            }
            if did_work {
                let timeout = timer().unwrap_or(Duration::MAX);
                let budget = poll().min(timeout);
                poll_until = if budget.is_zero() {
                    None
                } else {
                    Instant::now().checked_add(budget)
                };
                idle_spins = 0;
                continue;
            }
            if p.closed.load(Ordering::Acquire) != 0 {
                return;
            }
            // Amortize clock reads while still checking for work and
            // closure on every iteration.
            if idle_spins == SPIN_ITERS_SERVER && poll_until.is_some_and(|end| Instant::now() < end)
            {
                idle_spins -= 64;
            }
            if idle_spins < SPIN_ITERS_SERVER {
                idle_spins += 1;
                std::hint::spin_loop();
                continue;
            }

            poll_until = None;
            let timeout = timer();
            let w = p.wake_word.load(Ordering::Acquire);
            p.pvg_sleeping.store(1, Ordering::Release);
            fence(Ordering::SeqCst);
            let has_work = p.ring_tail.load(Ordering::Relaxed)
                != p.ring_head.load(Ordering::Acquire)
                || p.req_seq.load(Ordering::Acquire) != p.resp_seq.load(Ordering::Relaxed)
                || self.host_pending.load(Ordering::Acquire)
                || p.closed.load(Ordering::Acquire) != 0;
            if has_work {
                p.pvg_sleeping.store(0, Ordering::Relaxed);
                idle_spins = 0;
                continue;
            }
            futex_wait(&p.wake_word, w, timeout);
            p.pvg_sleeping.store(0, Ordering::Relaxed);
            idle_spins = 0;
        }
    }
}

/// Rebind a socket left behind by the previous boot in a private session.
/// A misconfigured socket path must never unlink a regular file or symlink.
pub fn bind_unix(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    use std::os::unix::{fs::FileTypeExt, net::UnixListener};
    match UnixListener::bind(path) {
        Err(e)
            if e.kind() == io::ErrorKind::AddrInUse
                && path.symlink_metadata()?.file_type().is_socket() =>
        {
            std::fs::remove_file(path)?;
            UnixListener::bind(path)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, os::fd::AsFd, thread};

    #[test]
    fn rebind_only_replaces_sockets() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("pvg-{}.sock", std::process::id()));
        let mut file = File::create_new(&path)?;
        file.write_all(b"keep")?;
        assert!(bind_unix(&path).is_err());
        assert_eq!(std::fs::read(&path)?, b"keep");
        std::fs::remove_file(&path)?;
        let target = path.with_extension("target");
        let listener = std::os::unix::net::UnixListener::bind(&target)?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(bind_unix(&path).is_err());
        assert_eq!(std::fs::read_link(&path)?, target);
        std::fs::remove_file(&path)?;
        drop(listener);
        std::fs::remove_file(target)?;
        drop(bind_unix(&path)?);
        drop(bind_unix(&path)?);
        std::fs::remove_file(&path)
    }

    #[test]
    fn handshake_eventfd_and_mmio_roundtrip() -> io::Result<()> {
        for touchscreen in [false, true] {
            for split in [false, true] {
                handshake(touchscreen, split, false, READY_ACK)?;
                handshake(touchscreen, split, true, READY_ACK)?; // graphics-only worker
                handshake(touchscreen, split, true, VIDEO_ACK)?;
            }
        }
        Ok(())
    }

    #[test]
    fn reject_unknown_ready_ack() {
        let err = handshake(false, false, false, VIDEO_ACK).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = handshake(false, false, false, *b"????").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    fn handshake(
        touchscreen: bool,
        gb10_split: bool,
        video: bool,
        reply: [u8; 4],
    ) -> io::Result<()> {
        let (client, server) = UnixStream::pair()?;
        let memfd_raw =
            unsafe { libc::memfd_create(c"pvg-proto-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(memfd_raw >= 0);
        let mut ram_file = unsafe { File::from_raw_fd(memfd_raw) };
        ram_file.write_all(b"guest-ram")?;
        let irq0 = create_eventfd()?;
        let irq1 = create_eventfd()?;
        let (mmio_shm, mmio_fd) = MmioShm::create()?;

        let expected = PvgInit {
            ram_gpa: 0x1_0000_0000,
            ram_size: 8 << 30,
            ram_shm_offset: 0x4000,
            refresh_hz: 144,
            bridged: true,
            video,
            touchscreen,
            gb10_split,
            work_dir: PathBuf::from("/tmp/boot-test"),
        };
        let expected_srv = expected.clone();

        let srv = thread::spawn(move || -> io::Result<()> {
            use std::io::{Seek, SeekFrom};
            let (init, fds) = recv_init(&server)?;
            assert_eq!(init, expected_srv);
            let mut contents = Vec::new();
            let mut f = File::from(fds.ram_fd);
            f.seek(SeekFrom::Start(0))?;
            f.read_to_end(&mut contents)?;
            assert_eq!(contents, b"guest-ram");
            signal_eventfd(fds.irq_gpu_fd.as_fd())?;
            if reply != READY_ACK && (!video || reply != VIDEO_ACK) {
                return (&server).write_all(&reply);
            }
            send_ready_ack(&server, reply == VIDEO_ACK)?;

            let req1 = recv_mmio_req(&server)?.unwrap();
            assert_eq!(
                req1,
                MmioReq::Write {
                    address: 0x3020_1008,
                    size: 4,
                    value: 0xdead_beef,
                }
            );
            send_mmio_resp(&server, 0)?;

            let req2 = recv_mmio_req(&server)?.unwrap();
            assert_eq!(
                req2,
                MmioReq::Read {
                    address: 0x3021_0000,
                    size: 8,
                }
            );
            send_mmio_resp(&server, 0x0102_0304_0506_0708)?;

            assert!(recv_mmio_req(&server)?.is_none());
            Ok(())
        });

        let accepted = send_init(
            &client,
            &expected,
            ram_file.as_fd(),
            irq0.as_fd(),
            irq1.as_fd(),
            mmio_fd.as_fd(),
        )?;
        assert_eq!(accepted, reply == VIDEO_ACK);
        drop(mmio_shm);
        assert!(!drain_eventfd(irq0.as_fd())?);
        assert!(drain_eventfd(irq1.as_fd())?);

        mmio_write(&client, 0x3020_1008, &0xdead_beefu32.to_le_bytes())?;
        let mut out8 = [0u8; 8];
        mmio_read(&client, 0x3021_0000, &mut out8)?;
        assert_eq!(u64::from_le_bytes(out8), 0x0102_0304_0506_0708);
        drop(client);
        srv.join().unwrap()
    }

    #[test]
    fn posted_writes_preserve_fifo_order_before_sync_read() -> io::Result<()> {
        let (client, server) = UnixStream::pair()?;
        let srv = thread::spawn(move || -> io::Result<()> {
            let mut reader = MmioReader::new();
            let mut sum = 0u64;
            while let Some(req) = reader.next(&server)? {
                match req {
                    MmioReq::WritePosted { value, .. } => sum += value,
                    MmioReq::Read { .. } => send_mmio_resp(&server, sum)?,
                    MmioReq::Write { value, .. } => {
                        sum += value;
                        send_mmio_resp(&server, 0)?;
                    }
                }
            }
            Ok(())
        });

        assert!(is_noop_mmio_write(0x3020_1038));
        assert!(is_posted_mmio_write(0x3020_1008));
        assert!(is_posted_mmio_write(0x3021_1018));
        assert!(!is_posted_mmio_write(0x3020_1000));

        for i in 1u32..=200 {
            mmio_write_posted(&client, 0x3020_1020, &i.to_le_bytes())?;
        }
        let mut out = [0u8; 8];
        mmio_read(&client, 0x3020_100c, &mut out)?;
        assert_eq!(u64::from_le_bytes(out), (200 * 201) / 2);
        drop(client);
        srv.join().unwrap()
    }

    #[test]
    fn mmio_shm_posted_and_sync_roundtrip() -> io::Result<()> {
        let (client_shm, fd) = MmioShm::create()?;
        let server_shm = MmioShm::map(fd.as_fd())?;
        let srv = thread::spawn(move || {
            let sum = std::cell::Cell::new(0u64);
            server_shm.serve(
                |_addr, _size| sum.get(),
                |_addr, _size, val| {
                    sum.set(sum.get() + val);
                },
            );
        });

        for i in 1u32..=250 {
            client_shm.write_posted(0x3020_1020, &i.to_le_bytes())?;
        }
        client_shm.mmio_write(0x3020_1000, &10u32.to_le_bytes())?;
        let mut out = [0u8; 8];
        client_shm.mmio_read(0x3020_100c, &mut out)?;
        assert_eq!(u64::from_le_bytes(out), (250 * 251) / 2 + 10);
        client_shm.close();
        srv.join().unwrap();
        Ok(())
    }

    #[test]
    fn sync_read_cannot_overtake_writes_posted_during_dispatch() -> io::Result<()> {
        use std::sync::mpsc;
        use std::time::Duration;

        let (client, fd) = MmioShm::create()?;
        let server = MmioShm::map(fd.as_fd())?;
        let (entered, started) = mpsc::channel();
        let srv = thread::spawn(move || {
            let last = std::cell::Cell::new(0);
            server.serve(
                |_, _| last.get(),
                |_, _, value| {
                    last.set(value);
                    if value == 1 {
                        // Hold the first callback until the client has posted
                        // another write and published the synchronous request.
                        entered.send(()).unwrap();
                        while server.page().req_seq.load(Ordering::Acquire) == 0 {
                            thread::yield_now();
                        }
                    }
                },
            );
        });
        client.write_posted(0x3020_1020, &1u32.to_le_bytes())?;
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        client.write_posted(0x3020_1020, &2u32.to_le_bytes())?;
        let mut out = [0; 4];
        client.mmio_read(0x3020_1018, &mut out)?;
        client.close();
        srv.join().unwrap();
        assert_eq!(u32::from_le_bytes(out), 2);
        Ok(())
    }

    #[test]
    fn idle_timer_wakes_without_host_or_guest_traffic() -> io::Result<()> {
        check_idle_timer(Duration::ZERO)
    }

    #[test]
    fn polling_yields_to_the_timer_deadline() -> io::Result<()> {
        check_idle_timer(Duration::from_secs(10))
    }

    fn check_idle_timer(poll: Duration) -> io::Result<()> {
        use std::{cell::Cell, sync::mpsc};

        let (client, fd) = MmioShm::create()?;
        let server = MmioShm::map(fd.as_fd())?;
        let (tx, rx) = mpsc::channel();
        let srv = thread::spawn(move || {
            let deadline = Cell::new(None);
            server.serve_with_poll(
                |_, _| u64::from(deadline.get().is_some()),
                |_, _, _| deadline.set(Some(Instant::now() + Duration::from_millis(20))),
                || panic!("timer expiry is not a host event"),
                || {
                    let remaining = deadline.get()?.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        deadline.set(None);
                        tx.send(()).unwrap();
                        None
                    } else {
                        Some(remaining)
                    }
                },
                || poll,
            );
        });
        let start = Instant::now();
        client.mmio_write(0x3020_1020, &1u32.to_le_bytes())?;
        let fired = rx.recv_timeout(Duration::from_secs(2));
        let elapsed = start.elapsed();
        let mut out = [0; 4];
        client.mmio_read(0x3020_1018, &mut out)?;
        client.close();
        srv.join().unwrap();
        assert!(fired.is_ok() && elapsed >= Duration::from_millis(20));
        assert_eq!(u32::from_le_bytes(out), 0);
        Ok(())
    }

    #[test]
    fn idle_server_wakes_for_local_events_and_coalesces_pending_requests() -> io::Result<()> {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        let (client, fd) = MmioShm::create()?;
        let server = Arc::new(MmioShm::map(fd.as_fd())?);
        let (tx, rx) = mpsc::channel();
        server.notify_host_event();
        server.notify_host_event();
        let worker = server.clone();
        let srv = thread::spawn(move || {
            worker.serve_with_events(
                |_, _| 0,
                |_, _, _| {},
                || {
                    tx.send(()).unwrap();
                },
            )
        });
        let first = rx.recv_timeout(Duration::from_secs(2));
        let duplicate = rx.recv_timeout(Duration::from_millis(20));
        server.notify_host_event();
        let second = rx.recv_timeout(Duration::from_secs(2));
        client.close();
        srv.join().unwrap();
        assert!(first.is_ok() && duplicate.is_err() && second.is_ok());
        Ok(())
    }
}
