//! VirtIO-GPU device state machine handling 2D resources natively and Venus blobs via `VenusBackend`.

use crate::backend::{BlobFdType, CreateBlobArgs, VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, VenusBackend, VirglBox};
use crate::edid::build_edid;
use crate::protocol::*;
use vhost_core::vhost::{BackendReq, VhostHandler};
use vhost_core::vring::{DescChain, GuestMemory, Reader, SplitVring, Writer};
use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr;
use std::sync::OnceLock;
use std::time::Instant;

fn stall_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("VVV_TRACE_STALL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    })
}

fn monotonic_secs() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 + (ts.tv_nsec as f64) * 1e-9
}

fn ctrl_cmd_name(type_: u32) -> &'static str {
    match type_ {
        VIRTIO_GPU_CMD_GET_DISPLAY_INFO => "GET_DISPLAY_INFO",
        VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => "RESOURCE_CREATE_2D",
        VIRTIO_GPU_CMD_RESOURCE_UNREF => "RESOURCE_UNREF",
        VIRTIO_GPU_CMD_SET_SCANOUT => "SET_SCANOUT",
        VIRTIO_GPU_CMD_RESOURCE_FLUSH => "RESOURCE_FLUSH",
        VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => "TRANSFER_TO_HOST_2D",
        VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => "RESOURCE_ATTACH_BACKING",
        VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => "RESOURCE_DETACH_BACKING",
        VIRTIO_GPU_CMD_GET_CAPSET_INFO => "GET_CAPSET_INFO",
        VIRTIO_GPU_CMD_GET_CAPSET => "GET_CAPSET",
        VIRTIO_GPU_CMD_GET_EDID => "GET_EDID",
        VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID => "RESOURCE_ASSIGN_UUID",
        VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB => "RESOURCE_CREATE_BLOB",
        VIRTIO_GPU_CMD_SET_SCANOUT_BLOB => "SET_SCANOUT_BLOB",
        VIRTIO_GPU_CMD_CTX_CREATE => "CTX_CREATE",
        VIRTIO_GPU_CMD_CTX_DESTROY => "CTX_DESTROY",
        VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE => "CTX_ATTACH_RESOURCE",
        VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => "CTX_DETACH_RESOURCE",
        VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => "RESOURCE_CREATE_3D",
        VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D => "TRANSFER_TO_HOST_3D",
        VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D => "TRANSFER_FROM_HOST_3D",
        VIRTIO_GPU_CMD_SUBMIT_3D => "SUBMIT_3D",
        VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB => "RESOURCE_MAP_BLOB",
        VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => "RESOURCE_UNMAP_BLOB",
        VIRTIO_GPU_CMD_UPDATE_CURSOR => "UPDATE_CURSOR",
        VIRTIO_GPU_CMD_MOVE_CURSOR => "MOVE_CURSOR",
        _ => "UNKNOWN",
    }
}

fn traced_shmem_map(
    req: &dyn BackendReq,
    res_id: u32,
    shm_offset: u64,
    len: u64,
    fd: BorrowedFd<'_>,
) -> io::Result<()> {
    let thresh = stall_threshold_ms();
    let t0 = (thresh > 0).then(Instant::now);
    let res = req.shmem_map(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, shm_offset, len, fd, true);
    if let Some(t0) = t0 {
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        if elapsed_ms >= thresh as f64 {
            eprintln!(
                "vvv-stall: [{:.3}s] shmem_map res={} size={} elapsed={:.1}ms",
                monotonic_secs(),
                res_id,
                len,
                elapsed_ms,
            );
        }
    }
    res
}

fn traced_shmem_unmap(
    req: &dyn BackendReq,
    res_id: u32,
    shm_offset: u64,
    len: u64,
) -> io::Result<()> {
    let thresh = stall_threshold_ms();
    let t0 = (thresh > 0).then(Instant::now);
    let res = req.shmem_unmap(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, shm_offset, len);
    if let Some(t0) = t0 {
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        if elapsed_ms >= thresh as f64 {
            eprintln!(
                "vvv-stall: [{:.3}s] shmem_unmap res={} size={} elapsed={:.1}ms",
                monotonic_secs(),
                res_id,
                len,
                elapsed_ms,
            );
        }
    }
    res
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmabufInfo {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub stride: u32,
    pub offset: u32,
    pub modifier: u64,
    pub opaque_size: Option<u64>,
}

pub trait DisplaySink {
    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>);
    fn cursor_shm(&mut self, width: u32, height: u32, pixels: &[u8], x: i32, y: i32);
    fn import_dmabuf(&mut self, id: u64, dmabuf: &DmabufInfo, fd: BorrowedFd<'_>) -> io::Result<()>;
    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()>;
    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32) -> io::Result<()>;
    fn destroy_dmabuf(&mut self, id: u64);
    fn scanout_removed(&mut self, display: u32);
}

struct TwoDResource {
    width: u32,
    height: u32,
    format: u32,
    pixels: Vec<u8>, // Always normalized to BGRA/BGRX (4 Bpp)
    backing: Vec<(u64, usize)>,
}

struct BlobResource {
    size: u64,
    blob_mem: u32,
    // Heap-pinned so `res->iov` stored inside `virglrenderer` never moves or dangles.
    backing_iovecs: Box<[libc::iovec]>,
    shmem_offset: Option<u64>,
    scanout_meta: Option<DmabufInfo>,
    imported: Option<(u64, DmabufInfo)>,
}

enum Resource {
    TwoD(TwoDResource),
    Blob(BlobResource),
}

enum GpuReply {
    NoData,
    DisplayInfo(u32, u32),
    CapsetInfo {
        capset_id: u32,
        max_ver: u32,
        max_size: u32,
    },
    Capset(Vec<u8>),
    Edid([u8; 256]),
    ResourceUuid([u8; 16]),
    MapInfo(u32),
    Err(u32),
}

impl GpuReply {
    fn resp_type(&self) -> u32 {
        match self {
            Self::NoData => VIRTIO_GPU_RESP_OK_NODATA,
            Self::DisplayInfo(..) => VIRTIO_GPU_RESP_OK_DISPLAY_INFO,
            Self::CapsetInfo { .. } => VIRTIO_GPU_RESP_OK_CAPSET_INFO,
            Self::Capset(_) => VIRTIO_GPU_RESP_OK_CAPSET,
            Self::Edid(_) => VIRTIO_GPU_RESP_OK_EDID,
            Self::ResourceUuid(_) => VIRTIO_GPU_RESP_OK_RESOURCE_UUID,
            Self::MapInfo(_) => VIRTIO_GPU_RESP_OK_MAP_INFO,
            Self::Err(code) => *code,
        }
    }

    fn encode(self, req_hdr: &VirtioGpuCtrlHdr, writer: &mut Writer<'_>) -> u32 {
        let mut flags = 0u32;
        if req_hdr.flags & VIRTIO_GPU_FLAG_FENCE != 0 {
            flags |= VIRTIO_GPU_FLAG_FENCE;
        }
        if req_hdr.flags & VIRTIO_GPU_FLAG_INFO_RING_IDX != 0 {
            flags |= VIRTIO_GPU_FLAG_INFO_RING_IDX;
        }
        let hdr = VirtioGpuCtrlHdr {
            type_: self.resp_type(),
            flags,
            fence_id: req_hdr.fence_id,
            ctx_id: req_hdr.ctx_id,
            ring_idx: req_hdr.ring_idx,
            padding: [0; 3],
        };
        let res = match self {
            Self::DisplayInfo(w, h) => {
                let mut msg = VirtioGpuRespDisplayInfo::default();
                msg.hdr = hdr;
                msg.pmodes[0] = VirtioGpuDisplayOne {
                    r: VirtioGpuRect {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    },
                    enabled: 1,
                    flags: 0,
                };
                writer.write_all(as_pod_bytes(&msg))
            }
            Self::CapsetInfo {
                capset_id,
                max_ver,
                max_size,
            } => {
                let msg = VirtioGpuRespCapsetInfo {
                    hdr,
                    capset_id,
                    capset_max_version: max_ver,
                    capset_max_size: max_size,
                    padding: 0,
                };
                writer.write_all(as_pod_bytes(&msg))
            }
            Self::Capset(data) => {
                let r1 = writer.write_all(as_pod_bytes(&hdr));
                if r1.is_ok() {
                    writer.write_all(&data)
                } else {
                    r1
                }
            }
            Self::Edid(edid) => {
                let mut msg = VirtioGpuRespGetEdid::default();
                msg.hdr = hdr;
                msg.size = 256;
                msg.edid[..256].copy_from_slice(&edid);
                writer.write_all(as_pod_bytes(&msg))
            }
            Self::ResourceUuid(uuid) => {
                let msg = VirtioGpuRespResourceUuid { hdr, uuid };
                writer.write_all(as_pod_bytes(&msg))
            }
            Self::MapInfo(map_info) => {
                let msg = VirtioGpuRespMapInfo {
                    hdr,
                    map_info,
                    padding: 0,
                };
                writer.write_all(as_pod_bytes(&msg))
            }
            Self::NoData | Self::Err(_) => writer.write_all(as_pod_bytes(&hdr)),
        };
        if writer.available() > 0 {
            if let Err(err) = res {
                eprintln!(
                    "vhost-gpu: short write on virtqueue response (avail={}): {err}",
                    writer.available()
                );
            }
        }
        writer.written()
    }
}

struct PendingFence {
    ctx_id: u32,
    ring_idx: u32,
    fence_id: u64,
    head: u16,
    written: u32,
}

pub struct VirtioGpuDevice<B: VenusBackend> {
    pub backend: B,
    shm_fallback: bool,
    width: u32,
    height: u32,
    dpi: u32,
    refresh_rate: u32,
    events_read: u32,
    scanout_resource: Option<u32>,
    cursor_resource: Option<u32>,
    cursor_pos: (i32, i32),
    next_dmabuf_id: u64,
    resources: HashMap<u32, Resource>,
    pending_fences: Vec<PendingFence>,
    completed_fences: HashMap<(u32, u32), u64>,
}

impl<B: VenusBackend> VirtioGpuDevice<B> {
    pub fn new(backend: B, shm_fallback: bool) -> Self {
        Self {
            backend,
            shm_fallback,
            width: 1280,
            height: 720,
            dpi: 96,
            refresh_rate: 60,
            events_read: 0,
            scanout_resource: None,
            cursor_resource: None,
            cursor_pos: (0, 0),
            next_dmabuf_id: 1,
            resources: HashMap::new(),
            pending_fences: Vec::new(),
            completed_fences: HashMap::new(),
        }
    }

    pub fn display_config(&self) -> (u32, u32, u32, u32) {
        (self.width, self.height, self.dpi, self.refresh_rate)
    }

    pub fn resize(
        &mut self,
        width: u32,
        height: u32,
        dpi: u32,
        refresh_rate: u32,
        backend_req: Option<&dyn BackendReq>,
    ) -> io::Result<()> {
        self.width = width;
        self.height = height;
        self.dpi = dpi;
        self.refresh_rate = refresh_rate.clamp(24, 240);
        self.events_read |= VIRTIO_GPU_EVENT_DISPLAY;
        if let Some(req) = backend_req {
            req.config_change()?;
        }
        Ok(())
    }

    pub fn reset_device(
        &mut self,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) {
        self.pending_fences.clear();
        self.completed_fences.clear();
        let old = std::mem::take(&mut self.resources);
        for (_, res) in old {
            if let Resource::Blob(blob) = res {
                if let Some(off) = blob.shmem_offset
                    && let Some(req) = backend_req
                {
                    let _ = req.shmem_unmap(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, off, blob.size);
                }
                if let Some((buf_id, _)) = blob.imported {
                    sink.destroy_dmabuf(buf_id);
                }
            }
        }
        if self.scanout_resource.take().is_some() {
            sink.scanout_removed(0);
        }
        if self.cursor_resource.take().is_some() {
            sink.cursor_shm(0, 0, &[], 0, 0);
        }
        self.events_read = 0;
        self.backend.reset();
    }

    fn sync_blob_traced(&mut self, res_id: u32) {
        let thresh = stall_threshold_ms();
        let t0 = (thresh > 0).then(Instant::now);
        self.backend.sync_blob(res_id);
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] sync_blob res={} elapsed={:.1}ms",
                    monotonic_secs(),
                    res_id,
                    elapsed_ms,
                );
            }
        }
    }

    pub fn process_ctrlq(
        &mut self,
        mem: &GuestMemory,
        ctrlq: &mut SplitVring,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> io::Result<()> {
        let thresh = stall_threshold_ms();
        let t0 = (thresh > 0).then(Instant::now);
        let mut chains = 0usize;
        let mut completed_any = false;
        while let Some(chain) = ctrlq.pop_avail(mem)? {
            chains += 1;
            if self.handle_ctrl_chain(chain, mem, ctrlq, backend_req, sink) {
                completed_any = true;
            }
        }
        if self.retire_fences(ctrlq) {
            completed_any = true;
        }
        if completed_any {
            ctrlq.signal_used();
        }
        if let Some(t0) = t0 {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
            if elapsed_ms >= thresh as f64 {
                eprintln!(
                    "vvv-stall: [{:.3}s] process_ctrlq chains={} elapsed={:.1}ms",
                    monotonic_secs(),
                    chains,
                    elapsed_ms,
                );
            }
        }
        Ok(())
    }

    pub fn process_cursorq(
        &mut self,
        mem: &GuestMemory,
        cursorq: &mut SplitVring,
        sink: &mut impl DisplaySink,
    ) -> io::Result<()> {
        let mut completed_any = false;
        while let Some(chain) = cursorq.pop_avail(mem)? {
            let head = chain.head;
            let (mut reader, mut writer) = chain.split();
            let cmd_bytes = reader.remaining();
            let written = match reader.read_pod::<VirtioGpuUpdateCursor>() {
                Ok(cmd) => {
                    let reply = match cmd.hdr.type_ {
                        VIRTIO_GPU_CMD_UPDATE_CURSOR => self.cmd_update_cursor(&cmd, sink),
                        VIRTIO_GPU_CMD_MOVE_CURSOR => self.cmd_move_cursor(&cmd, sink),
                        _ => GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER),
                    };
                    if writer.available() > 0 {
                        reply.encode(&cmd.hdr, &mut writer)
                    } else {
                        0
                    }
                }
                Err(_) => {
                    if writer.available() > 0 {
                        let dummy = VirtioGpuCtrlHdr::default();
                        GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)
                            .encode(&dummy, &mut writer)
                    } else {
                        eprintln!("vhost-gpu: bad cursorq cmd len={cmd_bytes}");
                        0
                    }
                }
            };
            cursorq.push_used(head, written);
            completed_any = true;
        }
        if completed_any {
            cursorq.signal_used();
        }
        Ok(())
    }

    pub fn retire_fences(&mut self, ctrlq: &mut SplitVring) -> bool {
        let retired = self.backend.take_retired_fences();
        if retired.is_empty() {
            return false;
        }
        for rf in &retired {
            self.completed_fences
                .entry((rf.ctx_id, rf.ring_idx))
                .and_modify(|prev| *prev = (*prev).max(rf.fence_id))
                .or_insert(rf.fence_id);
        }
        let mut completed = false;
        let mut keep = Vec::with_capacity(self.pending_fences.len());
        for pf in self.pending_fences.drain(..) {
            let done = self
                .completed_fences
                .get(&(pf.ctx_id, pf.ring_idx))
                .is_some_and(|&max_id| pf.fence_id <= max_id);
            if done {
                ctrlq.push_used(pf.head, pf.written);
                completed = true;
            } else {
                keep.push(pf);
            }
        }
        self.pending_fences = keep;
        completed
    }

    fn handle_ctrl_chain(
        &mut self,
        chain: DescChain,
        mem: &GuestMemory,
        ctrlq: &mut SplitVring,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> bool {
        let head = chain.head;
        let (hdr, reply, destroyed_ctx) = {
            let (mut reader, _writer) = chain.split();
            let mut hdr_bytes = [0u8; size_of::<VirtioGpuCtrlHdr>()];
            if reader.read_exact(&mut hdr_bytes).is_err() {
                drop(_writer);
                let (_, mut w) = chain.split();
                let dummy = VirtioGpuCtrlHdr::default();
                let written = GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER).encode(&dummy, &mut w);
                ctrlq.push_used(head, written);
                return true;
            }
            let hdr: VirtioGpuCtrlHdr = read_pod(&hdr_bytes).unwrap();
            let destroyed_ctx = if hdr.type_ == VIRTIO_GPU_CMD_CTX_DESTROY {
                Some(hdr.ctx_id)
            } else {
                None
            };
            let thresh = stall_threshold_ms();
            let t0 = (thresh > 0).then(Instant::now);
            let reply = self.dispatch_ctrl(&hdr_bytes, &hdr, &mut reader, mem, backend_req, sink);
            if let Some(t0) = t0 {
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
                if elapsed_ms >= thresh as f64 {
                    eprintln!(
                        "vvv-stall: [{:.3}s] ctrlq cmd={}({:#x}) ctx={} elapsed={:.1}ms",
                        monotonic_secs(),
                        ctrl_cmd_name(hdr.type_),
                        hdr.type_,
                        hdr.ctx_id,
                        elapsed_ms,
                    );
                }
            }
            (hdr, reply, destroyed_ctx)
        };

        let (_, mut writer) = chain.split();
        let written = if writer.available() > 0 {
            reply.encode(&hdr, &mut writer)
        } else {
            0
        };

        let is_async_fence = (hdr.flags & VIRTIO_GPU_FLAG_FENCE) != 0
            && (hdr.flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0
            && hdr.ctx_id != 0;

        if is_async_fence && destroyed_ctx.is_none() {
            let key = (hdr.ctx_id, u32::from(hdr.ring_idx));
            let already_done = self
                .completed_fences
                .get(&key)
                .is_some_and(|&max_id| hdr.fence_id <= max_id);
            if !already_done {
                let thresh = stall_threshold_ms();
                let t0 = (thresh > 0).then(Instant::now);
                let fence_ok = self
                    .backend
                    .create_context_fence(
                        hdr.ctx_id,
                        VIRGL_RENDERER_FENCE_FLAG_MERGEABLE,
                        u32::from(hdr.ring_idx),
                        hdr.fence_id,
                    )
                    .is_ok();
                if let Some(t0) = t0 {
                    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
                    if elapsed_ms >= thresh as f64 {
                        eprintln!(
                            "vvv-stall: [{:.3}s] create_context_fence ctx={} ring={} elapsed={:.1}ms",
                            monotonic_secs(),
                            hdr.ctx_id,
                            hdr.ring_idx,
                            elapsed_ms,
                        );
                    }
                }
                if fence_ok {
                    self.pending_fences.push(PendingFence {
                        ctx_id: hdr.ctx_id,
                        ring_idx: u32::from(hdr.ring_idx),
                        fence_id: hdr.fence_id,
                        head,
                        written,
                    });
                    return false;
                }
            }
        }

        let retired_sync = true;
        if let Some(ctx_id) = destroyed_ctx {
            self.completed_fences.retain(|&(c, _), _| c != ctx_id);
            let mut keep = Vec::new();
            for pf in self.pending_fences.drain(..) {
                if pf.ctx_id == ctx_id {
                    ctrlq.push_used(pf.head, pf.written);
                } else {
                    keep.push(pf);
                }
            }
            self.pending_fences = keep;
        }

        ctrlq.push_used(head, written);
        retired_sync
    }

    fn dispatch_ctrl(
        &mut self,
        hdr_bytes: &[u8; size_of::<VirtioGpuCtrlHdr>()],
        hdr: &VirtioGpuCtrlHdr,
        reader: &mut Reader<'_>,
        mem: &GuestMemory,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        match hdr.type_ {
            VIRTIO_GPU_CMD_GET_DISPLAY_INFO => GpuReply::DisplayInfo(self.width, self.height),
            VIRTIO_GPU_CMD_GET_EDID => {
                let Some(cmd) = read_rest::<VirtioGpuGetEdid>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if cmd.scanout != 0 {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
                }
                GpuReply::Edid(build_edid(self.width, self.height, self.dpi, self.refresh_rate))
            }
            VIRTIO_GPU_CMD_GET_CAPSET_INFO => {
                let Some(cmd) = read_rest::<VirtioGpuGetCapsetInfo>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if cmd.capset_index == 0 {
                    let (max_ver, max_size) = self.backend.get_capset_info(VIRTIO_GPU_CAPSET_VENUS);
                    GpuReply::CapsetInfo {
                        capset_id: VIRTIO_GPU_CAPSET_VENUS,
                        max_ver,
                        max_size,
                    }
                } else {
                    GpuReply::CapsetInfo {
                        capset_id: u32::MAX,
                        max_ver: 0,
                        max_size: 0,
                    }
                }
            }
            VIRTIO_GPU_CMD_GET_CAPSET => {
                let Some(cmd) = read_rest::<VirtioGpuGetCapset>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if cmd.capset_id != VIRTIO_GPU_CAPSET_VENUS {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                }
                let (_, max_size) = self.backend.get_capset_info(VIRTIO_GPU_CAPSET_VENUS);
                let mut buf = vec![0u8; max_size as usize];
                self.backend.fill_caps(VIRTIO_GPU_CAPSET_VENUS, cmd.capset_version, &mut buf);
                GpuReply::Capset(buf)
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_2D => {
                let Some(cmd) = read_rest::<VirtioGpuResourceCreate2d>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_create_2d(&cmd)
            }
            VIRTIO_GPU_CMD_RESOURCE_UNREF => {
                let Some(cmd) = read_rest::<VirtioGpuResourceUnref>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_unref(cmd.resource_id, backend_req, sink)
            }
            VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING => {
                let Some(cmd) = read_rest::<VirtioGpuResourceAttachBacking>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_attach_backing(&cmd, reader, mem)
            }
            VIRTIO_GPU_CMD_RESOURCE_DETACH_BACKING => {
                let Some(cmd) = read_rest::<VirtioGpuResourceDetachBacking>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_detach_backing(cmd.resource_id)
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D => {
                let Some(cmd) = read_rest::<VirtioGpuTransferToHost2d>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_transfer_2d(&cmd, mem)
            }
            VIRTIO_GPU_CMD_SET_SCANOUT => {
                let Some(cmd) = read_rest::<VirtioGpuSetScanout>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_set_scanout(&cmd, sink)
            }
            VIRTIO_GPU_CMD_SET_SCANOUT_BLOB => {
                let Some(cmd) = read_rest::<VirtioGpuSetScanoutBlob>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_set_scanout_blob(&cmd, sink)
            }
            VIRTIO_GPU_CMD_RESOURCE_FLUSH => {
                let Some(cmd) = read_rest::<VirtioGpuResourceFlush>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_flush(&cmd, sink)
            }
            VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID => {
                let Some(cmd) = read_rest::<VirtioGpuResourceAssignUuid>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if !self.resources.contains_key(&cmd.resource_id) {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
                }
                let mut uuid = [0u8; 16];
                uuid[12..16].copy_from_slice(&cmd.resource_id.to_be_bytes());
                GpuReply::ResourceUuid(uuid)
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB => {
                let Some(cmd) = read_rest::<VirtioGpuResourceCreateBlob>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_create_blob(&cmd, reader, mem)
            }
            VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB => {
                let Some(cmd) = read_rest::<VirtioGpuResourceMapBlob>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_map_blob(&cmd, backend_req)
            }
            VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB => {
                let Some(cmd) = read_rest::<VirtioGpuResourceUnmapBlob>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_unmap_blob(cmd.resource_id, backend_req)
            }
            VIRTIO_GPU_CMD_CTX_CREATE => {
                let Some(cmd) = read_rest::<VirtioGpuCtxCreate>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                let nlen = (cmd.nlen as usize).min(cmd.debug_name.len());
                match self
                    .backend
                    .ctx_create(hdr.ctx_id, cmd.context_init, &cmd.debug_name[..nlen])
                {
                    Ok(()) => GpuReply::NoData,
                    Err(e) => {
                        let name = String::from_utf8_lossy(&cmd.debug_name[..nlen]);
                        eprintln!(
                            "vhost-gpu: CTX_CREATE FAILED ctx={} flags={:#x} name={} err={e}",
                            hdr.ctx_id, cmd.context_init, name
                        );
                        GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_CONTEXT_ID)
                    }
                }
            }
            VIRTIO_GPU_CMD_CTX_DESTROY => {
                self.backend.ctx_destroy(hdr.ctx_id);
                GpuReply::NoData
            }
            VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE => {
                let Some(cmd) = read_rest::<VirtioGpuCtxResource>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if matches!(self.resources.get(&cmd.resource_id), Some(Resource::Blob(_))) {
                    self.backend.ctx_attach_resource(hdr.ctx_id, cmd.resource_id);
                }
                GpuReply::NoData
            }
            VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE => {
                let Some(cmd) = read_rest::<VirtioGpuCtxResource>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if matches!(self.resources.get(&cmd.resource_id), Some(Resource::Blob(_))) {
                    self.backend.ctx_detach_resource(hdr.ctx_id, cmd.resource_id);
                }
                GpuReply::NoData
            }
            VIRTIO_GPU_CMD_SUBMIT_3D => {
                let Some(cmd) = read_rest::<VirtioGpuCmdSubmit>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.cmd_submit_3d(hdr.ctx_id, &cmd, reader)
            }
            VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D | VIRTIO_GPU_CMD_TRANSFER_FROM_HOST_3D => {
                let Some(cmd) = read_rest::<VirtioGpuTransferHost3d>(hdr_bytes, reader) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                if !matches!(self.resources.get(&cmd.resource_id), Some(Resource::Blob(_))) {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
                }
                let b = VirglBox {
                    x: cmd.box_.x,
                    y: cmd.box_.y,
                    z: cmd.box_.z,
                    w: cmd.box_.w,
                    h: cmd.box_.h,
                    d: cmd.box_.d,
                };
                let rc = if hdr.type_ == VIRTIO_GPU_CMD_TRANSFER_TO_HOST_3D {
                    self.backend.transfer_write(
                        hdr.ctx_id,
                        cmd.resource_id,
                        &b,
                        cmd.level,
                        cmd.stride,
                        cmd.layer_stride,
                        cmd.offset,
                    )
                } else {
                    self.backend.transfer_read(
                        hdr.ctx_id,
                        cmd.resource_id,
                        &b,
                        cmd.level,
                        cmd.stride,
                        cmd.layer_stride,
                        cmd.offset,
                    )
                };
                match rc {
                    Ok(()) => GpuReply::NoData,
                    Err(_) => GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC),
                }
            }
            VIRTIO_GPU_CMD_RESOURCE_CREATE_3D => {
                // virgl is disabled (Phase 1 is Venus-only); fail explicitly if ever sent.
                GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
            other => {
                eprintln!("vhost-gpu: unsupported virtio-gpu command {other:#x}");
                GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
        }
    }

    fn cmd_create_2d(&mut self, cmd: &VirtioGpuResourceCreate2d) -> GpuReply {
        if cmd.resource_id == 0
            || self.resources.contains_key(&cmd.resource_id)
            || cmd.width == 0
            || cmd.height == 0
            || cmd.width > 16384
            || cmd.height > 16384
        {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let Some(bytes) = (cmd.width as usize)
            .checked_mul(cmd.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_OUT_OF_MEMORY);
        };
        self.resources.insert(
            cmd.resource_id,
            Resource::TwoD(TwoDResource {
                width: cmd.width,
                height: cmd.height,
                format: cmd.format,
                pixels: vec![0u8; bytes],
                backing: Vec::new(),
            }),
        );
        GpuReply::NoData
    }

    fn cmd_unref(
        &mut self,
        res_id: u32,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        let Some(res) = self.resources.remove(&res_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        if self.scanout_resource == Some(res_id) {
            self.scanout_resource = None;
            sink.scanout_removed(0);
        }
        if self.cursor_resource == Some(res_id) {
            self.cursor_resource = None;
            sink.cursor_shm(0, 0, &[], 0, 0);
        }
        if let Resource::Blob(blob) = res {
            if let Some(off) = blob.shmem_offset
                && let Some(req) = backend_req
            {
                let _ = traced_shmem_unmap(req, res_id, off, blob.size);
            }
            if let Some((buf_id, _)) = blob.imported {
                sink.destroy_dmabuf(buf_id);
            }
            self.backend.resource_unref(res_id);
            // Drop `blob.backing_iovecs` AFTER `resource_unref`.
        }
        GpuReply::NoData
    }

    fn cmd_attach_backing(
        &mut self,
        cmd: &VirtioGpuResourceAttachBacking,
        reader: &mut Reader<'_>,
        mem: &GuestMemory,
    ) -> GpuReply {
        let Some(res) = self.resources.get_mut(&cmd.resource_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        let count = cmd.nr_entries as usize;
        if count > 16384 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        match res {
            Resource::TwoD(r2d) => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let Ok(e) = reader.read_pod::<VirtioGpuMemEntry>() else {
                        return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                    };
                    entries.push((e.addr, e.length as usize));
                }
                r2d.backing = entries;
                GpuReply::NoData
            }
            Resource::Blob(blob) => {
                let Ok(iovs) = read_mem_entries_to_iovecs(reader, count, mem) else {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                };
                self.backend.detach_backing(cmd.resource_id);
                if self
                    .backend
                    .attach_backing(cmd.resource_id, iovs.as_ptr(), iovs.len() as u32)
                    .is_err()
                {
                    return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
                }
                blob.backing_iovecs = iovs;
                GpuReply::NoData
            }
        }
    }

    fn cmd_detach_backing(&mut self, res_id: u32) -> GpuReply {
        let Some(res) = self.resources.get_mut(&res_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        match res {
            Resource::TwoD(r2d) => r2d.backing.clear(),
            Resource::Blob(blob) => {
                self.backend.detach_backing(res_id);
                blob.backing_iovecs = Box::new([]);
            }
        }
        GpuReply::NoData
    }

    fn cmd_transfer_2d(&mut self, cmd: &VirtioGpuTransferToHost2d, mem: &GuestMemory) -> GpuReply {
        let Some(Resource::TwoD(r2d)) = self.resources.get_mut(&cmd.resource_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        let rx = cmd.r.x;
        let ry = cmd.r.y;
        let rw = cmd.r.width;
        let rh = cmd.r.height;
        if rw == 0 || rh == 0 {
            return GpuReply::NoData;
        }
        if rx.saturating_add(rw) > r2d.width || ry.saturating_add(rh) > r2d.height {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let pitch = (r2d.width as usize) * 4;
        let row_bytes = (rw as usize) * 4;
        let swizzle_rb = matches!(
            r2d.format,
            VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM | VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM
        );
        let mut src_off = cmd.offset as usize;
        for row in 0..rh as usize {
            let dst_off = ((ry as usize + row) * r2d.width as usize + rx as usize) * 4;
            let dst_slice = &mut r2d.pixels[dst_off..dst_off + row_bytes];
            if !read_sg_bytes(&r2d.backing, mem, src_off, dst_slice) {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
            if swizzle_rb {
                for px in dst_slice.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
            }
            src_off = src_off.saturating_add(pitch);
        }
        GpuReply::NoData
    }

    fn cmd_set_scanout(&mut self, cmd: &VirtioGpuSetScanout, sink: &mut impl DisplaySink) -> GpuReply {
        if cmd.scanout_id != 0 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
        }
        if cmd.resource_id == 0 {
            if self.scanout_resource.take().is_some() {
                sink.scanout_removed(0);
            }
            return GpuReply::NoData;
        }
        if !self.resources.contains_key(&cmd.resource_id) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        self.scanout_resource = Some(cmd.resource_id);
        GpuReply::NoData
    }

    fn cmd_set_scanout_blob(
        &mut self,
        cmd: &VirtioGpuSetScanoutBlob,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        if cmd.scanout_id != 0 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
        }
        if cmd.resource_id == 0 {
            if self.scanout_resource.take().is_some() {
                sink.scanout_removed(0);
            }
            return GpuReply::NoData;
        }
        let Some(fourcc) = format_to_fourcc(cmd.format) else {
            eprintln!("vhost-gpu: unsupported SetScanoutBlob format {}", cmd.format);
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        };
        if let Some(Resource::Blob(blob)) = self.resources.get_mut(&cmd.resource_id) {
            blob.scanout_meta = Some(DmabufInfo {
                width: cmd.width,
                height: cmd.height,
                fourcc,
                stride: cmd.strides[0],
                offset: cmd.offsets[0],
                modifier: 0,
                opaque_size: None,
            });
        } else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        self.scanout_resource = Some(cmd.resource_id);
        GpuReply::NoData
    }

    fn cmd_flush(&mut self, cmd: &VirtioGpuResourceFlush, sink: &mut impl DisplaySink) -> GpuReply {
        let res_id = cmd.resource_id;
        if res_id == 0 {
            return GpuReply::NoData;
        }
        if !self.resources.contains_key(&res_id) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        if self.scanout_resource == Some(res_id) {
            if let Err(code) = self.present_scanout_resource(res_id, sink) {
                return GpuReply::Err(code);
            }
        }
        if self.cursor_resource == Some(res_id) {
            let _ = self.emit_cursor_resource(res_id, sink);
        }
        GpuReply::NoData
    }

    fn export_or_import_blob(
        &mut self,
        res_id: u32,
        info: DmabufInfo,
        sink: &mut impl DisplaySink,
    ) -> Result<Result<u64, Vec<u8>>, u32> {
        let (fd_type, fd) = self
            .backend
            .export_blob(res_id)
            .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)?;
        let mut import_info = info;
        match fd_type {
            BlobFdType::Dmabuf => {
                import_info.opaque_size = None;
            }
            BlobFdType::Opaque => {
                let alloc_size = self
                    .backend
                    .blob_alloc_size(res_id)
                    .or_else(|| match self.resources.get(&res_id) {
                        Some(Resource::Blob(b)) => Some(b.size),
                        _ => None,
                    })
                    .unwrap_or(0);
                if alloc_size == 0 {
                    eprintln!("vhost-gpu: OPAQUE blob res={res_id} has zero allocation size");
                    return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
                }
                import_info.opaque_size = Some(alloc_size);
            }
            BlobFdType::Shm => {
                return Ok(Err(readback_fd_bgrx(fd.as_fd(), &info)?));
            }
        }
        let old_id = match self.resources.get_mut(&res_id) {
            Some(Resource::Blob(b)) => b.imported.take().map(|(id, _)| id),
            _ => None,
        };
        if let Some(old_id) = old_id {
            sink.destroy_dmabuf(old_id);
        }
        let buf_id = self.next_dmabuf_id;
        self.next_dmabuf_id += 1;
        if let Err(rc) = sink.import_dmabuf(buf_id, &import_info, fd.as_fd()) {
            eprintln!("vhost-gpu: import_dmabuf FAILED res={} err={rc}", res_id);
            return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        if let Some(Resource::Blob(b)) = self.resources.get_mut(&res_id) {
            b.imported = Some((buf_id, info));
        }
        Ok(Ok(buf_id))
    }

    fn present_scanout_resource(
        &mut self,
        res_id: u32,
        sink: &mut impl DisplaySink,
    ) -> Result<(), u32> {
        enum Action {
            Shm { w: u32, h: u32, pixels: Vec<u8> },
            ImportAndPresent { info: DmabufInfo },
            PresentExisting { buf_id: u64 },
        }

        let action = match self.resources.get(&res_id) {
            Some(Resource::TwoD(r2d)) => Action::Shm {
                w: r2d.width,
                h: r2d.height,
                pixels: r2d.pixels.clone(),
            },
            Some(Resource::Blob(blob)) => {
                let Some(info) = blob.scanout_meta else {
                    return Ok(());
                };
                if blob.blob_mem == VIRTIO_GPU_BLOB_MEM_GUEST {
                    let pixels = readback_iovecs_bgrx(&blob.backing_iovecs, &info)?;
                    Action::Shm {
                        w: info.width,
                        h: info.height,
                        pixels,
                    }
                } else if self.shm_fallback {
                    let pixels = self.readback_blob_bgrx(res_id, &info)?;
                    sink.frame_shm(0, info.width, info.height, pixels);
                    return Ok(());
                } else {
                    match blob.imported {
                        Some((buf_id, old_info)) if old_info == info => {
                            Action::PresentExisting { buf_id }
                        }
                        _ => Action::ImportAndPresent { info },
                    }
                }
            }
            None => return Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID),
        };

        match action {
            Action::Shm { w, h, pixels } => {
                sink.frame_shm(0, w, h, pixels);
                Ok(())
            }
            Action::PresentExisting { buf_id } => {
                self.sync_blob_traced(res_id);
                sink.frame_dmabuf(0, buf_id)
                    .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
            Action::ImportAndPresent { info } => match self.export_or_import_blob(res_id, info, sink)? {
                Ok(buf_id) => {
                    self.sync_blob_traced(res_id);
                    sink.frame_dmabuf(0, buf_id)
                        .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
                }
                Err(pixels) => {
                    sink.frame_shm(0, info.width, info.height, pixels);
                    Ok(())
                }
            },
        }
    }

    fn readback_blob_bgrx(&mut self, res_id: u32, meta: &DmabufInfo) -> Result<Vec<u8>, u32> {
        if let Some(Resource::Blob(blob)) = self.resources.get(&res_id)
            && blob.blob_mem == VIRTIO_GPU_BLOB_MEM_GUEST
        {
            return readback_iovecs_bgrx(&blob.backing_iovecs, meta);
        }
        let (fd_type, fd) = self
            .backend
            .export_blob(res_id)
            .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)?;
        if fd_type == BlobFdType::Opaque {
            eprintln!("vhost-gpu: cannot CPU-mmap OPAQUE scanout blob res={res_id} in --shm mode");
            return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        readback_fd_bgrx(fd.as_fd(), meta)
    }

    fn cmd_create_blob(
        &mut self,
        cmd: &VirtioGpuResourceCreateBlob,
        reader: &mut Reader<'_>,
        mem: &GuestMemory,
    ) -> GpuReply {
        if cmd.resource_id == 0 || self.resources.contains_key(&cmd.resource_id) || cmd.size == 0 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let iovs: Box<[libc::iovec]> = if cmd.blob_mem != VIRTIO_GPU_BLOB_MEM_HOST3D {
            let Ok(v) = read_mem_entries_to_iovecs(reader, cmd.nr_entries as usize, mem) else {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            };
            v
        } else {
            if cmd.nr_entries != 0 {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
            Box::new([])
        };
        let args = CreateBlobArgs {
            res_handle: cmd.resource_id,
            ctx_id: cmd.hdr.ctx_id,
            blob_mem: cmd.blob_mem,
            blob_flags: cmd.blob_flags,
            blob_id: cmd.blob_id,
            size: cmd.size,
            iovecs: if iovs.is_empty() {
                ptr::null()
            } else {
                iovs.as_ptr()
            },
            num_iovs: iovs.len() as u32,
        };
        if let Err(rc) = self.backend.create_blob(&args) {
            eprintln!(
                "vhost-gpu: CREATE_BLOB FAILED res={} ctx={} mem={} flags={:#x} size={} err={rc}",
                cmd.resource_id, cmd.hdr.ctx_id, cmd.blob_mem, cmd.blob_flags, cmd.size
            );
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        self.resources.insert(
            cmd.resource_id,
            Resource::Blob(BlobResource {
                size: cmd.size,
                blob_mem: cmd.blob_mem,
                backing_iovecs: iovs,
                shmem_offset: None,
                scanout_meta: None,
                imported: None,
            }),
        );
        GpuReply::NoData
    }

    fn cmd_map_blob(
        &mut self,
        cmd: &VirtioGpuResourceMapBlob,
        backend_req: Option<&dyn BackendReq>,
    ) -> GpuReply {
        let Some(Resource::Blob(blob)) = self.resources.get(&cmd.resource_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        let size = blob.size;
        let Some(req) = backend_req else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        };
        let Ok(map_info) = self.backend.get_map_info(cmd.resource_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        };
        let Ok((fd_type, fd)) = self.backend.export_blob(cmd.resource_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        };
        if fd_type == BlobFdType::Opaque {
            eprintln!(
                "vhost-gpu: resource {} exported OPAQUE fd (unsupported for SHMEM_MAP)",
                cmd.resource_id
            );
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        if let Err(err) = traced_shmem_map(req, cmd.resource_id, cmd.offset, size, fd.as_fd()) {
            eprintln!("vhost-gpu: SHMEM_MAP failed for resource {}: {err}", cmd.resource_id);
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        if let Some(Resource::Blob(blob)) = self.resources.get_mut(&cmd.resource_id) {
            blob.shmem_offset = Some(cmd.offset);
        }
        GpuReply::MapInfo(map_info & 0x0f)
    }

    fn cmd_unmap_blob(
        &mut self,
        res_id: u32,
        backend_req: Option<&dyn BackendReq>,
    ) -> GpuReply {
        let Some(Resource::Blob(blob)) = self.resources.get_mut(&res_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        let Some(off) = blob.shmem_offset.take() else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        };
        let size = blob.size;
        let Some(req) = backend_req else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        };
        if traced_shmem_unmap(req, res_id, off, size).is_err() {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
        }
        GpuReply::NoData
    }

    fn cmd_submit_3d(
        &mut self,
        ctx_id: u32,
        cmd: &VirtioGpuCmdSubmit,
        reader: &mut Reader<'_>,
    ) -> GpuReply {
        let num_in_fences = cmd.num_in_fences as usize;
        let cmd_size = cmd.size as usize;
        if cmd_size == 0 && reader.remaining() == 0 {
            return GpuReply::NoData;
        }
        if cmd_size % 4 != 0 || num_in_fences > 1024 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let mut in_fences = Vec::with_capacity(num_in_fences);
        for _ in 0..num_in_fences {
            let Ok(f) = reader.read_pod::<u64>() else {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            };
            in_fences.push(f);
        }
        let mut bytes = vec![0u8; cmd_size];
        if reader.read_exact(&mut bytes).is_err() {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        match self.backend.submit_cmd(ctx_id, &words, &in_fences) {
            Ok(()) => GpuReply::NoData,
            Err(rc) => {
                eprintln!("vhost-gpu: SUBMIT_3D FAILED ctx={ctx_id} ndw={} err={rc}", words.len());
                GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
        }
    }

    fn cmd_update_cursor(
        &mut self,
        cmd: &VirtioGpuUpdateCursor,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        let pos = (cmd.pos.x as i32, cmd.pos.y as i32);
        self.cursor_pos = pos;
        if cmd.resource_id == 0 {
            self.cursor_resource = None;
            sink.cursor_shm(0, 0, &[], 0, 0);
            return GpuReply::NoData;
        }
        if !self.resources.contains_key(&cmd.resource_id) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        self.cursor_resource = Some(cmd.resource_id);
        match self.emit_cursor_resource(cmd.resource_id, sink) {
            Ok(()) => GpuReply::NoData,
            Err(code) => GpuReply::Err(code),
        }
    }

    fn cmd_move_cursor(
        &mut self,
        cmd: &VirtioGpuUpdateCursor,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        self.cursor_pos = (cmd.pos.x as i32, cmd.pos.y as i32);
        if let Some(res_id) = self.cursor_resource {
            let _ = self.emit_cursor_resource(res_id, sink);
        }
        GpuReply::NoData
    }

    fn emit_cursor_resource(
        &mut self,
        res_id: u32,
        sink: &mut impl DisplaySink,
    ) -> Result<(), u32> {
        let (x, y) = self.cursor_pos;
        enum CursorAction {
            Shm { w: u32, h: u32, pixels: Vec<u8> },
            DmabufExisting(u64),
            DmabufImport,
        }

        let cursor_info = DmabufInfo {
            width: 64,
            height: 64,
            fourcc: FOURCC_AR24,
            stride: 256,
            offset: 0,
            modifier: 0,
            opaque_size: None,
        };

        let action = match self.resources.get(&res_id) {
            Some(Resource::TwoD(r2d)) => CursorAction::Shm {
                w: r2d.width,
                h: r2d.height,
                pixels: r2d.pixels.clone(),
            },
            Some(Resource::Blob(blob)) => {
                if blob.blob_mem == VIRTIO_GPU_BLOB_MEM_GUEST {
                    let pixels = readback_iovecs_bgrx(&blob.backing_iovecs, &cursor_info)?;
                    CursorAction::Shm {
                        w: 64,
                        h: 64,
                        pixels,
                    }
                } else if self.shm_fallback {
                    let pixels = self.readback_blob_bgrx(res_id, &cursor_info)?;
                    sink.cursor_shm(64, 64, &pixels, x, y);
                    return Ok(());
                } else {
                    match blob.imported {
                        Some((buf_id, old_info)) if old_info == cursor_info => {
                            CursorAction::DmabufExisting(buf_id)
                        }
                        _ => CursorAction::DmabufImport,
                    }
                }
            }
            None => return Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID),
        };

        match action {
            CursorAction::Shm { w, h, pixels } => {
                sink.cursor_shm(w, h, &pixels, x, y);
                Ok(())
            }
            CursorAction::DmabufExisting(buf_id) => {
                self.sync_blob_traced(res_id);
                sink.cursor_dmabuf(buf_id, x, y)
                    .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
            CursorAction::DmabufImport => {
                match self.export_or_import_blob(res_id, cursor_info, sink)? {
                    Ok(buf_id) => {
                        self.sync_blob_traced(res_id);
                        sink.cursor_dmabuf(buf_id, x, y)
                            .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
                    }
                    Err(pixels) => {
                        sink.cursor_shm(64, 64, &pixels, x, y);
                        Ok(())
                    }
                }
            }
        }
    }

    pub(crate) fn detach_all_guest_backings(&mut self) {
        for (&res_id, res) in &mut self.resources {
            if let Resource::Blob(blob) = res
                && !blob.backing_iovecs.is_empty()
            {
                self.backend.detach_backing(res_id);
                blob.backing_iovecs = Box::new([]);
            }
        }
    }
}

pub struct VhostDeviceAdapter<'a, B: VenusBackend, S: DisplaySink> {
    pub dev: &'a mut VirtioGpuDevice<B>,
    pub sink: &'a mut S,
}

impl<B: VenusBackend, S: DisplaySink> VhostHandler for VhostDeviceAdapter<'_, B, S> {
    fn advertised_features(&self) -> u64 {
        (1u64 << VIRTIO_GPU_F_VIRGL)
            | (1u64 << VIRTIO_GPU_F_EDID)
            | (1u64 << VIRTIO_GPU_F_RESOURCE_UUID)
            | (1u64 << VIRTIO_GPU_F_RESOURCE_BLOB)
            | (1u64 << VIRTIO_GPU_F_CONTEXT_INIT)
            | (1u64 << VHOST_USER_F_PROTOCOL_FEATURES)
            | (1u64 << VIRTIO_F_VERSION_1)
    }

    fn protocol_features(&self) -> u64 {
        GPU_PROTOCOL_FEATURES
    }

    fn queue_num(&self) -> u64 {
        NUM_QUEUES as u64
    }

    fn read_config(&self, offset: u32, dst: &mut [u8]) {
        let cfg = VirtioGpuConfig {
            events_read: self.dev.events_read,
            events_clear: 0,
            num_scanouts: 1,
            num_capsets: 1,
        };
        let cfg_bytes = as_pod_bytes(&cfg);
        let off = offset as usize;
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = cfg_bytes.get(off + i).copied().unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) {
        // VirtioGpuConfig bytes 4..8 are `events_clear` (W1C into `events_read`).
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
            self.dev.events_read &= !u32::from_le_bytes(clear_bytes);
        }
    }

    fn shmem_region(&self) -> Option<(u8, u64)> {
        Some((VIRTIO_GPU_SHM_ID_HOST_VISIBLE, HOST_VISIBLE_BAR_SIZE))
    }

    fn reset(&mut self, backend_req: Option<&dyn BackendReq>) {
        self.dev.reset_device(backend_req, self.sink);
    }

    fn on_mem_table_changed(&mut self) {
        self.dev.detach_all_guest_backings();
    }
}

fn read_rest<T: Pod>(hdr_bytes: &[u8; size_of::<VirtioGpuCtrlHdr>()], reader: &mut Reader<'_>) -> Option<T> {
    let total = size_of::<T>();
    let hlen = size_of::<VirtioGpuCtrlHdr>();
    let mut val = std::mem::MaybeUninit::<T>::uninit();
    let buf = unsafe { std::slice::from_raw_parts_mut(val.as_mut_ptr().cast::<u8>(), total) };
    buf[..hlen].copy_from_slice(hdr_bytes);
    if total > hlen {
        reader.read_exact(&mut buf[hlen..]).ok()?;
    }
    Some(unsafe { val.assume_init() })
}

fn read_mem_entries_to_iovecs(
    reader: &mut Reader<'_>,
    count: usize,
    mem: &GuestMemory,
) -> Result<Box<[libc::iovec]>, ()> {
    if count > 16384 {
        return Err(());
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = reader.read_pod::<VirtioGpuMemEntry>().map_err(|_| ())?;
        let len = entry.length as usize;
        let base = if len == 0 {
            ptr::null_mut()
        } else {
            mem.gpa_to_ptr_mut(entry.addr, len).ok_or(())?
        };
        out.push(libc::iovec {
            iov_base: base.cast(),
            iov_len: len,
        });
    }
    Ok(out.into_boxed_slice())
}

fn read_sg_bytes(sg: &[(u64, usize)], mem: &GuestMemory, mut skip: usize, mut dst: &mut [u8]) -> bool {
    for &(gpa, len) in sg {
        if dst.is_empty() {
            return true;
        }
        if skip >= len {
            skip -= len;
            continue;
        }
        let avail = len - skip;
        let chunk = dst.len().min(avail);
        let addr = match gpa.checked_add(skip as u64) {
            Some(a) => a,
            None => return false,
        };
        if mem.read_gpa(addr, &mut dst[..chunk]).is_none() {
            return false;
        }
        dst = &mut dst[chunk..];
        skip = 0;
    }
    dst.is_empty()
}

struct ReadbackLayout {
    h: usize,
    stride: usize,
    offset: usize,
    row_bytes: usize,
    need: usize,
    swizzle_rb: bool,
}

impl ReadbackLayout {
    fn from_meta(meta: &DmabufInfo) -> Result<Self, u32> {
        let w = usize::try_from(meta.width).map_err(|_| VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let h = usize::try_from(meta.height).map_err(|_| VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let stride = usize::try_from(meta.stride).map_err(|_| VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let offset = usize::try_from(meta.offset).map_err(|_| VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        let row_bytes = w.checked_mul(4).ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        if stride < row_bytes || w == 0 || h == 0 {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        let need = offset
            .checked_add(
                (h - 1)
                    .checked_mul(stride)
                    .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?,
            )
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER)?;
        Ok(Self {
            h,
            stride,
            offset,
            row_bytes,
            need,
            swizzle_rb: matches!(meta.fourcc, FOURCC_AB24 | FOURCC_XB24),
        })
    }
}

fn swizzle_row_rb(dst: &mut [u8]) {
    for px in dst.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
}

fn read_iovecs_bytes(iovecs: &[libc::iovec], mut skip: usize, mut dst: &mut [u8]) -> bool {
    for iov in iovecs {
        if dst.is_empty() {
            return true;
        }
        if iov.iov_len == 0 {
            continue;
        }
        if iov.iov_base.is_null() {
            return false;
        }
        if skip >= iov.iov_len {
            skip -= iov.iov_len;
            continue;
        }
        let avail = iov.iov_len - skip;
        let chunk = dst.len().min(avail);
        // SAFETY: `iov_base..iov_base + iov_len` comes from `GuestMemory::gpa_to_ptr_mut`
        // for a live guest memory region; `skip + chunk <= iov.iov_len`.
        let src = unsafe { std::slice::from_raw_parts(iov.iov_base.cast::<u8>().add(skip), chunk) };
        dst[..chunk].copy_from_slice(src);
        dst = &mut dst[chunk..];
        skip = 0;
    }
    dst.is_empty()
}

fn readback_iovecs_bgrx(iovecs: &[libc::iovec], meta: &DmabufInfo) -> Result<Vec<u8>, u32> {
    let layout = ReadbackLayout::from_meta(meta)?;
    let mut pixels = vec![0u8; layout.h * layout.row_bytes];
    for y in 0..layout.h {
        let dst = &mut pixels[y * layout.row_bytes..(y + 1) * layout.row_bytes];
        if !read_iovecs_bytes(iovecs, layout.offset + y * layout.stride, dst) {
            return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        if layout.swizzle_rb {
            swizzle_row_rb(dst);
        }
    }
    Ok(pixels)
}

fn readback_fd_bgrx(fd: BorrowedFd<'_>, meta: &DmabufInfo) -> Result<Vec<u8>, u32> {
    let layout = ReadbackLayout::from_meta(meta)?;
    let file_len = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    if file_len < 0 || (file_len as usize) < layout.need {
        return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
    }
    let map_ptr = unsafe {
        libc::mmap(
            ptr::null_mut(),
            layout.need,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map_ptr == libc::MAP_FAILED {
        return Err(VIRTIO_GPU_RESP_ERR_UNSPEC);
    }
    let mut pixels = vec![0u8; layout.h * layout.row_bytes];
    for y in 0..layout.h {
        let src = unsafe {
            std::slice::from_raw_parts(
                map_ptr.cast::<u8>().add(layout.offset + y * layout.stride),
                layout.row_bytes,
            )
        };
        let dst = &mut pixels[y * layout.row_bytes..(y + 1) * layout.row_bytes];
        dst.copy_from_slice(src);
        if layout.swizzle_rb {
            swizzle_row_rb(dst);
        }
    }
    unsafe {
        libc::munmap(map_ptr, layout.need);
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::RetiredFence;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{FromRawFd, OwnedFd};

    struct MockBackend {
        retired: Vec<RetiredFence>,
        fences_created: Vec<(u32, u32, u32, u64)>,
        unreffed: Vec<u32>,
        dmabufs: HashMap<u32, OwnedFd>,
        ctxs_created: Vec<(u32, u32, Vec<u8>)>,
        ctxs_destroyed: Vec<u32>,
        attached: Vec<(u32, u32)>,
        detached: Vec<(u32, u32)>,
        submits: Vec<(u32, Vec<u32>, Vec<u64>)>,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                retired: Vec::new(),
                fences_created: Vec::new(),
                unreffed: Vec::new(),
                dmabufs: HashMap::new(),
                ctxs_created: Vec::new(),
                ctxs_destroyed: Vec::new(),
                attached: Vec::new(),
                detached: Vec::new(),
                submits: Vec::new(),
            }
        }
    }

    impl VenusBackend for MockBackend {
        fn fence_fd(&self) -> Option<&OwnedFd> {
            None
        }
        fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
            std::mem::take(&mut self.retired)
        }
        fn get_capset_info(&self, _capset_id: u32) -> (u32, u32) {
            (0, 64)
        }
        fn fill_caps(&self, _capset_id: u32, _version: u32, out: &mut [u8]) {
            out[..4].copy_from_slice(&4u32.to_le_bytes());
        }
        fn ctx_create(&mut self, ctx_id: u32, ctx_flags: u32, name: &[u8]) -> Result<(), i32> {
            self.ctxs_created.push((ctx_id, ctx_flags, name.to_vec()));
            Ok(())
        }
        fn ctx_destroy(&mut self, ctx_id: u32) {
            self.ctxs_destroyed.push(ctx_id);
        }
        fn ctx_attach_resource(&mut self, ctx_id: u32, res_id: u32) {
            self.attached.push((ctx_id, res_id));
        }
        fn ctx_detach_resource(&mut self, ctx_id: u32, res_id: u32) {
            self.detached.push((ctx_id, res_id));
        }
        fn submit_cmd(&mut self, ctx_id: u32, cmd: &[u32], f: &[u64]) -> Result<(), i32> {
            self.submits.push((ctx_id, cmd.to_vec(), f.to_vec()));
            Ok(())
        }
        fn create_blob(&mut self, args: &CreateBlobArgs) -> Result<(), i32> {
            let raw = unsafe { libc::memfd_create(c"mock-blob".as_ptr(), libc::MFD_CLOEXEC) };
            let mut f = unsafe { File::from_raw_fd(raw) };
            f.write_all(&vec![0u8; args.size as usize]).unwrap();
            self.dmabufs.insert(args.res_handle, f.into());
            Ok(())
        }
        fn resource_unref(&mut self, res_id: u32) {
            self.unreffed.push(res_id);
        }
        fn attach_backing(&mut self, _id: u32, _iov: *const libc::iovec, _n: u32) -> Result<(), i32> {
            Ok(())
        }
        fn detach_backing(&mut self, _id: u32) {}
        fn transfer_write(
            &mut self,
            _c: u32,
            _r: u32,
            _b: &VirglBox,
            _l: u32,
            _s: u32,
            _ls: u32,
            _o: u64,
        ) -> Result<(), i32> {
            Ok(())
        }
        fn transfer_read(
            &mut self,
            _c: u32,
            _r: u32,
            _b: &VirglBox,
            _l: u32,
            _s: u32,
            _ls: u32,
            _o: u64,
        ) -> Result<(), i32> {
            Ok(())
        }
        fn export_blob(&mut self, res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
            let fd = self
                .dmabufs
                .get(&res_id)
                .and_then(|f| f.try_clone().ok())
                .ok_or(-libc::EINVAL)?;
            Ok((BlobFdType::Dmabuf, fd))
        }
        fn get_map_info(&self, _res_id: u32) -> Result<u32, i32> {
            Ok(1)
        }
        fn create_context_fence(
            &mut self,
            ctx_id: u32,
            flags: u32,
            ring_idx: u32,
            fence_id: u64,
        ) -> Result<(), i32> {
            self.fences_created.push((ctx_id, flags, ring_idx, fence_id));
            Ok(())
        }
        fn reset(&mut self) {}
    }

    #[derive(Default)]
    struct TestSink {
        shm_frames: Vec<(u32, u32, u32, Vec<u8>)>,
        imports: Vec<(u64, DmabufInfo)>,
        dmabuf_frames: Vec<(u32, u64)>,
        cursor_shms: Vec<(u32, u32, i32, i32)>,
        cursor_shm_pixels: Vec<Vec<u8>>,
        cursor_dmabufs: Vec<(u64, i32, i32)>,
        destroyed: Vec<u64>,
    }

    impl DisplaySink for TestSink {
        fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
            self.shm_frames.push((display, width, height, pixels));
        }
        fn cursor_shm(&mut self, width: u32, height: u32, pixels: &[u8], x: i32, y: i32) {
            self.cursor_shms.push((width, height, x, y));
            self.cursor_shm_pixels.push(pixels.to_vec());
        }
        fn import_dmabuf(&mut self, id: u64, dmabuf: &DmabufInfo, _fd: BorrowedFd<'_>) -> io::Result<()> {
            self.imports.push((id, *dmabuf));
            Ok(())
        }
        fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()> {
            self.dmabuf_frames.push((display, id));
            Ok(())
        }
        fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32) -> io::Result<()> {
            self.cursor_dmabufs.push((id, x, y));
            Ok(())
        }
        fn destroy_dmabuf(&mut self, id: u64) {
            self.destroyed.push(id);
        }
        fn scanout_removed(&mut self, _display: u32) {}
    }

    fn make_memfd(size: usize) -> OwnedFd {
        let raw = unsafe { libc::memfd_create(c"dev-test".as_ptr(), libc::MFD_CLOEXEC) };
        let mut f = unsafe { File::from_raw_fd(raw) };
        f.write_all(&vec![0u8; size]).unwrap();
        f.into()
    }

    #[test]
    fn twod_transfer_swizzle_and_blob_formats() {
        let fd = make_memfd(65536);
        let mem = GuestMemory::from_mmap_regions(&[(0x1000_0000, 65536, 0x7f00_0000_0000, 0, fd.as_fd())])
            .unwrap();
        let mut dev = VirtioGpuDevice::new(MockBackend::new(), false);
        let mut sink = TestSink::default();

        // Create 2x2 R8G8B8X8 2D resource, attach guest backing at GPA 0x1000_8000, transfer & flush.
        let px_gpa = 0x1000_8000u64;
        let px_ptr = mem.gpa_to_ptr_mut(px_gpa, 16).unwrap();
        unsafe {
            // R=0x11, G=0x22, B=0x33, X=0xff
            ptr::copy_nonoverlapping([0x11u8, 0x22, 0x33, 0xff].repeat(4).as_ptr(), px_ptr, 16);
        }
        assert_eq!(
            dev.cmd_create_2d(&VirtioGpuResourceCreate2d {
                hdr: Default::default(),
                resource_id: 1,
                format: VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM,
                width: 2,
                height: 2,
            })
            .resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        if let Some(Resource::TwoD(r2d)) = dev.resources.get_mut(&1) {
            r2d.backing.push((px_gpa, 16));
        }
        dev.cmd_transfer_2d(
            &VirtioGpuTransferToHost2d {
                hdr: Default::default(),
                r: VirtioGpuRect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                offset: 0,
                resource_id: 1,
                padding: 0,
            },
            &mem,
        );
        dev.cmd_set_scanout(
            &VirtioGpuSetScanout {
                hdr: Default::default(),
                r: VirtioGpuRect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                scanout_id: 0,
                resource_id: 1,
            },
            &mut sink,
        );
        dev.cmd_flush(
            &VirtioGpuResourceFlush {
                hdr: Default::default(),
                r: VirtioGpuRect::default(),
                resource_id: 1,
                padding: 0,
            },
            &mut sink,
        );
        assert_eq!(sink.shm_frames.len(), 1);
        assert_eq!(&sink.shm_frames[0].3[..4], &[0x33, 0x22, 0x11, 0xff]);

        // Venus blob scanouts with all 4 formats including XB24 (R8G8B8X8).
        for (idx, (fmt, fourcc)) in [
            (VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM, FOURCC_AR24),
            (VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM, FOURCC_XR24),
            (VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM, FOURCC_AB24),
            (VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM, FOURCC_XB24),
        ]
        .into_iter()
        .enumerate()
        {
            let id = 10 + idx as u32;
            let _ = dev.backend.create_blob(&CreateBlobArgs {
                res_handle: id,
                ctx_id: 1,
                blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE,
                blob_id: 1,
                size: 4096,
                iovecs: ptr::null(),
                num_iovs: 0,
            });
            dev.resources.insert(
                id,
                Resource::Blob(BlobResource {
                    size: 4096,
                    blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
                    backing_iovecs: Box::new([]),
                    shmem_offset: None,
                    scanout_meta: None,
                    imported: None,
                }),
            );
            assert_eq!(
                dev.cmd_set_scanout_blob(
                    &VirtioGpuSetScanoutBlob {
                        hdr: Default::default(),
                        r: VirtioGpuRect {
                            x: 0,
                            y: 0,
                            width: 1280,
                            height: 720,
                        },
                        scanout_id: 0,
                        resource_id: id,
                        width: 1280,
                        height: 720,
                        format: fmt,
                        padding: 0,
                        strides: [5120, 0, 0, 0],
                        offsets: [0, 0, 0, 0],
                    },
                    &mut sink,
                )
                .resp_type(),
                VIRTIO_GPU_RESP_OK_NODATA
            );
            assert_eq!(
                dev.cmd_flush(
                    &VirtioGpuResourceFlush {
                        hdr: Default::default(),
                        r: Default::default(),
                        resource_id: id,
                        padding: 0,
                    },
                    &mut sink,
                )
                .resp_type(),
                VIRTIO_GPU_RESP_OK_NODATA
            );
            assert_eq!(sink.imports.last().unwrap().1.fourcc, fourcc);
            assert_eq!(sink.imports.last().unwrap().1.modifier, 0);
        }

        // Cursor blob re-imports with 64x64 AR24 cursor metadata (destroying old scanout buf_id=1), then hides.
        dev.cmd_update_cursor(
            &VirtioGpuUpdateCursor {
                hdr: Default::default(),
                pos: VirtioGpuCursorPos {
                    scanout_id: 0,
                    x: (-4i32) as u32,
                    y: (-8i32) as u32,
                    padding: 0,
                },
                resource_id: 10,
                hot_x: 0,
                hot_y: 0,
                padding: 0,
            },
            &mut sink,
        );
        assert_eq!(sink.destroyed, vec![1]);
        assert_eq!(sink.cursor_dmabufs.last().copied(), Some((5, -4, -8)));
        dev.cmd_update_cursor(
            &VirtioGpuUpdateCursor {
                resource_id: 0,
                ..Default::default()
            },
            &mut sink,
        );
        assert_eq!(sink.cursor_shms.last().copied(), Some((0, 0, 0, 0)));

        // Fence retirement + resize event flag.
        let mut ctrlq = SplitVring::default();
        ctrlq.size = 8;
        ctrlq
            .set_addrs(&mem, 0x7f00_0000_0000, 0x7f00_0000_2000, 0x7f00_0000_1000)
            .unwrap();
        dev.pending_fences.push(PendingFence {
            ctx_id: 2,
            ring_idx: 1,
            fence_id: 5,
            head: 0,
            written: 24,
        });
        dev.backend.retired.push(RetiredFence {
            ctx_id: 2,
            ring_idx: 1,
            fence_id: 6,
        });
        assert!(dev.retire_fences(&mut ctrlq));
        assert!(dev.pending_fences.is_empty());

        dev.resize(864, 1024, 192, 120, None).unwrap();
        assert_eq!(dev.events_read, VIRTIO_GPU_EVENT_DISPLAY);
        assert_eq!(dev.display_config(), (864, 1024, 192, 120));

        ctrlq.enabled = true;
        let req = VirtioGpuGetEdid {
            hdr: VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_GET_EDID,
                ..Default::default()
            },
            scanout: 0,
            padding: 0,
        };
        let req_bytes = as_pod_bytes(&req);
        let req_ptr = mem.gpa_to_ptr_mut(0x1000_4000, req_bytes.len()).unwrap();
        let resp_gpa = 0x1000_5000u64;
        let resp_len = size_of::<VirtioGpuRespGetEdid>();
        unsafe {
            ptr::copy_nonoverlapping(req_bytes.as_ptr(), req_ptr, req_bytes.len());
            let desc_base = mem
                .hva_to_ptr_mut(0x7f00_0000_0000, 256)
                .unwrap()
                .cast::<vhost_core::vring::VringDesc>();
            ptr::write(
                desc_base.add(0),
                vhost_core::vring::VringDesc {
                    addr: 0x1000_4000,
                    len: req_bytes.len() as u32,
                    flags: vhost_core::vring::VRING_DESC_F_NEXT,
                    next: 1,
                },
            );
            ptr::write(
                desc_base.add(1),
                vhost_core::vring::VringDesc {
                    addr: resp_gpa,
                    len: resp_len as u32,
                    flags: vhost_core::vring::VRING_DESC_F_WRITE,
                    next: 0,
                },
            );
            let avail_ptr = mem.hva_to_ptr_mut(0x7f00_0000_1000, 64).unwrap();
            ptr::write(avail_ptr.add(4).cast::<u16>(), 0u16);
            (&*avail_ptr.add(2).cast::<std::sync::atomic::AtomicU16>())
                .store(1, std::sync::atomic::Ordering::Release);
        }
        dev.process_ctrlq(&mem, &mut ctrlq, None, &mut sink).unwrap();
        let resp_bytes = unsafe {
            std::slice::from_raw_parts(mem.gpa_to_ptr_mut(resp_gpa, resp_len).unwrap(), resp_len)
        };
        let resp: VirtioGpuRespGetEdid = read_pod(resp_bytes).unwrap();
        assert_eq!(resp.hdr.type_, VIRTIO_GPU_RESP_OK_EDID);
        assert_eq!(&resp.edid[..256], &build_edid(864, 1024, 192, 120));
    }

    #[derive(Default)]
    struct MockBackendReq {
        maps: std::sync::Mutex<Vec<(u8, u64, u64, bool)>>,
        unmaps: std::sync::Mutex<Vec<(u8, u64, u64)>>,
        config_changes: std::sync::Mutex<usize>,
    }

    impl BackendReq for MockBackendReq {
        fn shmem_map(
            &self,
            shmid: u8,
            shm_offset: u64,
            len: u64,
            _fd: BorrowedFd<'_>,
            writable: bool,
        ) -> io::Result<()> {
            self.maps.lock().unwrap().push((shmid, shm_offset, len, writable));
            Ok(())
        }

        fn shmem_unmap(&self, shmid: u8, shm_offset: u64, len: u64) -> io::Result<()> {
            self.unmaps.lock().unwrap().push((shmid, shm_offset, len));
            Ok(())
        }

        fn config_change(&self) -> io::Result<()> {
            *self.config_changes.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn enqueue_vring_req(
        mem: &GuestMemory,
        vq: &SplitVring,
        slot: u16,
        req: &[u8],
        resp_len: u32,
        avail_count: u16,
    ) -> u64 {
        let req_gpa = 0x1000_4000 + u64::from(slot) * 0x400;
        let resp_gpa = req_gpa + 0x200;
        let p_req = mem.gpa_to_ptr_mut(req_gpa, req.len()).unwrap();
        let desc_base = mem
            .hva_to_ptr_mut(vq.desc_addr, usize::from(vq.size) * 16)
            .unwrap()
            .cast::<vhost_core::vring::VringDesc>();
        let d0 = slot * 2;
        let d1 = slot * 2 + 1;
        unsafe {
            ptr::copy_nonoverlapping(req.as_ptr(), p_req, req.len());
            ptr::write(
                desc_base.add(usize::from(d0)),
                vhost_core::vring::VringDesc {
                    addr: req_gpa,
                    len: req.len() as u32,
                    flags: vhost_core::vring::VRING_DESC_F_NEXT,
                    next: d1,
                },
            );
            ptr::write(
                desc_base.add(usize::from(d1)),
                vhost_core::vring::VringDesc {
                    addr: resp_gpa,
                    len: resp_len,
                    flags: vhost_core::vring::VRING_DESC_F_WRITE,
                    next: 0,
                },
            );
            let avail_ptr = mem.hva_to_ptr_mut(vq.avail_addr, 64).unwrap();
            ptr::write(avail_ptr.add(4 + usize::from(slot) * 2).cast::<u16>(), d0);
            (&*avail_ptr.add(2).cast::<std::sync::atomic::AtomicU16>())
                .store(avail_count, std::sync::atomic::Ordering::Release);
        }
        resp_gpa
    }

    fn used_idx(mem: &GuestMemory, used_hva: u64) -> u16 {
        let p = mem.hva_to_ptr_mut(used_hva, 64).unwrap();
        unsafe { (&*p.add(2).cast::<std::sync::atomic::AtomicU16>()).load(std::sync::atomic::Ordering::Acquire) }
    }

    #[test]
    fn in_memory_ctrlq_and_cursorq_cover_venus_blobs_fences_and_reset() {
        let mem = GuestMemory::from_in_memory_regions(&[(0x1000_0000, 128 * 1024, 0x7f00_0000_0000)])
            .unwrap();
        let mut ctrlq = SplitVring::default();
        ctrlq.size = 32;
        ctrlq
            .set_addrs(&mem, 0x7f00_0000_0000, 0x7f00_0000_2000, 0x7f00_0000_1000)
            .unwrap();
        ctrlq.enabled = true;

        let mut cursorq = SplitVring::default();
        cursorq.size = 8;
        cursorq
            .set_addrs(&mem, 0x7f00_0000_a000, 0x7f00_0000_c000, 0x7f00_0000_b000)
            .unwrap();
        cursorq.enabled = true;

        let mut dev = VirtioGpuDevice::new(MockBackend::new(), false);
        let reqs = MockBackendReq::default();
        let mut sink = TestSink::default();
        let mut slot = 0u16;
        fn submit(
            mem: &GuestMemory,
            ctrlq: &mut SplitVring,
            slot: &mut u16,
            dev: &mut VirtioGpuDevice<MockBackend>,
            reqs: &MockBackendReq,
            sink: &mut TestSink,
            bytes: &[u8],
            rlen: u32,
        ) -> Vec<u8> {
            let s = *slot;
            *slot += 1;
            let rgpa = enqueue_vring_req(mem, ctrlq, s, bytes, rlen, *slot);
            dev.process_ctrlq(mem, ctrlq, Some(reqs), sink).unwrap();
            unsafe {
                std::slice::from_raw_parts(mem.gpa_to_ptr_mut(rgpa, rlen as usize).unwrap(), rlen as usize)
                    .to_vec()
            }
        }

        // 1. GET_DISPLAY_INFO, GET_CAPSET_INFO, GET_CAPSET
        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_GET_DISPLAY_INFO,
                ..Default::default()
            }),
            size_of::<VirtioGpuRespDisplayInfo>() as u32,
        );
        let di: VirtioGpuRespDisplayInfo = read_pod(&r).unwrap();
        assert_eq!(di.hdr.type_, VIRTIO_GPU_RESP_OK_DISPLAY_INFO);
        assert_eq!((di.pmodes[0].r.width, di.pmodes[0].r.height), (1280, 720));

        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuGetCapsetInfo {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_GET_CAPSET_INFO,
                    ..Default::default()
                },
                capset_index: 0,
                padding: 0,
            }),
            size_of::<VirtioGpuRespCapsetInfo>() as u32,
        );
        let ci: VirtioGpuRespCapsetInfo = read_pod(&r).unwrap();
        assert_eq!((ci.capset_id, ci.capset_max_size), (VIRTIO_GPU_CAPSET_VENUS, 64));

        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuGetCapset {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_GET_CAPSET,
                    ..Default::default()
                },
                capset_id: VIRTIO_GPU_CAPSET_VENUS,
                capset_version: 0,
            }),
            24 + 64,
        );
        assert_eq!(read_pod::<VirtioGpuCtrlHdr>(&r).unwrap().type_, VIRTIO_GPU_RESP_OK_CAPSET);
        assert_eq!(u32::from_le_bytes(r[24..28].try_into().unwrap()), 4);

        // 2. CTX_CREATE, RESOURCE_CREATE_BLOB, CTX_ATTACH_RESOURCE, MAP_BLOB, ASSIGN_UUID
        let mut ctx_cmd = VirtioGpuCtxCreate {
            hdr: VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_CTX_CREATE,
                ctx_id: 5,
                ..Default::default()
            },
            nlen: 4,
            context_init: VIRTIO_GPU_CAPSET_VENUS,
            debug_name: [0; 64],
        };
        ctx_cmd.debug_name[..4].copy_from_slice(b"test");
        let r = submit(&mem, &mut ctrlq, &mut slot, &mut dev, &reqs, &mut sink, as_pod_bytes(&ctx_cmd), 24);
        assert_eq!(read_pod::<VirtioGpuCtrlHdr>(&r).unwrap().type_, VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(dev.backend.ctxs_created.len(), 1);

        let create_blob = VirtioGpuResourceCreateBlob {
            hdr: VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
                ctx_id: 5,
                ..Default::default()
            },
            resource_id: 11,
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            blob_flags: VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE | VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE,
            nr_entries: 0,
            blob_id: 1,
            size: 4096,
        };
        let r = submit(&mem, &mut ctrlq, &mut slot, &mut dev, &reqs, &mut sink, as_pod_bytes(&create_blob), 24);
        assert_eq!(read_pod::<VirtioGpuCtrlHdr>(&r).unwrap().type_, VIRTIO_GPU_RESP_OK_NODATA);

        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuCtxResource {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_CTX_ATTACH_RESOURCE,
                    ctx_id: 5,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
            }),
            24,
        );
        assert_eq!(read_pod::<VirtioGpuCtrlHdr>(&r).unwrap().type_, VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(dev.backend.attached, vec![(5, 11)]);

        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceMapBlob {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
                offset: 0x2000,
            }),
            size_of::<VirtioGpuRespMapInfo>() as u32,
        );
        let mi: VirtioGpuRespMapInfo = read_pod(&r).unwrap();
        assert_eq!((mi.hdr.type_, mi.map_info), (VIRTIO_GPU_RESP_OK_MAP_INFO, 1));
        assert_eq!(*reqs.maps.lock().unwrap(), vec![(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, 0x2000, 4096, true)]);

        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceAssignUuid {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_ASSIGN_UUID,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
            }),
            size_of::<VirtioGpuRespResourceUuid>() as u32,
        );
        let uuid_resp: VirtioGpuRespResourceUuid = read_pod(&r).unwrap();
        assert_eq!(uuid_resp.hdr.type_, VIRTIO_GPU_RESP_OK_RESOURCE_UUID);
        assert_eq!(&uuid_resp.uuid[12..16], &11u32.to_be_bytes());

        // 3. SUBMIT_3D with async ring fence defers completion until retire_fences
        let used_before = used_idx(&mem, ctrlq.used_addr);
        let mut sub_cmd = Vec::from(as_pod_bytes(&VirtioGpuCmdSubmit {
            hdr: VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_SUBMIT_3D,
                flags: VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX,
                fence_id: 42,
                ctx_id: 5,
                ring_idx: 2,
                padding: [0; 3],
            },
            size: 16,
            num_in_fences: 1,
        }));
        sub_cmd.extend_from_slice(&99u64.to_le_bytes()); // 1 in_fence
        for w in [1u32, 2, 3, 4] {
            sub_cmd.extend_from_slice(&w.to_le_bytes());
        }
        let s = slot;
        slot += 1;
        enqueue_vring_req(&mem, &ctrlq, s, &sub_cmd, 24, slot);
        dev.process_ctrlq(&mem, &mut ctrlq, Some(&reqs), &mut sink).unwrap();
        assert_eq!(used_idx(&mem, ctrlq.used_addr), used_before);
        assert_eq!(dev.backend.submits, vec![(5, vec![1, 2, 3, 4], vec![99])]);
        assert_eq!(dev.backend.fences_created, vec![(5, 1, 2, 42)]);

        dev.backend.retired.push(RetiredFence {
            ctx_id: 5,
            ring_idx: 2,
            fence_id: 42,
        });
        assert!(dev.retire_fences(&mut ctrlq));
        assert_eq!(used_idx(&mem, ctrlq.used_addr), used_before + 1);

        // 4. UNMAP_BLOB, CTX_DETACH_RESOURCE, UNREF, CTX_DESTROY
        let r = submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceUnmapBlob {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_UNMAP_BLOB,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
            }),
            24,
        );
        assert_eq!(read_pod::<VirtioGpuCtrlHdr>(&r).unwrap().type_, VIRTIO_GPU_RESP_OK_NODATA);
        assert_eq!(*reqs.unmaps.lock().unwrap(), vec![(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, 0x2000, 4096)]);

        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuCtxResource {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_CTX_DETACH_RESOURCE,
                    ctx_id: 5,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
            }),
            24,
        );
        assert_eq!(dev.backend.detached, vec![(5, 11)]);

        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceUnref {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_UNREF,
                    ..Default::default()
                },
                resource_id: 11,
                padding: 0,
            }),
            24,
        );
        assert!(dev.backend.unreffed.contains(&11));

        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuCtrlHdr {
                type_: VIRTIO_GPU_CMD_CTX_DESTROY,
                ctx_id: 5,
                ..Default::default()
            }),
            24,
        );
        assert_eq!(dev.backend.ctxs_destroyed, vec![5]);

        // 5. process_cursorq with 2D cursor resource (UPDATE_CURSOR + MOVE_CURSOR)
        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceCreate2d {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_CREATE_2D,
                    ..Default::default()
                },
                resource_id: 22,
                format: VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM,
                width: 4,
                height: 4,
            }),
            24,
        );
        enqueue_vring_req(
            &mem,
            &cursorq,
            0,
            as_pod_bytes(&VirtioGpuUpdateCursor {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_UPDATE_CURSOR,
                    ..Default::default()
                },
                pos: VirtioGpuCursorPos {
                    scanout_id: 0,
                    x: 15,
                    y: 25,
                    padding: 0,
                },
                resource_id: 22,
                hot_x: 0,
                hot_y: 0,
                padding: 0,
            }),
            24,
            1,
        );
        enqueue_vring_req(
            &mem,
            &cursorq,
            1,
            as_pod_bytes(&VirtioGpuUpdateCursor {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_MOVE_CURSOR,
                    ..Default::default()
                },
                pos: VirtioGpuCursorPos {
                    scanout_id: 0,
                    x: 30,
                    y: 40,
                    padding: 0,
                },
                resource_id: 22,
                hot_x: 0,
                hot_y: 0,
                padding: 0,
            }),
            24,
            2,
        );
        dev.process_cursorq(&mem, &mut cursorq, &mut sink).unwrap();
        assert_eq!(used_idx(&mem, cursorq.used_addr), 2);
        assert!(sink.cursor_shms.contains(&(4, 4, 15, 25)));
        assert!(sink.cursor_shms.contains(&(4, 4, 30, 40)));

        // 6. resize triggers MockBackendReq::config_change; create+map blob 12 then reset_device unmaps it.
        dev.resize(1920, 1080, 96, 120, Some(&reqs)).unwrap();
        assert_eq!(*reqs.config_changes.lock().unwrap(), 1);
        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceCreateBlob {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_CREATE_BLOB,
                    ctx_id: 0,
                    ..Default::default()
                },
                resource_id: 12,
                blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
                blob_flags: VIRTIO_GPU_BLOB_FLAG_USE_MAPPABLE,
                nr_entries: 0,
                blob_id: 2,
                size: 8192,
            }),
            24,
        );
        submit(
            &mem,
            &mut ctrlq,
            &mut slot,
            &mut dev,
            &reqs,
            &mut sink,
            as_pod_bytes(&VirtioGpuResourceMapBlob {
                hdr: VirtioGpuCtrlHdr {
                    type_: VIRTIO_GPU_CMD_RESOURCE_MAP_BLOB,
                    ..Default::default()
                },
                resource_id: 12,
                padding: 0,
                offset: 0x4000,
            }),
            size_of::<VirtioGpuRespMapInfo>() as u32,
        );
        dev.reset_device(Some(&reqs), &mut sink);
        assert!(reqs.unmaps.lock().unwrap().contains(&(VIRTIO_GPU_SHM_ID_HOST_VISIBLE, 0x4000, 8192)));
    }

    #[test]
    fn blob_mem_guest_scanout_reads_backing_iovecs_with_stride_offset_and_swizzle() {
        let fd = make_memfd(65536);
        let mem = GuestMemory::from_mmap_regions(&[(0x1000_0000, 65536, 0x7f00_0000_0000, 0, fd.as_fd())])
            .unwrap();
        let mut dev = VirtioGpuDevice::new(MockBackend::new(), false);
        let mut sink = TestSink::default();

        // Populate a 2x2 R8G8B8A8 scanout across two split guest-RAM iovecs with offset=4 and stride=12.
        // Layout: 4-byte skip + row 0 (8 px + 4 pad) = 16 bytes; row 1 (8 px + 4 pad) = 12 bytes -> 28 bytes total.
        // Split at 18 bytes across GPA 0x1000_2000 (len 18) and GPA 0x1000_4000 (len 14).
        let part1 = mem.gpa_to_ptr_mut(0x1000_2000, 18).unwrap();
        let part2 = mem.gpa_to_ptr_mut(0x1000_4000, 14).unwrap();
        let raw = [
            0xaa, 0xaa, 0xaa, 0xaa, // offset = 4
            0x11, 0x22, 0x33, 0xff, // (0, 0) RGBA
            0x44, 0x55, 0x66, 0xff, // (1, 0) RGBA
            0xbb, 0xbb, 0xbb, 0xbb, // stride padding
            0x77, 0x88, 0x99, 0xee, // (0, 1) RGBA (crosses split boundary!)
            0x10, 0x20, 0x30, 0xdd, // (1, 1) RGBA
            0xcc, 0xcc, 0xcc, 0xcc, // tail padding
        ];
        unsafe {
            ptr::copy_nonoverlapping(raw[..18].as_ptr(), part1, 18);
            ptr::copy_nonoverlapping(raw[18..].as_ptr(), part2, raw.len() - 18);
        }

        let iovs = vec![
            libc::iovec {
                iov_base: part1.cast(),
                iov_len: 18,
            },
            libc::iovec {
                iov_base: part2.cast(),
                iov_len: 14,
            },
        ]
        .into_boxed_slice();
        dev.resources.insert(
            77,
            Resource::Blob(BlobResource {
                size: 32,
                blob_mem: VIRTIO_GPU_BLOB_MEM_GUEST,
                backing_iovecs: iovs,
                shmem_offset: None,
                scanout_meta: None,
                imported: None,
            }),
        );
        assert_eq!(
            dev.cmd_set_scanout_blob(
                &VirtioGpuSetScanoutBlob {
                    hdr: Default::default(),
                    r: VirtioGpuRect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    scanout_id: 0,
                    resource_id: 77,
                    width: 2,
                    height: 2,
                    format: VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM,
                    padding: 0,
                    strides: [12, 0, 0, 0],
                    offsets: [4, 0, 0, 0],
                },
                &mut sink,
            )
            .resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert_eq!(
            dev.cmd_flush(
                &VirtioGpuResourceFlush {
                    hdr: Default::default(),
                    r: Default::default(),
                    resource_id: 77,
                    padding: 0,
                },
                &mut sink,
            )
            .resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert!(sink.imports.is_empty());
        assert_eq!(sink.shm_frames.len(), 1);
        assert_eq!(sink.shm_frames[0].0, 0);
        assert_eq!((sink.shm_frames[0].1, sink.shm_frames[0].2), (2, 2));
        assert_eq!(
            sink.shm_frames[0].3,
            vec![
                0x33, 0x22, 0x11, 0xff, // swizzled BGRA (0, 0)
                0x66, 0x55, 0x44, 0xff, // swizzled BGRA (1, 0)
                0x99, 0x88, 0x77, 0xee, // swizzled BGRA (0, 1)
                0x30, 0x20, 0x10, 0xdd, // swizzled BGRA (1, 1)
            ]
        );
    }

    #[test]
    fn blob_mem_guest_cursor_reads_backing_iovecs() {
        let fd = make_memfd(65536);
        let mem = GuestMemory::from_mmap_regions(&[(0x1000_0000, 65536, 0x7f00_0000_0000, 0, fd.as_fd())])
            .unwrap();
        let mut dev = VirtioGpuDevice::new(MockBackend::new(), false);
        let mut sink = TestSink::default();

        let cursor_bytes = 64 * 64 * 4;
        let ptr = mem.gpa_to_ptr_mut(0x1000_2000, cursor_bytes).unwrap();
        let mut expected = vec![0u8; cursor_bytes];
        expected[0..4].copy_from_slice(&[0x01, 0x02, 0x03, 0x80]);
        expected[cursor_bytes - 4..].copy_from_slice(&[0xfe, 0xed, 0xfa, 0xce]);
        unsafe {
            ptr::copy_nonoverlapping(expected.as_ptr(), ptr, cursor_bytes);
        }

        let iovs = vec![libc::iovec {
            iov_base: ptr.cast(),
            iov_len: cursor_bytes,
        }]
        .into_boxed_slice();
        dev.resources.insert(
            88,
            Resource::Blob(BlobResource {
                size: cursor_bytes as u64,
                blob_mem: VIRTIO_GPU_BLOB_MEM_GUEST,
                backing_iovecs: iovs,
                shmem_offset: None,
                scanout_meta: None,
                imported: None,
            }),
        );
        assert_eq!(
            dev.cmd_update_cursor(
                &VirtioGpuUpdateCursor {
                    hdr: Default::default(),
                    pos: VirtioGpuCursorPos {
                        scanout_id: 0,
                        x: 19,
                        y: 23,
                        padding: 0,
                    },
                    resource_id: 88,
                    hot_x: 1,
                    hot_y: 2,
                    padding: 0,
                },
                &mut sink,
            )
            .resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert!(sink.cursor_dmabufs.is_empty());
        assert_eq!(sink.cursor_shms.last().copied(), Some((64, 64, 19, 23)));
        assert_eq!(sink.cursor_shm_pixels.last().unwrap(), &expected);
    }
}
