//! VirtIO-GPU device state machine handling 2D resources natively and Venus blobs via `VenusBackend`.

mod scanout;
mod venus;
#[cfg(test)]
mod tests;

use crate::backend::{VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, VenusBackend, VirglBox};
use crate::edid::build_edid;
use crate::protocol::*;
use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::os::fd::BorrowedFd;
use std::sync::OnceLock;
use std::time::Instant;
use venus::read_rest;
use vhost_core::vhost::{BackendReq, VhostHandler};
use vhost_core::vring::{DescChain, GuestMemory, Reader, SplitVring, Writer};

pub(super) fn stall_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("VVV_TRACE_STALL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    })
}

pub(super) fn monotonic_secs() -> f64 {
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
        VVV_GPU_CMD_COLOR_SCANOUT => "COLOR_SCANOUT",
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

pub(super) fn traced_shmem_map(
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

pub(super) fn traced_shmem_unmap(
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

pub use vvv_bridge_proto::Dmabuf as DmabufInfo;

pub trait DisplaySink {
    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>);
    fn cursor_shm(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    );
    fn import_dmabuf(&mut self, id: u64, dmabuf: &DmabufInfo, fd: BorrowedFd<'_>) -> io::Result<()>;
    fn frame_dmabuf(&mut self, display: u32, id: u64) -> io::Result<()>;
    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()>;
    fn destroy_dmabuf(&mut self, id: u64);
    fn scanout_removed(&mut self, display: u32);
}

pub(super) struct TwoDResource {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) format: u32,
    pub(super) pixels: Vec<u8>, // Always normalized to BGRA/BGRX (4 Bpp)
    pub(super) backing: Vec<(u64, usize)>,
}

pub(super) struct BlobResource {
    pub(super) size: u64,
    pub(super) blob_mem: u32,
    // Heap-pinned so `res->iov` stored inside `virglrenderer` never moves or dangles.
    pub(super) backing_iovecs: Box<[libc::iovec]>,
    pub(super) shmem_offset: Option<u64>,
    pub(super) scanout_meta: Option<DmabufInfo>,
    pub(super) imported: Option<(u64, DmabufInfo)>,
}

pub(super) enum Resource {
    TwoD(TwoDResource),
    Blob(BlobResource),
}

pub(super) enum GpuReply {
    NoData,
    DisplayInfo(u32, u32),
    CapsetInfo {
        capset_id: u32,
        max_ver: u32,
        max_size: u32,
    },
    Capset(Vec<u8>),
    Edid(Vec<u8>),
    ResourceUuid([u8; 16]),
    MapInfo(u32),
    Err(u32),
}

impl GpuReply {
    pub(super) fn resp_type(&self) -> u32 {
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
                msg.size = edid.len() as u32;
                msg.edid[..edid.len()].copy_from_slice(&edid);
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

pub(super) struct PendingFence {
    pub(super) ctx_id: u32,
    pub(super) ring_idx: u32,
    pub(super) fence_id: u64,
    pub(super) head: u16,
    pub(super) written: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanoutMode {
    DmaBuf,
    Shm,
    Disabled,
}

pub struct VirtioGpuDevice<B: VenusBackend> {
    pub backend: B,
    scanout_mode: ScanoutMode,
    pub(crate) color_negotiated: bool,
    pub(crate) viewer_hdr: Option<bool>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) dpi: u32,
    pub(super) refresh_rate: u32,
    pub(super) events_read: u32,
    pub(super) scanout_resource: Option<u32>,
    pub(super) cursor_resource: Option<u32>,
    pub(super) cursor_pos: (i32, i32),
    pub(super) cursor_hot: (u32, u32),
    pub(super) next_dmabuf_id: u64,
    pub(super) resources: HashMap<u32, Resource>,
    pub(super) pixel_bytes: u64,
    pub(super) pending_fences: Vec<PendingFence>,
    pub(super) completed_fences: HashMap<(u32, u32), u64>,
}

impl<B: VenusBackend> VirtioGpuDevice<B> {
    pub fn new(backend: B, scanout_mode: ScanoutMode) -> Self {
        Self {
            backend,
            scanout_mode,
            color_negotiated: false,
            viewer_hdr: None,
            width: 1280,
            height: 720,
            dpi: 96,
            refresh_rate: 60,
            events_read: 0,
            scanout_resource: None,
            cursor_resource: None,
            cursor_pos: (0, 0),
            cursor_hot: (0, 0),
            next_dmabuf_id: 1,
            resources: HashMap::new(),
            pixel_bytes: 0,
            pending_fences: Vec::new(),
            completed_fences: HashMap::new(),
        }
    }

    pub(crate) fn set_acked_features(&mut self, features: u64) {
        // Match the guest driver's prerequisites before exposing the HDR EDID.
        const REQUIRED: u64 = (1 << VVV_GPU_F_COLOR_SCANOUT)
            | (1 << VIRTIO_GPU_F_EDID)
            | (1 << VIRTIO_GPU_F_RESOURCE_BLOB);
        self.color_negotiated =
            self.scanout_mode == ScanoutMode::DmaBuf && features & REQUIRED == REQUIRED;
        if !self.color_negotiated {
            self.viewer_hdr = None;
        }
    }

    fn edid(&self) -> Vec<u8> {
        let base = build_edid(self.width, self.height, self.dpi, self.refresh_rate);
        if self.color_negotiated {
            crate::edid::hdr_edid(base).to_vec()
        } else {
            base.to_vec()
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
        self.pixel_bytes = 0;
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
        self.cursor_pos = (0, 0);
        self.cursor_hot = (0, 0);
        if self.cursor_resource.take().is_some() {
            sink.cursor_shm(0, 0, &[], 0, 0, 0, 0);
        }
        self.events_read = 0;
        self.color_negotiated = false;
        self.viewer_hdr = None;
        self.backend.reset();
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
        if self.retire_fences(mem, ctrlq) {
            ctrlq.signal_used(mem);
        }
        let mut completed_any = false;
        while let Some(chain) = ctrlq.pop_avail(mem)? {
            chains += 1;
            let (retired_sync, flush_now) =
                self.handle_ctrl_chain(chain, mem, ctrlq, backend_req, sink);
            if retired_sync {
                if flush_now {
                    ctrlq.signal_used(mem);
                    completed_any = false;
                } else {
                    completed_any = true;
                }
            }
        }
        if self.retire_fences(mem, ctrlq) {
            completed_any = true;
        }
        if completed_any {
            ctrlq.signal_used(mem);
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
            cursorq.push_used(mem, head, written);
            completed_any = true;
        }
        if completed_any {
            cursorq.signal_used(mem);
        }
        Ok(())
    }

    fn handle_ctrl_chain(
        &mut self,
        chain: DescChain<'_>,
        mem: &GuestMemory,
        ctrlq: &mut SplitVring,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> (bool, bool) {
        let head = chain.head;
        let (hdr, reply, destroyed_ctx, async_fence, fence_submitted) = {
            let (mut reader, _writer) = chain.split();
            let mut hdr_bytes = [0u8; size_of::<VirtioGpuCtrlHdr>()];
            if reader.read_exact(&mut hdr_bytes).is_err() {
                drop(_writer);
                let (_, mut w) = chain.split();
                let dummy = VirtioGpuCtrlHdr::default();
                let written = GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER).encode(&dummy, &mut w);
                ctrlq.push_used(mem, head, written);
                return (true, false);
            }
            let hdr: VirtioGpuCtrlHdr = read_pod(&hdr_bytes).unwrap();
            let destroyed_ctx = if hdr.type_ == VIRTIO_GPU_CMD_CTX_DESTROY {
                Some(hdr.ctx_id)
            } else {
                None
            };
            let is_async_fence = (hdr.flags & VIRTIO_GPU_FLAG_FENCE) != 0
                && (hdr.flags & VIRTIO_GPU_FLAG_INFO_RING_IDX) != 0
                && hdr.ctx_id != 0;
            let async_fence = if is_async_fence && destroyed_ctx.is_none() {
                let key = (hdr.ctx_id, u32::from(hdr.ring_idx));
                let already_done = self
                    .completed_fences
                    .get(&key)
                    .is_some_and(|&max_id| hdr.fence_id <= max_id);
                if already_done {
                    None
                } else {
                    Some((
                        VIRGL_RENDERER_FENCE_FLAG_MERGEABLE,
                        u32::from(hdr.ring_idx),
                        hdr.fence_id,
                    ))
                }
            } else {
                None
            };
            let thresh = stall_threshold_ms();
            let t0 = (thresh > 0).then(Instant::now);
            let (reply, fence_submitted) = if hdr.type_ == VIRTIO_GPU_CMD_SUBMIT_3D {
                match read_rest::<VirtioGpuCmdSubmit>(&hdr_bytes, &mut reader) {
                    Some(cmd) => self.cmd_submit_3d(hdr.ctx_id, &cmd, &mut reader, async_fence),
                    None => (GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER), false),
                }
            } else {
                (
                    self.dispatch_ctrl(&hdr_bytes, &hdr, &mut reader, mem, backend_req, sink),
                    false,
                )
            };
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
            (hdr, reply, destroyed_ctx, async_fence, fence_submitted)
        };

        let (_, mut writer) = chain.split();
        let written = if writer.available() > 0 {
            reply.encode(&hdr, &mut writer)
        } else {
            0
        };

        if let Some((flags, ring_idx, fence_id)) = async_fence {
            let fence_ok = if fence_submitted {
                true
            } else {
                let thresh = stall_threshold_ms();
                let t0 = (thresh > 0).then(Instant::now);
                let ok = self
                    .backend
                    .create_context_fence(hdr.ctx_id, flags, ring_idx, fence_id)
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
                ok
            };
            if fence_ok {
                self.pending_fences.push(PendingFence {
                    ctx_id: hdr.ctx_id,
                    ring_idx,
                    fence_id,
                    head,
                    written,
                });
                return (false, false);
            }
        }

        if let Some(ctx_id) = destroyed_ctx {
            self.completed_fences.retain(|&(c, _), _| c != ctx_id);
            let mut keep = Vec::new();
            for pf in self.pending_fences.drain(..) {
                if pf.ctx_id == ctx_id {
                    ctrlq.push_used(mem, pf.head, pf.written);
                } else {
                    keep.push(pf);
                }
            }
            self.pending_fences = keep;
        }

        ctrlq.push_used(mem, head, written);
        (true, hdr.type_ == VIRTIO_GPU_CMD_RESOURCE_FLUSH)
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
                GpuReply::Edid(self.edid())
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
            VIRTIO_GPU_CMD_SET_SCANOUT_BLOB | VVV_GPU_CMD_COLOR_SCANOUT => {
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
}

pub struct VhostDeviceAdapter<'a, B: VenusBackend, S: DisplaySink> {
    pub dev: &'a mut VirtioGpuDevice<B>,
    pub sink: &'a mut S,
}

impl<B: VenusBackend, S: DisplaySink> VhostHandler for VhostDeviceAdapter<'_, B, S> {
    fn advertised_features(&self) -> u64 {
        (1u64 << VIRTIO_GPU_F_VIRGL)
            | (u64::from(self.dev.scanout_mode == ScanoutMode::DmaBuf) << VVV_GPU_F_COLOR_SCANOUT)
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
            blob_alignment: 0,
            viewer_range: if self.dev.color_negotiated {
                self.dev.viewer_hdr.map_or(0, |hdr| 1 + u32::from(hdr))
            } else {
                0
            },
        };
        vhost_core::pod::read_pod_slice(&cfg, offset, dst);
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
