//! 2D resource management, scanout/cursor presentation, and guest SHM readback helpers.

use super::{
    DisplaySink, DmabufInfo, GpuReply, Resource, ScanoutMode, TwoDResource, VirtioGpuDevice,
    traced_shmem_unmap,
};
use crate::backend::{BlobFdType, VenusBackend};
use crate::protocol::*;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr;
use vhost_core::vhost::BackendReq;
use vhost_core::vring::{GuestMemory, Reader};

impl<B: VenusBackend> VirtioGpuDevice<B> {
    pub(super) fn cmd_create_2d(&mut self, cmd: &VirtioGpuResourceCreate2d) -> GpuReply {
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
        self.pixel_bytes += bytes as u64;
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

    pub(super) fn cmd_unref(
        &mut self,
        res_id: u32,
        backend_req: Option<&dyn BackendReq>,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        let Some(res) = self.resources.remove(&res_id) else {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        };
        if let Resource::TwoD(image) = &res {
            self.pixel_bytes -= image.pixels.len() as u64;
        }
        if self.scanout_resource == Some(res_id) {
            self.scanout_resource = None;
            sink.scanout_removed(0);
        }
        if self.cursor_resource == Some(res_id) {
            self.cursor_resource = None;
            self.cursor_hot = (0, 0);
            sink.cursor_shm(0, 0, &[], 0, 0, 0, 0);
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

    pub(super) fn cmd_attach_backing(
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

    pub(super) fn cmd_detach_backing(&mut self, res_id: u32) -> GpuReply {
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

    pub(super) fn cmd_transfer_2d(
        &mut self,
        cmd: &VirtioGpuTransferToHost2d,
        mem: &GuestMemory,
    ) -> GpuReply {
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

    pub(super) fn cmd_set_scanout(
        &mut self,
        cmd: &VirtioGpuSetScanout,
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
        if !self.resources.contains_key(&cmd.resource_id) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        self.scanout_resource = Some(cmd.resource_id);
        GpuReply::NoData
    }

    pub(super) fn cmd_set_scanout_blob(
        &mut self,
        cmd: &VirtioGpuSetScanoutBlob,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        use vvv_bridge_proto::ScanoutColor;
        let extended = cmd.hdr.type_ == VVV_GPU_CMD_COLOR_SCANOUT;
        if extended && (!self.color_negotiated || self.scanout_mode != ScanoutMode::DmaBuf) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        }
        if cmd.scanout_id != 0 {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_SCANOUT_ID);
        }
        if cmd.resource_id == 0 {
            if self.scanout_resource.take().is_some() {
                sink.scanout_removed(0);
            }
            return GpuReply::NoData;
        }
        let (fourcc, color) = if extended {
            let Some(color) = ScanoutColor::from_bits(cmd.padding) else {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            };
            if !matches!(cmd.format, FOURCC_XR30 | FOURCC_AR30 | FOURCC_XR24)
                || !(1..=8192).contains(&cmd.width)
                || !(1..=8192).contains(&cmd.height)
                || cmd.strides[0] < cmd.width * 4
                || !cmd.strides[0].is_multiple_of(4)
                || !cmd.offsets[0].is_multiple_of(4)
            {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
            (cmd.format, color)
        } else if let Some(fourcc) = format_to_fourcc(cmd.format) {
            (fourcc, ScanoutColor::Srgb)
        } else {
            eprintln!(
                "vhost-gpu: unsupported SetScanoutBlob format {}",
                cmd.format
            );
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
        };
        if let Some(Resource::Blob(blob)) = self.resources.get_mut(&cmd.resource_id) {
            if extended && blob.blob_mem != VIRTIO_GPU_BLOB_MEM_HOST3D {
                return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
            }
            blob.scanout_meta = Some(DmabufInfo {
                color,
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

    pub(super) fn cmd_flush(
        &mut self,
        cmd: &VirtioGpuResourceFlush,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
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
            let _ = self.emit_cursor_resource(res_id, true, sink);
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
                if matches!(info.fourcc, FOURCC_XR30 | FOURCC_AR30)
                    || info.color != vvv_bridge_proto::ScanoutColor::Srgb
                {
                    return Err(VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER);
                }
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
                } else if self.scanout_mode == ScanoutMode::Shm {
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
                self.sync_blob_traced(res_id)?;
                sink.frame_dmabuf(0, buf_id)
                    .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
            Action::ImportAndPresent { info } => {
                match self.export_or_import_blob(res_id, info, sink)? {
                    Ok(buf_id) => {
                        self.sync_blob_traced(res_id)?;
                        sink.frame_dmabuf(0, buf_id)
                            .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
                    }
                    Err(pixels) => {
                        sink.frame_shm(0, info.width, info.height, pixels);
                        Ok(())
                    }
                }
            }
        }
    }

    fn readback_blob_bgrx(&mut self, res_id: u32, meta: &DmabufInfo) -> Result<Vec<u8>, u32> {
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

    pub(super) fn cmd_update_cursor(
        &mut self,
        cmd: &VirtioGpuUpdateCursor,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        let pos = (cmd.pos.x as i32, cmd.pos.y as i32);
        self.cursor_pos = pos;
        if cmd.resource_id == 0 {
            self.cursor_resource = None;
            self.cursor_hot = (0, 0);
            sink.cursor_shm(0, 0, &[], 0, 0, 0, 0);
            return GpuReply::NoData;
        }
        if !self.resources.contains_key(&cmd.resource_id) {
            return GpuReply::Err(VIRTIO_GPU_RESP_ERR_INVALID_RESOURCE_ID);
        }
        self.cursor_resource = Some(cmd.resource_id);
        self.cursor_hot = (cmd.hot_x, cmd.hot_y);
        match self.emit_cursor_resource(cmd.resource_id, true, sink) {
            Ok(()) => GpuReply::NoData,
            Err(code) => GpuReply::Err(code),
        }
    }

    pub(super) fn cmd_move_cursor(
        &mut self,
        cmd: &VirtioGpuUpdateCursor,
        sink: &mut impl DisplaySink,
    ) -> GpuReply {
        self.cursor_pos = (cmd.pos.x as i32, cmd.pos.y as i32);
        if let Some(res_id) = self.cursor_resource {
            let _ = self.emit_cursor_resource(res_id, false, sink);
        }
        GpuReply::NoData
    }

    fn emit_cursor_resource(
        &mut self,
        res_id: u32,
        sync_pixels: bool,
        sink: &mut impl DisplaySink,
    ) -> Result<(), u32> {
        let (x, y) = self.cursor_pos;
        let (hot_x, hot_y) = self.cursor_hot;
        enum CursorAction {
            Shm { w: u32, h: u32, pixels: Vec<u8> },
            DmabufExisting(u64),
            DmabufImport,
        }

        let cursor_info = DmabufInfo {
            width: 64,
            height: 64,
            fourcc: FOURCC_AR24,
            color: Default::default(),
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
                } else if self.scanout_mode == ScanoutMode::Shm {
                    let pixels = self.readback_blob_bgrx(res_id, &cursor_info)?;
                    sink.cursor_shm(64, 64, &pixels, x, y, hot_x, hot_y);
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
                sink.cursor_shm(w, h, &pixels, x, y, hot_x, hot_y);
                Ok(())
            }
            CursorAction::DmabufExisting(buf_id) => {
                if sync_pixels {
                    self.sync_blob_traced(res_id)?;
                }
                sink.cursor_dmabuf(buf_id, x, y, hot_x, hot_y)
                    .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
            }
            CursorAction::DmabufImport => {
                match self.export_or_import_blob(res_id, cursor_info, sink)? {
                    Ok(buf_id) => {
                        self.sync_blob_traced(res_id)?;
                        sink.cursor_dmabuf(buf_id, x, y, hot_x, hot_y)
                            .map_err(|_| VIRTIO_GPU_RESP_ERR_UNSPEC)
                    }
                    Err(pixels) => {
                        sink.cursor_shm(64, 64, &pixels, x, y, hot_x, hot_y);
                        Ok(())
                    }
                }
            }
        }
    }
}

pub(super) fn read_mem_entries_to_iovecs(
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

pub(super) fn read_sg_bytes(
    sg: &[(u64, usize)],
    mem: &GuestMemory,
    mut skip: usize,
    mut dst: &mut [u8],
) -> bool {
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
