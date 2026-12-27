use super::*;
use crate::backend::{BlobFdType, CreateBlobArgs, RetiredFence};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

struct MockBackend {
    sync_result: Result<(), i32>,
    sync_calls: Vec<u32>,
    retired: Vec<RetiredFence>,
    fences_created: Vec<(u32, u32, u32, u64)>,
    unreffed: Vec<u32>,
    dmabufs: HashMap<u32, OwnedFd>,
    ctxs_created: Vec<(u32, u32, Vec<u8>)>,
    ctxs_destroyed: Vec<u32>,
    attached: Vec<(u32, u32)>,
    detached: Vec<(u32, u32)>,
    submits: Vec<(u32, Vec<u32>, Vec<u64>)>,
    submits_with_fence: Vec<(u32, Vec<u32>, Option<(u32, u32, u64)>)>,
    pipeline_fence: bool,
}

impl MockBackend {
    fn new() -> Self {
        Self {
            sync_result: Ok(()),
            sync_calls: Vec::new(),
            retired: Vec::new(),
            fences_created: Vec::new(),
            unreffed: Vec::new(),
            dmabufs: HashMap::new(),
            ctxs_created: Vec::new(),
            ctxs_destroyed: Vec::new(),
            attached: Vec::new(),
            detached: Vec::new(),
            submits: Vec::new(),
            submits_with_fence: Vec::new(),
            pipeline_fence: false,
        }
    }
}

impl VenusBackend for MockBackend {
    fn sync_blob(&mut self, res_id: u32) -> Result<(), i32> {
        self.sync_calls.push(res_id);
        self.sync_result
    }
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
    fn submit_cmd_with_fence(
        &mut self,
        ctx_id: u32,
        cmd: &[u32],
        f: &[u64],
        fence: Option<(u32, u32, u64)>,
    ) -> Result<bool, i32> {
        self.submits.push((ctx_id, cmd.to_vec(), f.to_vec()));
        self.submits_with_fence.push((ctx_id, cmd.to_vec(), fence));
        Ok(self.pipeline_fence && fence.is_some())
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
    cursor_shms: Vec<(u32, u32, i32, i32, u32, u32)>,
    cursor_shm_pixels: Vec<Vec<u8>>,
    cursor_dmabufs: Vec<(u64, i32, i32, u32, u32)>,
    destroyed: Vec<u64>,
}

impl DisplaySink for TestSink {
    fn frame_shm(&mut self, display: u32, width: u32, height: u32, pixels: Vec<u8>) {
        self.shm_frames.push((display, width, height, pixels));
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
        self.cursor_shms
            .push((width, height, x, y, hot_x, hot_y));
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
    fn cursor_dmabuf(&mut self, id: u64, x: i32, y: i32, hot_x: u32, hot_y: u32) -> io::Result<()> {
        self.cursor_dmabufs.push((id, x, y, hot_x, hot_y));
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
fn hdr_edid_requires_gpu_scanout_and_guest_support() {
    let base = build_edid(1280, 720, 96, 60);
    let color = 1 << VVV_GPU_F_COLOR_SCANOUT;
    for mode in [ScanoutMode::DmaBuf, ScanoutMode::Shm, ScanoutMode::Disabled] {
        let mut dev = VirtioGpuDevice::new(MockBackend::new(), mode);
        let mut sink = TestSink::default();
        let offered = VhostDeviceAdapter {
            dev: &mut dev,
            sink: &mut sink,
        }
        .advertised_features();
        assert_eq!(offered & color != 0, mode == ScanoutMode::DmaBuf);
        assert_eq!(dev.edid(), base);
        for missing in [
            color,
            1 << VIRTIO_GPU_F_EDID,
            1 << VIRTIO_GPU_F_RESOURCE_BLOB,
        ] {
            dev.set_acked_features(offered & !missing);
            assert_eq!(dev.edid(), base);
        }
        dev.set_acked_features(offered);
        if mode == ScanoutMode::DmaBuf {
            assert_eq!(dev.edid(), crate::edid::hdr_edid(base));
        } else {
            assert_eq!(dev.edid(), base);
        }
    }
}

#[test]
fn color_scanout_requires_negotiation_and_reimports_on_color_change() {
    use vvv_bridge_proto::ScanoutColor;
    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
    let mut sink = TestSink::default();
    dev.backend.dmabufs.insert(1, make_memfd(4096));
    dev.resources.insert(
        1,
        Resource::Blob(BlobResource {
            size: 4096,
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            backing_iovecs: Box::new([]),
            shmem_offset: None,
            scanout_meta: None,
            imported: None,
        }),
    );
    let mut cmd = VirtioGpuSetScanoutBlob {
        resource_id: 1,
        width: 32,
        height: 32,
        format: FOURCC_AR30,
        strides: [128, 0, 0, 0],
        ..Default::default()
    };
    cmd.hdr.type_ = VVV_GPU_CMD_COLOR_SCANOUT;
    let invalid = VIRTIO_GPU_RESP_ERR_INVALID_PARAMETER;
    assert_eq!(
        dev.cmd_set_scanout_blob(&cmd, &mut sink).resp_type(),
        invalid
    );
    dev.color_negotiated = true;
    cmd.padding = 2; // PQ without BT.2020.
    assert_eq!(
        dev.cmd_set_scanout_blob(&cmd, &mut sink).resp_type(),
        invalid
    );
    cmd.padding = 3;
    dev.scanout_mode = ScanoutMode::Shm;
    assert_eq!(
        dev.cmd_set_scanout_blob(&cmd, &mut sink).resp_type(),
        invalid
    );
    dev.scanout_mode = ScanoutMode::DmaBuf;
    let flush = VirtioGpuResourceFlush {
        resource_id: 1,
        ..Default::default()
    };
    for color in [
        ScanoutColor::Bt2020Pq,
        ScanoutColor::Srgb,
        ScanoutColor::Srgb,
    ] {
        cmd.padding = color as u32;
        assert_eq!(
            dev.cmd_set_scanout_blob(&cmd, &mut sink).resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert_eq!(
            dev.cmd_flush(&flush, &mut sink).resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert_eq!(sink.imports.last().unwrap().1.color, color);
    }
    assert_eq!(sink.imports.len(), 2);
    assert_eq!(sink.destroyed, [sink.imports[0].0]);
    assert_ne!(sink.imports[0].0, sink.imports[1].0);
    assert!(sink.shm_frames.is_empty());
    dev.viewer_hdr = Some(true);
    dev.reset_device(None, &mut sink);
    assert!(!dev.color_negotiated);
    assert_eq!(dev.viewer_hdr, None);
}

#[test]
fn twod_transfer_swizzle_and_blob_formats() {
    let fd = make_memfd(65536);
    let mem = GuestMemory::from_mmap_regions(&[(0x1000_0000, 65536, 0x7f00_0000_0000, 0, fd.as_fd())])
        .unwrap();
    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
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
    assert_eq!(dev.pixel_bytes, 16);
    dev.cmd_unref(1, None, &mut sink);
    assert_eq!(dev.pixel_bytes, 0);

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

        dev.backend.sync_result = Err(-libc::ETIMEDOUT);
        let flush = VirtioGpuResourceFlush {
            resource_id: id,
            ..Default::default()
        };
        let frames = sink.dmabuf_frames.len();
        assert_eq!(
            dev.cmd_flush(&flush, &mut sink).resp_type(),
            VIRTIO_GPU_RESP_ERR_UNSPEC
        );
        assert_eq!(sink.dmabuf_frames.len(), frames);
        dev.backend.sync_result = Ok(());
        assert_eq!(
            dev.cmd_flush(&flush, &mut sink).resp_type(),
            VIRTIO_GPU_RESP_OK_NODATA
        );
        assert_eq!(sink.dmabuf_frames.len(), frames + 1);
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
            hot_x: 7,
            hot_y: 11,
            padding: 0,
        },
        &mut sink,
    );
    assert_eq!(sink.destroyed, vec![1]);
    assert_eq!(sink.cursor_dmabufs.last().copied(), Some((5, -4, -8, 7, 11)));
    dev.cmd_update_cursor(
        &VirtioGpuUpdateCursor {
            resource_id: 0,
            ..Default::default()
        },
        &mut sink,
    );
    assert_eq!(sink.cursor_shms.last().copied(), Some((0, 0, 0, 0, 0, 0)));

    // Fence retirement + resize event flag.
    let mut ctrlq = SplitVring::default();
    ctrlq.set_size(8).unwrap();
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
    assert!(dev.retire_fences(&mem, &mut ctrlq));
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
    assert_eq!(resp.size, 256);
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
        .hva_to_ptr_mut(vq.desc_addr, usize::from(vq.size()) * 16)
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
    ctrlq.set_size(32).unwrap();
    ctrlq
        .set_addrs(&mem, 0x7f00_0000_0000, 0x7f00_0000_2000, 0x7f00_0000_1000)
        .unwrap();
    ctrlq.enabled = true;

    let mut cursorq = SplitVring::default();
    cursorq.set_size(8).unwrap();
    cursorq
        .set_addrs(&mem, 0x7f00_0000_a000, 0x7f00_0000_c000, 0x7f00_0000_b000)
        .unwrap();
    cursorq.enabled = true;

    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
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
    assert!(dev.retire_fences(&mem, &mut ctrlq));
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
            hot_x: 5,
            hot_y: 9,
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
    assert!(sink.cursor_shms.contains(&(4, 4, 15, 25, 5, 9)));
    assert!(sink.cursor_shms.contains(&(4, 4, 30, 40, 5, 9)));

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
    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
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
    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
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
    assert_eq!(sink.cursor_shms.last().copied(), Some((64, 64, 19, 23, 1, 2)));
    assert_eq!(sink.cursor_shm_pixels.last().unwrap(), &expected);
}

#[test]
fn move_cursor_skips_sync_blob_while_update_cursor_syncs() {
    let mut dev = VirtioGpuDevice::new(MockBackend::new(), ScanoutMode::DmaBuf);
    let mut sink = TestSink::default();

    let cursor_bytes = 64 * 64 * 4;
    dev.backend
        .create_blob(&CreateBlobArgs {
            res_handle: 91,
            ctx_id: 1,
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            blob_flags: VIRTIO_GPU_BLOB_FLAG_USE_SHAREABLE,
            blob_id: 1,
            size: cursor_bytes,
            iovecs: ptr::null(),
            num_iovs: 0,
        })
        .unwrap();
    dev.resources.insert(
        91,
        Resource::Blob(BlobResource {
            size: cursor_bytes,
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            backing_iovecs: Box::new([]),
            shmem_offset: None,
            scanout_meta: None,
            imported: None,
        }),
    );

    let update = VirtioGpuUpdateCursor {
        hdr: Default::default(),
        pos: VirtioGpuCursorPos {
            scanout_id: 0,
            x: 10,
            y: 20,
            padding: 0,
        },
        resource_id: 91,
        hot_x: 3,
        hot_y: 4,
        padding: 0,
    };
    assert_eq!(
        dev.cmd_update_cursor(&update, &mut sink).resp_type(),
        VIRTIO_GPU_RESP_OK_NODATA
    );
    assert_eq!(dev.backend.sync_calls, vec![91]);

    // Moving the cursor must emit cursor_dmabuf without calling sync_blob again.
    let moved = VirtioGpuUpdateCursor {
        pos: VirtioGpuCursorPos {
            scanout_id: 0,
            x: 50,
            y: 60,
            padding: 0,
        },
        ..update
    };
    assert_eq!(
        dev.cmd_move_cursor(&moved, &mut sink).resp_type(),
        VIRTIO_GPU_RESP_OK_NODATA
    );
    assert_eq!(dev.backend.sync_calls, vec![91]);
    assert_eq!(sink.cursor_dmabufs.len(), 2);
    assert_eq!(sink.cursor_dmabufs[1].1, 50);
    assert_eq!(sink.cursor_dmabufs[1].2, 60);

    // Subsequent UPDATE_CURSOR on the existing blob must still sync pixels.
    assert_eq!(
        dev.cmd_update_cursor(&moved, &mut sink).resp_type(),
        VIRTIO_GPU_RESP_OK_NODATA
    );
    assert_eq!(dev.backend.sync_calls, vec![91, 91]);
}

#[test]
fn process_ctrlq_signals_flush_and_early_fences_and_pipelines_submit_3d() {
    let mem = GuestMemory::from_in_memory_regions(&[(0x1000_0000, 128 * 1024, 0x7f00_0000_0000)])
        .unwrap();
    let mut ctrlq = SplitVring::default();
    ctrlq.set_size(32).unwrap();
    ctrlq
        .set_addrs(&mem, 0x7f00_0000_0000, 0x7f00_0000_2000, 0x7f00_0000_1000)
        .unwrap();
    let call_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(call_raw >= 0);
    let call_fd = unsafe { OwnedFd::from_raw_fd(call_raw) };
    let call_dup = call_fd.try_clone().unwrap();
    ctrlq.call_fd = Some(call_fd);
    ctrlq.enabled = true;

    let drain_signals = || -> u64 {
        let mut val = 0u64;
        let n = unsafe { libc::read(call_dup.as_raw_fd(), (&mut val as *mut u64).cast(), 8) };
        if n == 8 { val } else { 0 }
    };

    let mut backend = MockBackend::new();
    backend.pipeline_fence = true;
    let mut dev = VirtioGpuDevice::new(backend, ScanoutMode::DmaBuf);
    let mut sink = TestSink::default();

    // 1. SUBMIT_3D with async fence routes through submit_cmd_with_fence and skips create_context_fence.
    let mut submit_bytes = Vec::new();
    let submit_cmd = VirtioGpuCmdSubmit {
        hdr: VirtioGpuCtrlHdr {
            type_: VIRTIO_GPU_CMD_SUBMIT_3D,
            flags: VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX,
            fence_id: 7,
            ctx_id: 3,
            ring_idx: 2,
            padding: [0; 3],
        },
        size: 4,
        num_in_fences: 0,
    };
    submit_bytes.extend_from_slice(as_pod_bytes(&submit_cmd));
    submit_bytes.extend_from_slice(&0xdead_beefu32.to_le_bytes());
    enqueue_vring_req(&mem, &ctrlq, 0, &submit_bytes, 24, 1);

    // 2. Empty SUBMIT_3D with async fence still falls back to create_context_fence.
    let empty_submit = VirtioGpuCmdSubmit {
        hdr: VirtioGpuCtrlHdr {
            type_: VIRTIO_GPU_CMD_SUBMIT_3D,
            flags: VIRTIO_GPU_FLAG_FENCE | VIRTIO_GPU_FLAG_INFO_RING_IDX,
            fence_id: 8,
            ctx_id: 3,
            ring_idx: 2,
            padding: [0; 3],
        },
        size: 0,
        num_in_fences: 0,
    };
    enqueue_vring_req(&mem, &ctrlq, 1, as_pod_bytes(&empty_submit), 24, 2);
    dev.process_ctrlq(&mem, &mut ctrlq, None, &mut sink).unwrap();
    assert_eq!(used_idx(&mem, 0x7f00_0000_2000), 0);
    assert_eq!(dev.backend.submits_with_fence.len(), 1);
    assert_eq!(
        dev.backend.submits_with_fence[0].2,
        Some((VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, 2, 7))
    );
    assert_eq!(
        dev.backend.fences_created,
        vec![(3, VIRGL_RENDERER_FENCE_FLAG_MERGEABLE, 2, 8)]
    );
    assert_eq!(drain_signals(), 0);

    // 3. Batch containing a pre-retired fence + RESOURCE_FLUSH + trailing GET_DISPLAY_INFO
    // must signal used 3 times: once up front for retired fences, once immediately for FLUSH,
    // and once at batch end for GET_DISPLAY_INFO.
    dev.backend.retired.push(RetiredFence {
        ctx_id: 3,
        ring_idx: 2,
        fence_id: 8,
    });
    let flush_cmd = VirtioGpuResourceFlush {
        hdr: VirtioGpuCtrlHdr {
            type_: VIRTIO_GPU_CMD_RESOURCE_FLUSH,
            ..Default::default()
        },
        r: Default::default(),
        resource_id: 0,
        padding: 0,
    };
    let info_hdr = VirtioGpuCtrlHdr {
        type_: VIRTIO_GPU_CMD_GET_DISPLAY_INFO,
        ..Default::default()
    };
    enqueue_vring_req(&mem, &ctrlq, 2, as_pod_bytes(&flush_cmd), 24, 3);
    enqueue_vring_req(&mem, &ctrlq, 3, as_pod_bytes(&info_hdr), 24 + 16 * 24, 4);
    dev.process_ctrlq(&mem, &mut ctrlq, None, &mut sink).unwrap();
    assert_eq!(used_idx(&mem, 0x7f00_0000_2000), 4);
    assert_eq!(drain_signals(), 3);
}
