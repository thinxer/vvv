//! Venus blob lifecycle, SHM BAR mapping, 3D command submission, and async fence retirement.

use super::scanout::read_mem_entries_to_iovecs;
use super::{
    BlobResource, GpuReply, Resource, VirtioGpuDevice, monotonic_secs,
    stall_threshold_ms, traced_shmem_map, traced_shmem_unmap,
};
use crate::backend::{BlobFdType, CreateBlobArgs, VenusBackend};
use crate::protocol::*;
use std::mem::size_of;
use std::os::fd::AsFd;
use std::ptr;
use std::time::Instant;
use vhost_core::vhost::BackendReq;
use vhost_core::vring::{GuestMemory, Reader, SplitVring};

impl<B: VenusBackend> VirtioGpuDevice<B> {
    pub(super) fn sync_blob_traced(&mut self, res_id: u32) -> Result<(), u32> {
        let thresh = stall_threshold_ms();
        let t0 = (thresh > 0).then(Instant::now);
        let result = self.backend.sync_blob(res_id);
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
        result.map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
    }

    pub fn retire_fences(&mut self, mem: &GuestMemory, ctrlq: &mut SplitVring) -> bool {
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
                ctrlq.push_used(mem, pf.head, pf.written);
                completed = true;
            } else {
                keep.push(pf);
            }
        }
        self.pending_fences = keep;
        completed
    }

    pub(super) fn cmd_create_blob(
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

    pub(super) fn cmd_map_blob(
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

    pub(super) fn cmd_unmap_blob(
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

    pub(super) fn cmd_submit_3d(
        &mut self,
        ctx_id: u32,
        cmd: &VirtioGpuCmdSubmit,
        reader: &mut Reader<'_>,
        async_fence: Option<(u32, u32, u64)>,
    ) -> (GpuReply, bool) {
        let num_in_fences = cmd.num_in_fences as usize;
        let cmd_size = cmd.size as usize;
        if cmd_size == 0 && reader.remaining() == 0 {
            return (GpuReply::NoData, false);
        }
        if cmd_size % 4 != 0 || num_in_fences > 1024 {
            return (GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER), false);
        }
        let mut in_fences = Vec::with_capacity(num_in_fences);
        for _ in 0..num_in_fences {
            let Ok(f) = reader.read_pod::<u64>() else {
                return (GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER), false);
            };
            in_fences.push(f);
        }
        let mut bytes = vec![0u8; cmd_size];
        if reader.read_exact(&mut bytes).is_err() {
            return (GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER), false);
        }
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        match self
            .backend
            .submit_cmd_with_fence(ctx_id, &words, &in_fences, async_fence)
        {
            Ok(fence_submitted) => (GpuReply::NoData, fence_submitted),
            Err(rc) => {
                eprintln!(
                    "vhost-gpu: SUBMIT_3D FAILED ctx={ctx_id} ndw={} err={rc}",
                    words.len()
                );
                (GpuReply::Err(VIRTIO_GPU_RESP_ERR_UNSPEC), false)
            }
        }
    }
}

pub(super) fn read_rest<T: Pod>(
    hdr_bytes: &[u8; size_of::<VirtioGpuCtrlHdr>()],
    reader: &mut Reader<'_>,
) -> Option<T> {
    reader.read_pod_with_prefix(hdr_bytes).ok()
}
