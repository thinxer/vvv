//! Multi-process Venus backend running one isolated host worker process per guest context.

use libc::iovec;
use std::collections::{HashMap, HashSet};
use std::ffi::c_int;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use venus_backend::{
    PIPE_FENCE_RECORD_SIZE, BlobFdType, CreateBlobArgs, FenceChannel, RetiredFence, VenusBackend,
    decode_pipe_fence, encode_pipe_fence,
};

use crate::backend::{venus_capset_info, venus_fill_caps};
use crate::context::VenusContext;
use crate::device::VenusDevice;
use crate::device_pool::HostDevicePool;
use crate::generated::vk_sys::{
    VK_COMMAND_TYPE_vkNotifyRingMESA_EXT, VK_COMMAND_TYPE_vkSubmitVirtqueueSeqnoMESA_EXT,
    VK_COMMAND_TYPE_vkWaitRingSeqnoMESA_EXT, VK_COMMAND_TYPE_vkWriteRingExtraMESA_EXT,
};
use crate::resources::{
    VIRGL_RENDERER_BLOB_MEM_GUEST, VIRGL_RENDERER_BLOB_MEM_HOST3D,
    VIRGL_RENDERER_BLOB_MEM_HOST3D_GUEST, VIRGL_RENDERER_MAP_CACHE_CACHED,
    VIRGL_RENDERER_MAP_CACHE_MASK, VIRGL_RENDERER_MAP_CACHE_NONE, VIRTGPU_DRM_CAPSET_VENUS,
    clone_fd, raw_iovec_total_size,
};
use crate::vram_budget::{MAX_VRAM_BUDGET_SLOTS, VramBudget};
use crate::vulkan::VulkanLibrary;

pub const WORKER_CTRL_FD: RawFd = 3;
pub const WORKER_FENCE_FD: RawFd = 4;

const VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK: u32 = 0xff;
const MAX_MSG_PAYLOAD: usize = 64 * 1024 * 1024;
const REQ_HDR_LEN: usize = 8;
const REP_HDR_LEN: usize = 12;
const REQ_FLAG_NO_REPLY: u8 = 1 << 0;

const OP_INIT: u8 = 1;
const OP_SUBMIT_CMD: u8 = 2;
const OP_CREATE_BLOB: u8 = 3;
const OP_ATTACH_RESOURCE: u8 = 4;
const OP_DETACH_RESOURCE: u8 = 5;
const OP_CREATE_FENCE: u8 = 6;
const OP_SYNC_BLOB: u8 = 7;
const OP_RELEASE_BLOB_SYNC: u8 = 8;

#[inline]
fn last_neg_errno() -> i32 {
    -io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

#[inline]
fn blob_fd_type_to_u8(t: BlobFdType) -> u8 {
    match t {
        BlobFdType::Dmabuf => 0,
        BlobFdType::Opaque => 1,
        BlobFdType::Shm => 2,
    }
}

#[inline]
fn blob_fd_type_from_u8(v: u8) -> Option<BlobFdType> {
    match v {
        0 => Some(BlobFdType::Dmabuf),
        1 => Some(BlobFdType::Opaque),
        2 => Some(BlobFdType::Shm),
        _ => None,
    }
}

#[repr(C, align(8))]
struct CmsgAlignedBuf([u8; 128]);

fn send_msg(sock: RawFd, hdr: &[u8], payload: &[u8], fd: Option<RawFd>) -> Result<(), i32> {
    let total = hdr.len() + payload.len();
    let mut sent = 0usize;
    while sent < total {
        let mut iovs = [
            iovec {
                iov_base: ptr::null_mut(),
                iov_len: 0,
            },
            iovec {
                iov_base: ptr::null_mut(),
                iov_len: 0,
            },
        ];
        let mut iov_cnt = 0usize;
        if sent < hdr.len() {
            iovs[iov_cnt] = iovec {
                iov_base: hdr[sent..].as_ptr().cast_mut().cast(),
                iov_len: hdr.len() - sent,
            };
            iov_cnt += 1;
            if !payload.is_empty() {
                iovs[iov_cnt] = iovec {
                    iov_base: payload.as_ptr().cast_mut().cast(),
                    iov_len: payload.len(),
                };
                iov_cnt += 1;
            }
        } else {
            let p_off = sent - hdr.len();
            iovs[iov_cnt] = iovec {
                iov_base: payload[p_off..].as_ptr().cast_mut().cast(),
                iov_len: payload.len() - p_off,
            };
            iov_cnt += 1;
        }

        let mut cbuf = CmsgAlignedBuf([0u8; 128]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = iovs.as_mut_ptr();
        msg.msg_iovlen = iov_cnt as _;

        if sent == 0
            && let Some(raw_fd) = fd
        {
            let cmsg_len = unsafe { libc::CMSG_LEN(size_of::<RawFd>() as u32) };
            let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) };
            debug_assert!(cmsg_space as usize <= cbuf.0.len());
            msg.msg_control = cbuf.0.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_space as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = cmsg_len as _;
                ptr::copy_nonoverlapping(
                    (&raw_fd as *const RawFd).cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    size_of::<RawFd>(),
                );
            }
        }

        let n = unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(-err.raw_os_error().unwrap_or(libc::EPIPE));
        }
        if n == 0 {
            return Err(-libc::EPIPE);
        }
        sent += n as usize;
    }
    Ok(())
}

fn recv_exact_with_optional_fd(
    sock: RawFd,
    buf: &mut [u8],
    fd_out: &mut Option<OwnedFd>,
) -> Result<bool, i32> {
    let mut recvd = 0usize;
    while recvd < buf.len() {
        let mut iov = iovec {
            iov_base: buf[recvd..].as_mut_ptr().cast(),
            iov_len: buf.len() - recvd,
        };
        let mut cbuf = CmsgAlignedBuf([0u8; 128]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.0.len() as _;

        let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(-err.raw_os_error().unwrap_or(libc::EIO));
        }

        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !cmsg.is_null() {
            unsafe {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    let len = (*cmsg).cmsg_len as usize;
                    if len >= hdr_len {
                        let data_len = len - hdr_len;
                        let count = data_len / size_of::<RawFd>();
                        let data = libc::CMSG_DATA(cmsg);
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            ptr::copy_nonoverlapping(
                                data.add(i * size_of::<RawFd>()),
                                (&mut raw as *mut RawFd).cast::<u8>(),
                                size_of::<RawFd>(),
                            );
                            if raw >= 0 {
                                let owned = OwnedFd::from_raw_fd(raw);
                                if fd_out.is_none() {
                                    *fd_out = Some(owned);
                                }
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }

        if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
            return Err(-libc::EIO);
        }

        if n == 0 {
            if recvd == 0 {
                return Ok(false);
            }
            return Err(-libc::ECONNRESET);
        }
        recvd += n as usize;
    }
    Ok(true)
}

fn send_request_with_flags(
    sock: RawFd,
    op: u8,
    flags: u8,
    payload: &[u8],
    fd: Option<RawFd>,
) -> Result<(), i32> {
    if payload.len() > MAX_MSG_PAYLOAD {
        return Err(-libc::EINVAL);
    }
    let mut hdr = [0u8; REQ_HDR_LEN];
    hdr[0] = op;
    hdr[1] = u8::from(fd.is_some());
    hdr[2] = flags;
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    send_msg(sock, &hdr, payload, fd)
}

fn send_request(sock: RawFd, op: u8, payload: &[u8], fd: Option<RawFd>) -> Result<(), i32> {
    send_request_with_flags(sock, op, 0, payload, fd)
}

fn send_request_no_reply(
    sock: RawFd,
    op: u8,
    payload: &[u8],
    fd: Option<RawFd>,
) -> Result<(), i32> {
    send_request_with_flags(sock, op, REQ_FLAG_NO_REPLY, payload, fd)
}

fn send_reply(sock: RawFd, status: i32, payload: &[u8], fd: Option<RawFd>) -> Result<(), i32> {
    if payload.len() > MAX_MSG_PAYLOAD {
        return Err(-libc::EINVAL);
    }
    let mut hdr = [0u8; REP_HDR_LEN];
    hdr[0..4].copy_from_slice(&status.to_le_bytes());
    hdr[4] = u8::from(fd.is_some());
    hdr[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    send_msg(sock, &hdr, payload, fd)
}

fn recv_request(sock: RawFd) -> Result<Option<(u8, u8, Vec<u8>, Option<OwnedFd>)>, i32> {
    let mut hdr = [0u8; REQ_HDR_LEN];
    let mut fd_out = None;
    if !recv_exact_with_optional_fd(sock, &mut hdr, &mut fd_out)? {
        return Ok(None);
    }
    let op = hdr[0];
    let has_fd = hdr[1] != 0;
    let flags = hdr[2];
    let payload_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if payload_len > MAX_MSG_PAYLOAD {
        return Err(-libc::EMSGSIZE);
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 && !recv_exact_with_optional_fd(sock, &mut payload, &mut fd_out)? {
        return Err(-libc::ECONNRESET);
    }
    if has_fd && fd_out.is_none() {
        return Err(-libc::EPROTO);
    }
    Ok(Some((op, flags, payload, fd_out)))
}

fn recv_reply(sock: RawFd) -> Result<(i32, Vec<u8>, Option<OwnedFd>), i32> {
    let mut hdr = [0u8; REP_HDR_LEN];
    let mut fd_out = None;
    if !recv_exact_with_optional_fd(sock, &mut hdr, &mut fd_out)? {
        return Err(-libc::EPIPE);
    }
    let status = i32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let has_fd = hdr[4] != 0;
    let payload_len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
    if payload_len > MAX_MSG_PAYLOAD {
        return Err(-libc::EMSGSIZE);
    }
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 && !recv_exact_with_optional_fd(sock, &mut payload, &mut fd_out)? {
        return Err(-libc::ECONNRESET);
    }
    if has_fd && fd_out.is_none() {
        return Err(-libc::EPROTO);
    }
    Ok((status, payload, fd_out))
}

fn rpc_call(
    sock: RawFd,
    op: u8,
    payload: &[u8],
    fd: Option<RawFd>,
) -> Result<(Vec<u8>, Option<OwnedFd>), i32> {
    send_request(sock, op, payload, fd)?;
    let (status, rep_payload, rep_fd) = recv_reply(sock)?;
    if status < 0 {
        return Err(status);
    }
    Ok((rep_payload, rep_fd))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PipelineMode {
    /// Non-blocking ring control commands with no guest-visible synchronous memory writes.
    NoWait,
    /// Ring control commands that may write shared memory or block on ring progress;
    /// safe to pipeline only when followed by an async fence on the same FIFO worker socket.
    FenceOrdered,
    /// Must execute synchronously before returning to the guest.
    Sync,
}

#[allow(non_upper_case_globals)]
fn cmd_stream_pipeline_mode(cmd_words: &[u32]) -> PipelineMode {
    if cmd_words.is_empty() {
        return PipelineMode::Sync;
    }
    let mut mode = PipelineMode::NoWait;
    let mut i = 0usize;
    while i < cmd_words.len() {
        if i + 2 > cmd_words.len() {
            return PipelineMode::Sync;
        }
        let cmd_type = cmd_words[i] as i32;
        let cmd_flags = cmd_words[i + 1];
        if cmd_flags != 0 {
            return PipelineMode::Sync;
        }
        let step = match cmd_type {
            VK_COMMAND_TYPE_vkNotifyRingMESA_EXT
            | VK_COMMAND_TYPE_vkSubmitVirtqueueSeqnoMESA_EXT => 6,
            VK_COMMAND_TYPE_vkWriteRingExtraMESA_EXT => {
                mode = PipelineMode::FenceOrdered;
                7
            }
            VK_COMMAND_TYPE_vkWaitRingSeqnoMESA_EXT => {
                mode = PipelineMode::FenceOrdered;
                6
            }
            _ => return PipelineMode::Sync,
        };
        if i + step > cmd_words.len() {
            return PipelineMode::Sync;
        }
        i += step;
    }
    mode
}

struct WorkerHandle {
    generation: u64,
    ctrl_fd: OwnedFd,
    child: Child,
    budget_slot: Option<usize>,
    has_pipelined_ops: bool,
}

struct MpGlobalResource {
    pub(crate) _transport: Option<crate::vram_budget::TransportCharge>,
    size: u64,
    alloc_size: Option<u64>,
    fd_type: Option<BlobFdType>,
    fd: Option<OwnedFd>,
    map_info: u32,
    has_backing: bool,
    sync_ctx: Option<u32>,
    attached_ctxs: HashSet<u32>,
}

/// Pure-Rust multi-process Venus backend spawning one isolated worker process per guest context.
pub struct ProcessVenusBackend {
    worker_exe: PathBuf,
    fence_rd: OwnedFd,
    fence_wr: OwnedFd,
    fence_partial: [u8; PIPE_FENCE_RECORD_SIZE],
    fence_partial_len: usize,
    next_gen: u64,
    vram_budget: Option<Arc<VramBudget>>,
    free_budget_slots: Vec<usize>,
    workers: HashMap<u32, WorkerHandle>,
    reaping: Vec<(Child, Option<usize>)>,
    resources: HashMap<u32, MpGlobalResource>,
}

impl ProcessVenusBackend {
    pub fn new() -> Result<Self, i32> {
        Self::with_vram_limit(None)
    }

    pub fn with_vram_limit(vram_limit_bytes: Option<u64>) -> Result<Self, i32> {
        Self::with_vram_budget(VramBudget::from_limit(vram_limit_bytes)?)
    }

    pub fn with_vram_budget(budget: Option<Arc<VramBudget>>) -> Result<Self, i32> {
        let worker_exe = std::env::current_exe().map_err(|e| {
            -e.raw_os_error().unwrap_or(libc::ENOENT)
        })?;
        Self::with_exe_and_budget(worker_exe, budget)
    }

    pub fn with_exe(worker_exe: PathBuf) -> Result<Self, i32> {
        Self::with_exe_and_vram_limit(worker_exe, None)
    }

    pub fn with_exe_and_vram_limit(
        worker_exe: PathBuf,
        vram_limit_bytes: Option<u64>,
    ) -> Result<Self, i32> {
        Self::with_exe_and_budget(worker_exe, VramBudget::from_limit(vram_limit_bytes)?)
    }

    fn with_exe_and_budget(
        worker_exe: PathBuf,
        vram_budget: Option<Arc<VramBudget>>,
    ) -> Result<Self, i32> {
        let free_budget_slots = if vram_budget.is_some() {
            (0..MAX_VRAM_BUDGET_SLOTS).rev().collect()
        } else {
            Vec::new()
        };
        let mut fds = [-1 as c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(last_neg_errno());
        }
        let fence_rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let fence_wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let flags = unsafe { libc::fcntl(fence_rd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(last_neg_errno());
        }
        if unsafe { libc::fcntl(fence_rd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0
        {
            return Err(last_neg_errno());
        }

        Ok(Self {
            worker_exe,
            fence_rd,
            fence_wr,
            fence_partial: [0u8; PIPE_FENCE_RECORD_SIZE],
            fence_partial_len: 0,
            next_gen: 1,
            vram_budget,
            free_budget_slots,
            workers: HashMap::new(),
            reaping: Vec::new(),
            resources: HashMap::new(),
        })
    }

    fn reap_zombies(&mut self) {
        let budget = self.vram_budget.as_ref();
        let free_slots = &mut self.free_budget_slots;
        self.reaping.retain_mut(|(child, slot)| {
            let exited = matches!(child.try_wait(), Ok(Some(_)) | Err(_));
            if exited {
                if let Some(s) = slot.take() {
                    if let Some(b) = budget {
                        b.reclaim_worker_slot(s);
                    }
                    free_slots.push(s);
                }
            }
            !exited
        });
    }

    fn drain_fence_records(&mut self) -> Vec<RetiredFence> {
        let mut out = Vec::new();
        let mut buf = [0u8; PIPE_FENCE_RECORD_SIZE * 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.fence_rd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let slice = &buf[..n as usize];
            let mut off = 0usize;
            if self.fence_partial_len > 0 {
                let need = PIPE_FENCE_RECORD_SIZE - self.fence_partial_len;
                if slice.len() < need {
                    self.fence_partial[self.fence_partial_len..self.fence_partial_len + slice.len()]
                        .copy_from_slice(slice);
                    self.fence_partial_len += slice.len();
                    continue;
                }
                self.fence_partial[self.fence_partial_len..PIPE_FENCE_RECORD_SIZE]
                    .copy_from_slice(&slice[..need]);
                let rec = self.fence_partial;
                self.fence_partial_len = 0;
                self.push_if_live_gen(&rec, &mut out);
                off = need;
            }
            while off + PIPE_FENCE_RECORD_SIZE <= slice.len() {
                let rec: &[u8; PIPE_FENCE_RECORD_SIZE] = slice[off..off + PIPE_FENCE_RECORD_SIZE]
                    .try_into()
                    .unwrap();
                self.push_if_live_gen(rec, &mut out);
                off += PIPE_FENCE_RECORD_SIZE;
            }
            if off < slice.len() {
                let rem = slice.len() - off;
                self.fence_partial[..rem].copy_from_slice(&slice[off..]);
                self.fence_partial_len = rem;
            }
        }
        out
    }

    fn push_if_live_gen(&self, rec: &[u8; PIPE_FENCE_RECORD_SIZE], out: &mut Vec<RetiredFence>) {
        let (worker_gen, fence) = decode_pipe_fence(rec);
        let live = if worker_gen == 0 {
            self.workers.contains_key(&fence.ctx_id)
        } else {
            self.workers
                .get(&fence.ctx_id)
                .is_some_and(|w| w.generation == worker_gen)
        };
        if live {
            out.push(fence);
        }
    }
}

impl Drop for ProcessVenusBackend {
    fn drop(&mut self) {
        self.reset();
    }
}

impl VenusBackend for ProcessVenusBackend {
    fn fence_fd(&self) -> Option<&OwnedFd> {
        Some(&self.fence_rd)
    }

    fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
        self.reap_zombies();
        self.drain_fence_records()
    }

    fn get_capset_info(&self, capset_id: u32) -> (u32, u32) {
        venus_capset_info(capset_id)
    }

    fn fill_caps(&self, capset_id: u32, version: u32, out: &mut [u8]) {
        venus_fill_caps(capset_id, version, out)
    }

    fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32> {
        if ctx_id == 0
            || (ctx_flags & !VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK) != 0
            || (ctx_flags & VIRGL_RENDERER_CONTEXT_FLAG_CAPSET_ID_MASK) != VIRTGPU_DRM_CAPSET_VENUS
            || self.workers.contains_key(&ctx_id)
        {
            return Err(-libc::EINVAL);
        }
        self.reap_zombies();

        let thresh = crate::stall_threshold_ms();
        let t0 = (thresh > 0).then(Instant::now);

        let mut sv = [-1 as c_int; 2];
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        } != 0
        {
            return Err(last_neg_errno());
        }
        let parent_fd = unsafe { OwnedFd::from_raw_fd(sv[0]) };
        let child_fd = unsafe { OwnedFd::from_raw_fd(sv[1]) };

        let raw_ctrl = child_fd.as_raw_fd();
        let raw_fence = self.fence_wr.as_raw_fd();

        let mut cmd = Command::new(&self.worker_exe);
        cmd.arg("--venus-worker");
        unsafe {
            cmd.pre_exec(move || {
                let tmp_ctrl = libc::fcntl(raw_ctrl, libc::F_DUPFD_CLOEXEC, 10);
                if tmp_ctrl < 0 {
                    return Err(io::Error::last_os_error());
                }
                let tmp_fence = libc::fcntl(raw_fence, libc::F_DUPFD_CLOEXEC, 10);
                if tmp_fence < 0 {
                    libc::close(tmp_ctrl);
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(tmp_ctrl, WORKER_CTRL_FD) < 0 {
                    let err = io::Error::last_os_error();
                    libc::close(tmp_ctrl);
                    libc::close(tmp_fence);
                    return Err(err);
                }
                if libc::dup2(tmp_fence, WORKER_FENCE_FD) < 0 {
                    let err = io::Error::last_os_error();
                    libc::close(tmp_ctrl);
                    libc::close(tmp_fence);
                    return Err(err);
                }
                libc::close(tmp_ctrl);
                libc::close(tmp_fence);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| -e.raw_os_error().unwrap_or(libc::ENOENT))?;
        drop(child_fd);

        let worker_gen = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1).max(1);

        let budget_slot = if self.vram_budget.is_some() {
            self.free_budget_slots.pop()
        } else {
            None
        };
        let budget_fd = self.vram_budget.as_ref().map(|b| b.fd());

        let mut init_payload = Vec::with_capacity(16 + name.len());
        init_payload.extend_from_slice(&ctx_id.to_le_bytes());
        init_payload.extend_from_slice(&worker_gen.to_le_bytes());
        if budget_fd.is_some() {
            let slot_u32 = budget_slot.unwrap_or(MAX_VRAM_BUDGET_SLOTS) as u32;
            init_payload.extend_from_slice(&slot_u32.to_le_bytes());
        }
        init_payload.extend_from_slice(name);

        if let Err(rc) = rpc_call(parent_fd.as_raw_fd(), OP_INIT, &init_payload, budget_fd) {
            drop(parent_fd);
            let _ = child.kill();
            let _ = child.wait();
            if let Some(s) = budget_slot {
                if let Some(b) = self.vram_budget.as_ref() {
                    b.reclaim_worker_slot(s);
                }
                self.free_budget_slots.push(s);
            }
            return Err(rc);
        }

        let ctx_name = String::from_utf8_lossy(name).trim_end_matches('\0').to_owned();
        let pid = child.id();
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] worker_spawn ctx={} name={:?} pid={} elapsed={:.1}ms",
                    crate::monotonic_secs(),
                    ctx_id,
                    ctx_name,
                    pid,
                    elapsed_ms,
                );
            }
        }

        self.workers.insert(
            ctx_id,
            WorkerHandle {
                generation: worker_gen,
                ctrl_fd: parent_fd,
                child,
                budget_slot,
                has_pipelined_ops: false,
            },
        );
        Ok(())
    }

    fn ctx_destroy(&mut self, ctx_id: u32) {
        if let Some(handle) = self.workers.remove(&ctx_id) {
            drop(handle.ctrl_fd);
            self.reaping.push((handle.child, handle.budget_slot));
        }
        self.reap_zombies();
        for res in self.resources.values_mut() {
            res.attached_ctxs.remove(&ctx_id);
            if res.sync_ctx == Some(ctx_id) {
                res.sync_ctx = None;
            }
        }
    }

    fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32) {
        let Some(worker) = self.workers.get_mut(&ctx_id) else {
            return;
        };
        let Some(res) = self.resources.get_mut(&res_id) else {
            return;
        };
        if res.attached_ctxs.contains(&ctx_id) {
            return;
        }
        let (Some(fd_type), Some(fd)) = (res.fd_type, res.fd.as_ref()) else {
            return;
        };
        let attach_size = res.alloc_size.unwrap_or(res.size).max(res.size);
        let mut payload = [0u8; 16];
        payload[0..4].copy_from_slice(&res_id.to_le_bytes());
        payload[4] = blob_fd_type_to_u8(fd_type);
        payload[8..16].copy_from_slice(&attach_size.to_le_bytes());

        if rpc_call(
            worker.ctrl_fd.as_raw_fd(),
            OP_ATTACH_RESOURCE,
            &payload,
            Some(fd.as_raw_fd()),
        )
        .is_ok()
        {
            worker.has_pipelined_ops = false;
            res.attached_ctxs.insert(ctx_id);
        }
    }

    fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32) {
        let Some(worker) = self.workers.get_mut(&ctx_id) else {
            return;
        };
        if let Some(res) = self.resources.get_mut(&res_id) {
            res.attached_ctxs.remove(&ctx_id);
        }
        if send_request_no_reply(
            worker.ctrl_fd.as_raw_fd(),
            OP_DETACH_RESOURCE,
            &res_id.to_le_bytes(),
            None,
        )
        .is_ok()
        {
            worker.has_pipelined_ops = true;
        }
    }

    fn submit_cmd(&mut self, ctx_id: u32, cmd_words: &[u32], in_fences: &[u64]) -> Result<(), i32> {
        self.submit_cmd_with_fence(ctx_id, cmd_words, in_fences, None)
            .map(|_| ())
    }

    fn submit_cmd_with_fence(
        &mut self,
        ctx_id: u32,
        cmd_words: &[u32],
        _in_fences: &[u64],
        fence: Option<(u32, u32, u64)>,
    ) -> Result<bool, i32> {
        let Some(worker) = self.workers.get_mut(&ctx_id) else {
            return Err(-libc::EINVAL);
        };
        let payload: Vec<u8>;
        let bytes: &[u8] = if cfg!(target_endian = "little") {
            unsafe {
                std::slice::from_raw_parts(cmd_words.as_ptr().cast::<u8>(), cmd_words.len() * 4)
            }
        } else {
            payload = cmd_words.iter().flat_map(|w| w.to_le_bytes()).collect();
            &payload
        };
        let can_pipeline = match cmd_stream_pipeline_mode(cmd_words) {
            PipelineMode::NoWait => true,
            PipelineMode::FenceOrdered => fence.is_some(),
            PipelineMode::Sync => false,
        };
        if can_pipeline {
            send_request_no_reply(worker.ctrl_fd.as_raw_fd(), OP_SUBMIT_CMD, bytes, None)?;
            worker.has_pipelined_ops = true;
            if let Some((flags, ring_idx, fence_id)) = fence {
                let mut req = [0u8; 16];
                req[0..4].copy_from_slice(&flags.to_le_bytes());
                req[4..8].copy_from_slice(&ring_idx.to_le_bytes());
                req[8..16].copy_from_slice(&fence_id.to_le_bytes());
                if send_request_no_reply(worker.ctrl_fd.as_raw_fd(), OP_CREATE_FENCE, &req, None)
                    .is_ok()
                {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        rpc_call(worker.ctrl_fd.as_raw_fd(), OP_SUBMIT_CMD, bytes, None)?;
        worker.has_pipelined_ops = false;
        Ok(false)
    }

    fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32> {
        if args.res_handle == 0
            || self.resources.contains_key(&args.res_handle)
            || args.size == 0
        {
            return Err(-libc::EINVAL);
        }
        let (has_host, has_guest) = match args.blob_mem {
            VIRGL_RENDERER_BLOB_MEM_GUEST => (false, true),
            VIRGL_RENDERER_BLOB_MEM_HOST3D => (true, false),
            VIRGL_RENDERER_BLOB_MEM_HOST3D_GUEST => (true, true),
            _ => return Err(-libc::EINVAL),
        };
        if has_guest {
            if unsafe { raw_iovec_total_size(args.iovecs, args.num_iovs) } < args.size as usize {
                return Err(-libc::EINVAL);
            }
        } else if args.num_iovs != 0 {
            return Err(-libc::EINVAL);
        }
        let has_backing = args.num_iovs > 0 && !args.iovecs.is_null();

        if !has_host {
            self.resources.insert(
                args.res_handle,
                MpGlobalResource {
                    _transport: None,
                    size: args.size,
                    alloc_size: None,
                    fd_type: None,
                    fd: None,
                    map_info: VIRGL_RENDERER_MAP_CACHE_CACHED,
                    has_backing,
                    sync_ctx: None,
                    attached_ctxs: HashSet::new(),
                },
            );
            return Ok(());
        }

        let Some(worker) = self.workers.get_mut(&args.ctx_id) else {
            return Err(-libc::EINVAL);
        };
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&args.res_handle.to_le_bytes());
        req[4..8].copy_from_slice(&args.blob_flags.to_le_bytes());
        req[8..16].copy_from_slice(&args.blob_id.to_le_bytes());
        req[16..24].copy_from_slice(&args.size.to_le_bytes());

        let (rep, rep_fd) = rpc_call(worker.ctrl_fd.as_raw_fd(), OP_CREATE_BLOB, &req, None)?;
        worker.has_pipelined_ops = false;
        if rep.len() != 16 {
            return Err(-libc::EPROTO);
        }
        let Some(fd_type) = blob_fd_type_from_u8(rep[0]) else {
            return Err(-libc::EPROTO);
        };
        let Some(fd) = rep_fd else {
            return Err(-libc::EPROTO);
        };
        let needs_sync = rep[1] != 0;
        let has_alloc_size = rep[2] != 0;
        let map_info = u32::from_le_bytes(rep[4..8].try_into().unwrap());
        let alloc_size = has_alloc_size.then(|| u64::from_le_bytes(rep[8..16].try_into().unwrap()));

        let mut attached_ctxs = HashSet::new();
        attached_ctxs.insert(args.ctx_id);
        self.resources.insert(
            args.res_handle,
            MpGlobalResource {
                _transport: self.vram_budget.as_ref().and_then(|b| b.track_blob(args)),
                size: args.size,
                alloc_size,
                fd_type: Some(fd_type),
                fd: Some(fd),
                map_info,
                has_backing,
                sync_ctx: needs_sync.then_some(args.ctx_id),
                attached_ctxs,
            },
        );
        Ok(())
    }

    fn resource_unref(&mut self, res_id: u32) {
        if let Some(ctx_id) = self.resources.remove(&res_id).and_then(|r| r.sync_ctx)
            && let Some(worker) = self.workers.get_mut(&ctx_id)
            && send_request_no_reply(
                worker.ctrl_fd.as_raw_fd(),
                OP_RELEASE_BLOB_SYNC,
                &res_id.to_le_bytes(),
                None,
            )
            .is_ok()
        {
            worker.has_pipelined_ops = true;
        }
    }

    fn attach_backing(&mut self, res_id: u32, iovecs: *const iovec, num_iovs: u32) -> Result<(), i32> {
        let Some(res) = self.resources.get_mut(&res_id) else {
            return Err(-libc::EINVAL);
        };
        if res.has_backing {
            return Err(-libc::EINVAL);
        }
        if num_iovs > 0 && !iovecs.is_null() {
            res.has_backing = true;
        }
        Ok(())
    }

    fn detach_backing(&mut self, res_id: u32) {
        if let Some(res) = self.resources.get_mut(&res_id) {
            res.has_backing = false;
        }
    }

    fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(-libc::EINVAL);
        };
        let (Some(fd_type), Some(fd)) = (res.fd_type, res.fd.as_ref()) else {
            return Err(-libc::EINVAL);
        };
        Ok((fd_type, clone_fd(fd)?))
    }

    fn blob_alloc_size(&self, res_id: u32) -> Option<u64> {
        let res = self.resources.get(&res_id)?;
        res.alloc_size.or(Some(res.size))
    }

    fn sync_blob(&mut self, res_id: u32) -> Result<(), i32> {
        let res = self.resources.get(&res_id).ok_or(-libc::EINVAL)?;
        if res.fd_type != Some(BlobFdType::Opaque) {
            return Ok(());
        }
        let ctx_id = res.sync_ctx.ok_or(-libc::ENODEV)?;
        let worker = self.workers.get_mut(&ctx_id).ok_or(-libc::ENODEV)?;
        rpc_call(
            worker.ctrl_fd.as_raw_fd(),
            OP_SYNC_BLOB,
            &res_id.to_le_bytes(),
            None,
        )?;
        worker.has_pipelined_ops = false;
        Ok(())
    }

    fn get_map_info(&self, res_id: u32) -> Result<u32, i32> {
        let Some(res) = self.resources.get(&res_id) else {
            return Err(-libc::EINVAL);
        };
        if (res.map_info & VIRGL_RENDERER_MAP_CACHE_MASK) == VIRGL_RENDERER_MAP_CACHE_NONE {
            return Err(-libc::EINVAL);
        }
        Ok(res.map_info)
    }

    fn create_context_fence(
        &mut self,
        ctx_id: u32,
        flags: u32,
        ring_idx: u32,
        fence_id: u64,
    ) -> Result<(), i32> {
        let Some(worker) = self.workers.get_mut(&ctx_id) else {
            return Err(-libc::EINVAL);
        };
        if ring_idx == 0 && !worker.has_pipelined_ops {
            let rec = encode_pipe_fence(
                worker.generation,
                RetiredFence {
                    ctx_id,
                    ring_idx: 0,
                    fence_id,
                },
            );
            let mut off = 0usize;
            while off < rec.len() {
                let n = unsafe {
                    libc::write(
                        self.fence_wr.as_raw_fd(),
                        rec[off..].as_ptr().cast(),
                        rec.len() - off,
                    )
                };
                if n > 0 {
                    off += n as usize;
                } else if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                } else {
                    return Err(last_neg_errno());
                }
            }
            return Ok(());
        }
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&flags.to_le_bytes());
        req[4..8].copy_from_slice(&ring_idx.to_le_bytes());
        req[8..16].copy_from_slice(&fence_id.to_le_bytes());
        send_request_no_reply(worker.ctrl_fd.as_raw_fd(), OP_CREATE_FENCE, &req, None)?;
        worker.has_pipelined_ops = true;
        Ok(())
    }

    fn reset(&mut self) {
        let handles: Vec<WorkerHandle> = self.workers.drain().map(|(_, w)| w).collect();
        for w in handles {
            drop(w.ctrl_fd);
            self.reaping.push((w.child, w.budget_slot));
        }
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            self.reap_zombies();
            if self.reaping.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for (mut child, slot) in self.reaping.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(s) = slot {
                if let Some(b) = self.vram_budget.as_ref() {
                    b.reclaim_worker_slot(s);
                }
                self.free_budget_slots.push(s);
            }
        }
        self.resources.clear();
        self.fence_partial_len = 0;
        let _ = self.drain_fence_records();
    }
}

fn adopt_fd_cloexec(fd: RawFd) -> Result<OwnedFd, String> {
    if fd < 0 {
        return Err(format!("invalid inherited fd {fd}"));
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!(
            "fcntl(F_GETFD, {fd}) failed: {}",
            io::Error::last_os_error()
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return Err(format!(
            "fcntl(F_SETFD, {fd}) failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn run_worker_from_inherited_fds(ctrl_fd: RawFd, fence_fd: RawFd) -> Result<(), String> {
    let ctrl = adopt_fd_cloexec(ctrl_fd)?;
    let fence = adopt_fd_cloexec(fence_fd)?;
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    run_worker_loop(ctrl, fence, || VulkanLibrary::load().map(Arc::new))
}

pub fn run_worker_loop<F>(
    ctrl_fd: OwnedFd,
    fence_fd: OwnedFd,
    load_vulkan: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<Arc<VulkanLibrary>, i32>,
{
    let sock = ctrl_fd.as_raw_fd();
    let Some((op, _init_flags, payload, init_fd)) =
        recv_request(sock).map_err(|e| format!("worker failed reading init request: {e}"))?
    else {
        return Ok(());
    };
    if op != OP_INIT || payload.len() < 12 {
        let _ = send_reply(sock, -libc::EINVAL, &[], None);
        return Err(format!("invalid worker init message op={op} len={}", payload.len()));
    }
    let ctx_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let worker_gen = u64::from_le_bytes(payload[4..12].try_into().unwrap());
    let (vram_budget, name) = if let Some(budget_fd) = init_fd {
        if payload.len() < 16 {
            let _ = send_reply(sock, -libc::EINVAL, &[], None);
            return Err(format!("invalid worker init budget payload len={}", payload.len()));
        }
        let slot = u32::from_le_bytes(payload[12..16].try_into().unwrap()) as usize;
        let budget = match VramBudget::from_fd(budget_fd, slot) {
            Ok(b) => Some(b),
            Err(rc) => {
                let _ = send_reply(sock, rc, &[], None);
                return Err(format!("worker vram budget mmap failed: {rc}"));
            }
        };
        (budget, &payload[16..])
    } else {
        (None, &payload[12..])
    };

    let vulkan = match load_vulkan() {
        Ok(vk) => vk,
        Err(rc) => {
            let _ = send_reply(sock, rc, &[], None);
            return Err(format!("worker vulkan load failed: {rc}"));
        }
    };
    let fences = FenceChannel::with_pipe_writer(fence_fd, worker_gen);
    let worker_fences = fences.clone();
    let pool = Arc::new(HostDevicePool::with_sharing(false));
    let ctx = VenusContext::with_pool_and_budget(ctx_id, name, vulkan, pool, fences, vram_budget);
    let mut sync_devs: HashMap<u32, Weak<VenusDevice>> = HashMap::new();

    if send_reply(sock, 0, &[], None).is_err() {
        ctx.destroy();
        return Ok(());
    }

    loop {
        match recv_request(sock) {
            Ok(None) => break,
            Ok(Some((op, req_flags, payload, fd))) => {
                let no_reply = (req_flags & REQ_FLAG_NO_REPLY) != 0;
                match op {
                    OP_SUBMIT_CMD => {
                        if payload.len() % 4 != 0 {
                            if !no_reply && send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        }
                        let aligned_words: Vec<u32>;
                        let words: &[u32] = if cfg!(target_endian = "little")
                            && (payload.as_ptr() as usize) % 4 == 0
                        {
                            unsafe {
                                std::slice::from_raw_parts(
                                    payload.as_ptr().cast::<u32>(),
                                    payload.len() / 4,
                                )
                            }
                        } else {
                            aligned_words = payload
                                .chunks_exact(4)
                                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                                .collect();
                            &aligned_words
                        };
                        let status = match ctx.submit_cmd(words) {
                            Ok(()) => 0,
                            Err(rc) => rc,
                        };
                        if !no_reply && send_reply(sock, status, &[], None).is_err() {
                            break;
                        }
                    }
                    OP_CREATE_BLOB => {
                        if payload.len() != 24 {
                            if send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        }
                        let res_handle = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let blob_flags = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                        let blob_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                        let size = u64::from_le_bytes(payload[16..24].try_into().unwrap());
                        match ctx.create_resource(res_handle, blob_id, size, blob_flags) {
                            Ok((fd_type, blob_fd, map_info, alloc_size, sync_dev)) => {
                                let needs_sync = sync_dev.is_some();
                                if let Some(dev_w) = sync_dev {
                                    sync_devs.insert(res_handle, dev_w);
                                }
                                let mut rep = [0u8; 16];
                                rep[0] = blob_fd_type_to_u8(fd_type);
                                rep[1] = u8::from(needs_sync);
                                rep[2] = u8::from(alloc_size.is_some());
                                rep[4..8].copy_from_slice(&map_info.to_le_bytes());
                                rep[8..16].copy_from_slice(&alloc_size.unwrap_or(0).to_le_bytes());
                                if send_reply(sock, 0, &rep, Some(blob_fd.as_raw_fd())).is_err() {
                                    break;
                                }
                            }
                            Err(rc) => {
                                if send_reply(sock, rc, &[], None).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    OP_ATTACH_RESOURCE => {
                        if payload.len() != 16 {
                            if send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        }
                        let res_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let Some(fd_type) = blob_fd_type_from_u8(payload[4]) else {
                            if send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        };
                        let size = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                        let Some(fd) = fd else {
                            if send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        };
                        let status = match ctx.import_resource_if_absent(res_id, fd_type, fd, size) {
                            Ok(()) => 0,
                            Err(rc) => rc,
                        };
                        if send_reply(sock, status, &[], None).is_err() {
                            break;
                        }
                    }
                    OP_DETACH_RESOURCE => {
                        if payload.len() != 4 {
                            if !no_reply && send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        }
                        let res_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        // Closing a GEM handle can detach and later reattach a live
                        // scanout. Only final blob unref releases the sync owner.
                        ctx.destroy_resource(res_id);
                        if !no_reply && send_reply(sock, 0, &[], None).is_err() {
                            break;
                        }
                    }
                    OP_CREATE_FENCE => {
                        if payload.len() != 16 {
                            if !no_reply && send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                                break;
                            }
                            continue;
                        }
                        let flags = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let ring_idx = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                        let fence_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                        let res = ctx.submit_fence(flags, ring_idx, fence_id);
                        if no_reply {
                            if res.is_err() {
                                // Parent already queued this fence in pending_fences; retire it
                                // immediately on error so the guest never hangs.
                                worker_fences.push(RetiredFence {
                                    ctx_id,
                                    ring_idx,
                                    fence_id,
                                });
                            }
                        } else {
                            let status = res.err().unwrap_or(0);
                            if send_reply(sock, status, &[], None).is_err() {
                                break;
                            }
                        }
                    }
                    OP_SYNC_BLOB | OP_RELEASE_BLOB_SYNC => {
                        if payload.len() != 4 {
                            if !(op == OP_RELEASE_BLOB_SYNC && no_reply)
                                && send_reply(sock, -libc::EINVAL, &[], None).is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        let res_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                        let status = if op == OP_RELEASE_BLOB_SYNC {
                            sync_devs.remove(&res_id);
                            0
                        } else {
                            sync_devs
                                .get(&res_id)
                                .and_then(Weak::upgrade)
                                .ok_or(-libc::ENODEV)
                                .and_then(|dev| dev.sync_scanout())
                                .err()
                                .unwrap_or(0)
                        };
                        if !(op == OP_RELEASE_BLOB_SYNC && no_reply)
                            && send_reply(sock, status, &[], None).is_err()
                        {
                            break;
                        }
                    }
                    _ => {
                        if !no_reply && send_reply(sock, -libc::EINVAL, &[], None).is_err() {
                            break;
                        }
                    }
                }
            }
            Err(_) => break,
        }
    }

    ctx.destroy();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use venus_backend::BLOB_FLAG_USE_MAPPABLE;

    use crate::context::test_icd::mock_vulkan;
    use crate::cs::CsEncoder;
    use crate::generated::vk_sys::*;
    use crate::generated::wire_structs::vn_encode_VkCommandStreamDescriptionMESA;
    use crate::resources::{create_memfd_sealed, MappedMemory};

    fn unix_pair() -> (OwnedFd, OwnedFd) {
        let mut sv = [-1 as c_int; 2];
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                0,
                sv.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) }
    }

    fn pipe_pair() -> (OwnedFd, OwnedFd) {
        let mut fds = [-1 as c_int; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let rd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wr = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let flags = unsafe { libc::fcntl(rd.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(rd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        (rd, wr)
    }

    #[test]
    fn scm_rights_roundtrip_preserves_fd_and_sets_cloexec() {
        let (a, b) = unix_pair();
        let memfd = create_memfd_sealed(c"mp-test", 4096).unwrap();
        {
            let dup = clone_fd(&memfd).unwrap();
            let mut file = std::fs::File::from(dup);
            file.write_all(b"hello-scm-rights").unwrap();
        }

        send_request(a.as_raw_fd(), OP_ATTACH_RESOURCE, b"payload-data", Some(memfd.as_raw_fd())).unwrap();
        let (op, req_flags, payload, recv_fd) = recv_request(b.as_raw_fd()).unwrap().unwrap();
        assert_eq!(op, OP_ATTACH_RESOURCE);
        assert_eq!(req_flags, 0);
        assert_eq!(payload, b"payload-data");
        let got_fd = recv_fd.expect("expected received fd");
        let fd_flags = unsafe { libc::fcntl(got_fd.as_raw_fd(), libc::F_GETFD) };
        assert!(fd_flags >= 0);
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "received fd must have FD_CLOEXEC");

        let mut f = std::fs::File::from(got_fd);
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = [0u8; 16];
        f.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello-scm-rights");
    }

    #[test]
    fn worker_loop_handles_blob_attach_submit_and_fence_pipe_with_mock_vulkan() {
        let (p1, c1) = unix_pair();
        let (p2, c2) = unix_pair();
        let (fence_rd, fence_wr) = pipe_pair();
        let fence_wr1 = clone_fd(&fence_wr).unwrap();
        let fence_wr2 = clone_fd(&fence_wr).unwrap();

        let h1 = thread::spawn(move || run_worker_loop(c1, fence_wr1, || Ok(mock_vulkan())));
        let h2 = thread::spawn(move || run_worker_loop(c2, fence_wr2, || Ok(mock_vulkan())));

        // Init worker 1 (gen=10) and worker 2 (gen=20).
        let mut init1 = Vec::new();
        init1.extend_from_slice(&1u32.to_le_bytes());
        init1.extend_from_slice(&10u64.to_le_bytes());
        init1.extend_from_slice(b"ctx-one\0");
        rpc_call(p1.as_raw_fd(), OP_INIT, &init1, None).unwrap();

        let mut init2 = Vec::new();
        init2.extend_from_slice(&2u32.to_le_bytes());
        init2.extend_from_slice(&20u64.to_le_bytes());
        init2.extend_from_slice(b"ctx-two\0");
        rpc_call(p2.as_raw_fd(), OP_INIT, &init2, None).unwrap();

        // Missing sync ownership must propagate to the caller, even after
        // a successful final unref. A stale ID must never imply completion.
        let id = 7u32.to_le_bytes();
        rpc_call(p1.as_raw_fd(), OP_RELEASE_BLOB_SYNC, &id, None).unwrap();
        assert_eq!(
            rpc_call(p1.as_raw_fd(), OP_SYNC_BLOB, &id, None).unwrap_err(),
            -libc::ENODEV
        );

        // Worker 1 creates a blob_id=0 shmem resource and returns fd via SCM_RIGHTS.
        let mut cblob = [0u8; 24];
        cblob[0..4].copy_from_slice(&7u32.to_le_bytes());
        cblob[4..8].copy_from_slice(&BLOB_FLAG_USE_MAPPABLE.to_le_bytes());
        cblob[8..16].copy_from_slice(&0u64.to_le_bytes());
        cblob[16..24].copy_from_slice(&4096u64.to_le_bytes());
        let (rep, blob_fd_opt) = rpc_call(p1.as_raw_fd(), OP_CREATE_BLOB, &cblob, None).unwrap();
        assert_eq!(rep.len(), 16);
        assert_eq!(blob_fd_type_from_u8(rep[0]), Some(BlobFdType::Shm));
        let blob_fd = blob_fd_opt.expect("expected blob shmem fd");

        // Attach that blob to worker 2 over SCM_RIGHTS, then execute Venus commands into it.
        let mut attach = [0u8; 16];
        attach[0..4].copy_from_slice(&7u32.to_le_bytes());
        attach[4] = blob_fd_type_to_u8(BlobFdType::Shm);
        attach[8..16].copy_from_slice(&4096u64.to_le_bytes());
        rpc_call(
            p2.as_raw_fd(),
            OP_ATTACH_RESOURCE,
            &attach,
            Some(blob_fd.as_raw_fd()),
        )
        .unwrap();

        let mut cmd_buf = [0u8; 128];
        let enc = CsEncoder::new(Arc::new(AtomicBool::new(false)));
        unsafe { enc.set_stream(0, cmd_buf.as_mut_ptr(), cmd_buf.len(), 0, cmd_buf.len()) };
        {
            let desc = VkCommandStreamDescriptionMESA {
                resourceId: 7,
                offset: 0,
                size: 4096,
            };
            let mut g = enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkSetReplyCommandStreamMESA_EXT);
            g.write_i32(0);
            g.write_simple_pointer(true);
            unsafe { vn_encode_VkCommandStreamDescriptionMESA(&mut g, &desc) };
        }
        {
            let mut g = enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkSeekReplyCommandStreamMESA_EXT);
            g.write_i32(0);
            g.write_u64(0);
        }
        {
            let mut g = enc.acquire().unwrap();
            g.write_i32(VK_COMMAND_TYPE_vkEnumerateInstanceVersion_EXT);
            g.write_i32(VK_COMMAND_GENERATE_REPLY_BIT_EXT as i32);
            g.write_simple_pointer(true);
        }
        let len = enc.position();
        rpc_call(p2.as_raw_fd(), OP_SUBMIT_CMD, &cmd_buf[..len], None).unwrap();

        let mapped = MappedMemory::map_fd(blob_fd.as_raw_fd(), 4096).unwrap();
        let words = unsafe { std::slice::from_raw_parts(mapped.as_mut_ptr().cast::<u32>(), 5) };
        assert_eq!(words[0], VK_COMMAND_TYPE_vkEnumerateInstanceVersion_EXT as u32);
        assert_eq!(words[1], VK_SUCCESS as u32);
        assert_eq!(words[2], 1);
        assert_eq!(words[4], VK_API_VERSION_1_3);

        // Retire ring_idx=0 fence through worker 2's shared pipe writer, plus one stale generation record.
        let mut fence_req = [0u8; 16];
        fence_req[0..4].copy_from_slice(&0u32.to_le_bytes());
        fence_req[4..8].copy_from_slice(&0u32.to_le_bytes());
        fence_req[8..16].copy_from_slice(&99u64.to_le_bytes());
        rpc_call(p2.as_raw_fd(), OP_CREATE_FENCE, &fence_req, None).unwrap();

        let stale = encode_pipe_fence(
            9, // old generation for ctx 2
            RetiredFence {
                ctx_id: 2,
                ring_idx: 0,
                fence_id: 555,
            },
        );
        assert_eq!(
            unsafe { libc::write(fence_wr.as_raw_fd(), stale.as_ptr().cast(), stale.len()) },
            PIPE_FENCE_RECORD_SIZE as isize
        );

        let mut backend = ProcessVenusBackend {
            worker_exe: PathBuf::from("/bin/true"),
            fence_rd,
            fence_wr,
            fence_partial: [0u8; PIPE_FENCE_RECORD_SIZE],
            fence_partial_len: 0,
            next_gen: 21,
            vram_budget: None,
            free_budget_slots: Vec::new(),
            workers: HashMap::new(),
            reaping: Vec::new(),
            resources: HashMap::new(),
        };
        backend.workers.insert(
            2,
            WorkerHandle {
                generation: 20,
                ctrl_fd: p2,
                child: Command::new("/bin/true").spawn().unwrap(),
                budget_slot: None,
                has_pipelined_ops: false,
            },
        );
        let retired = backend.take_retired_fences();
        assert_eq!(
            retired,
            vec![RetiredFence {
                ctx_id: 2,
                ring_idx: 0,
                fence_id: 99,
            }]
        );

        drop(p1);
        backend.workers.clear(); // closes p2
        backend.reset();
        h1.join().unwrap().unwrap();
        h2.join().unwrap().unwrap();
    }

    #[test]
    fn cmd_stream_pipeline_mode_classifies_ring_ops_and_rejects_sync_or_replies() {
        assert_eq!(cmd_stream_pipeline_mode(&[]), PipelineMode::Sync);
        let notify = [
            VK_COMMAND_TYPE_vkNotifyRingMESA_EXT as u32,
            0,
            1,
            0,
            2,
            0,
        ];
        assert_eq!(cmd_stream_pipeline_mode(&notify), PipelineMode::NoWait);

        let mut submit_vq_and_notify = vec![
            VK_COMMAND_TYPE_vkSubmitVirtqueueSeqnoMESA_EXT as u32,
            0,
            1,
            0,
            9,
            0,
        ];
        submit_vq_and_notify.extend_from_slice(&notify);
        assert_eq!(
            cmd_stream_pipeline_mode(&submit_vq_and_notify),
            PipelineMode::NoWait
        );

        let wait_ring = [
            VK_COMMAND_TYPE_vkWaitRingSeqnoMESA_EXT as u32,
            0,
            1,
            0,
            4,
            0,
        ];
        assert_eq!(
            cmd_stream_pipeline_mode(&wait_ring),
            PipelineMode::FenceOrdered
        );

        let write_extra = [
            VK_COMMAND_TYPE_vkWriteRingExtraMESA_EXT as u32,
            0,
            1,
            0,
            8,
            0,
            42,
        ];
        assert_eq!(
            cmd_stream_pipeline_mode(&write_extra),
            PipelineMode::FenceOrdered
        );

        // Reply bit or truncated stream or unknown command must remain synchronous.
        let notify_with_reply = [
            VK_COMMAND_TYPE_vkNotifyRingMESA_EXT as u32,
            VK_COMMAND_GENERATE_REPLY_BIT_EXT as u32,
            1,
            0,
            2,
            0,
        ];
        assert_eq!(
            cmd_stream_pipeline_mode(&notify_with_reply),
            PipelineMode::Sync
        );
        assert_eq!(
            cmd_stream_pipeline_mode(&notify[..5]),
            PipelineMode::Sync
        );
        let other = [VK_COMMAND_TYPE_vkExecuteCommandStreamsMESA_EXT as u32, 0, 1, 0];
        assert_eq!(cmd_stream_pipeline_mode(&other), PipelineMode::Sync);
    }

    #[test]
    fn pipelined_no_reply_submit_and_fence_preserve_order_and_retire_on_error() {
        let (p1, c1) = unix_pair();
        let (fence_rd, fence_wr) = pipe_pair();
        let fence_wr1 = clone_fd(&fence_wr).unwrap();
        let h1 = thread::spawn(move || run_worker_loop(c1, fence_wr1, || Ok(mock_vulkan())));

        let mut init1 = Vec::new();
        init1.extend_from_slice(&1u32.to_le_bytes());
        init1.extend_from_slice(&33u64.to_le_bytes());
        init1.extend_from_slice(b"ctx-pipe\0");
        rpc_call(p1.as_raw_fd(), OP_INIT, &init1, None).unwrap();

        let mut backend = ProcessVenusBackend {
            worker_exe: PathBuf::from("/bin/true"),
            fence_rd,
            fence_wr,
            fence_partial: [0u8; PIPE_FENCE_RECORD_SIZE],
            fence_partial_len: 0,
            next_gen: 34,
            vram_budget: None,
            free_budget_slots: Vec::new(),
            workers: HashMap::new(),
            reaping: Vec::new(),
            resources: HashMap::new(),
        };
        backend.workers.insert(
            1,
            WorkerHandle {
                generation: 33,
                ctrl_fd: p1,
                child: Command::new("/bin/true").spawn().unwrap(),
                budget_slot: None,
                has_pipelined_ops: false,
            },
        );

        // Pipelined detach + async ring_idx=0 fence + invalid ring_idx=7 fence (must still retire).
        backend.ctx_detach_resource(1, 999);
        assert!(backend.workers.get(&1).unwrap().has_pipelined_ops);
        backend.create_context_fence(1, 0, 0, 101).unwrap();
        backend.create_context_fence(1, 0, 7, 102).unwrap();

        // Sync create_blob acts as a FIFO barrier and clears has_pipelined_ops.
        backend
            .create_blob(&CreateBlobArgs {
                res_handle: 50,
                ctx_id: 1,
                blob_mem: VIRGL_RENDERER_BLOB_MEM_HOST3D,
                blob_flags: BLOB_FLAG_USE_MAPPABLE,
                blob_id: 0,
                size: 4096,
                iovecs: ptr::null(),
                num_iovs: 0,
            })
            .unwrap();
        assert!(!backend.workers.get(&1).unwrap().has_pipelined_ops);

        let retired = backend.take_retired_fences();
        assert_eq!(
            retired,
            vec![
                RetiredFence {
                    ctx_id: 1,
                    ring_idx: 0,
                    fence_id: 101,
                },
                RetiredFence {
                    ctx_id: 1,
                    ring_idx: 7,
                    fence_id: 102,
                },
            ]
        );

        // Pipelined vkWaitRingSeqnoMESA with async fence submits both without blocking, and
        // worker retires fence 103 even though ring 99 does not exist (sets context fatal).
        let wait_ring = [
            VK_COMMAND_TYPE_vkWaitRingSeqnoMESA_EXT as u32,
            0,
            99,
            0,
            1,
            0,
        ];
        assert!(
            backend
                .submit_cmd_with_fence(1, &wait_ring, &[], Some((0, 0, 103)))
                .unwrap()
        );
        // Wait for worker to process the pipelined commands before closing.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_103 = false;
        while Instant::now() < deadline {
            if backend
                .take_retired_fences()
                .iter()
                .any(|f| f.fence_id == 103)
            {
                got_103 = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(got_103, "pipelined fence 103 must retire");

        backend.workers.clear();
        backend.reset();
        h1.join().unwrap().unwrap();
    }
}
