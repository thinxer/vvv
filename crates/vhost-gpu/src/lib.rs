//! `vhost-user-gpu` device server behind a narrow `VenusBackend` boundary.

pub mod backend;
pub mod device;
pub mod edid;
pub mod protocol;

pub use backend::VenusBackend;
#[cfg(feature = "virgl")]
pub use backend::VirglVenusBackend;
pub use device::{DisplaySink, DmabufInfo, ScanoutMode, VhostDeviceAdapter, VirtioGpuDevice};
use protocol::NUM_QUEUES;
use rustix::event::{PollFd, PollFlags};
use std::io;
use std::path::PathBuf;
use vhost_core::vhost::{BackendReq, VhostServer, VhostState};

pub struct VhostGpuServer<B: VenusBackend> {
    server: VhostServer,
    device: VirtioGpuDevice<B>,
    guest_exited: bool,
    guest_disconnected: bool,
}

impl<B: VenusBackend> VhostGpuServer<B> {
    pub fn bind_with_backend(
        sock_path: PathBuf,
        backend: B,
        scanout_mode: ScanoutMode,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            server: VhostServer::bind(sock_path)?,
            device: VirtioGpuDevice::new(backend, scanout_mode),
            guest_exited: false,
            guest_disconnected: false,
        })
    }

    pub fn color_negotiated(&self) -> bool {
        self.device.color_negotiated
    }

    pub fn set_viewer_hdr(&mut self, enabled: bool) -> io::Result<()> {
        if self.color_negotiated() && self.device.viewer_hdr != Some(enabled) {
            self.device.viewer_hdr = Some(enabled);
            // Trigger the driver sysfs notification without a DRM hotplug.
            if let Some(req) = self.server.conn.as_ref().and_then(VhostState::backend_req) {
                req.config_change()?;
            }
        }
        Ok(())
    }

    pub fn display_config(&self) -> (u32, u32, u32, u32) {
        self.device.display_config()
    }

    pub fn pixel_bytes(&self) -> u64 {
        self.device.pixel_bytes
    }

    pub fn guest_exited(&self) -> bool {
        self.guest_exited
    }

    pub fn take_guest_disconnected(&mut self) -> bool {
        std::mem::replace(&mut self.guest_disconnected, false)
    }

    pub fn resize(&mut self, width: u32, height: u32, dpi: u32, refresh_rate: u32) -> io::Result<()> {
        let req = self.server.conn.as_ref().and_then(VhostState::backend_req);
        self.device.resize(width, height, dpi, refresh_rate, req)
    }

    pub fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.server.listener, PollFlags::IN));
        if let Some(conn) = &self.server.conn {
            out.push(PollFd::new(&conn.stream, PollFlags::IN));
            for q in &conn.queues {
                if let Some(kfd) = &q.kick_fd {
                    out.push(PollFd::new(kfd, PollFlags::IN));
                }
            }
        }
        if let Some(ffd) = self.device.backend.fence_fd() {
            out.push(PollFd::new(ffd, PollFlags::IN));
        }
    }

    pub fn poll_once(&mut self, sink: &mut impl DisplaySink) -> io::Result<()> {
        let had_no_conn = self.server.conn.is_none();
        let mut replaced_old = false;
        let device = &mut self.device;
        self.server.accept_latest(NUM_QUEUES, |old| {
            if let Some(mut old) = old {
                replaced_old = true;
                device.reset_device(old.backend_req(), sink);
                for q in &mut old.queues {
                    q.reset();
                }
            }
            Ok(())
        })?;
        if replaced_old {
            self.guest_disconnected = true;
        }
        if (had_no_conn || replaced_old) && self.server.conn.is_some() {
            self.guest_exited = false;
        }

        if let Some(conn) = &mut self.server.conn {
            let alive = {
                let mut adapter = VhostDeviceAdapter {
                    dev: &mut self.device,
                    sink,
                };
                match conn.handle_readable(&mut adapter) {
                    Ok(alive) => alive,
                    Err(err) => {
                        eprintln!("vhost-gpu: vhost-user connection error: {err}");
                        false
                    }
                }
            };
            if !alive {
                self.device.reset_device(conn.backend_req(), sink);
                self.server.conn = None;
                self.guest_exited = true;
                self.guest_disconnected = true;
                return Ok(());
            }

            self.device.set_acked_features(conn.acked_features);
            for q in &conn.queues {
                q.drain_kick();
            }
            let (ctrl_slice, cursor_slice) = conn.queues.split_at_mut(1);
            self.device.process_ctrlq(
                &conn.mem,
                &mut ctrl_slice[0],
                conn.backend_req.as_ref().map(|c| c as &dyn BackendReq),
                sink,
            )?;
            self.device
                .process_cursorq(&conn.mem, &mut cursor_slice[0], sink)?;
        }

        if let Some(conn) = &mut self.server.conn {
            if self.device.retire_fences(&conn.mem, &mut conn.queues[0]) {
                conn.queues[0].signal_used(&conn.mem);
            }
        } else {
            let _ = self.device.backend.take_retired_fences();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BlobFdType, CreateBlobArgs, RetiredFence};
    use std::io::{Read, Write};
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use vhost_core::{as_pod_bytes, read_pod, vhost::VhostUserMsgHeader};

    struct DummyBackend {
        resets: usize,
    }

    impl VenusBackend for DummyBackend {
        fn fence_fd(&self) -> Option<&OwnedFd> {
            None
        }
        fn take_retired_fences(&mut self) -> Vec<RetiredFence> {
            Vec::new()
        }
        fn get_capset_info(&self, _capset_id: u32) -> (u32, u32) {
            (0, 64)
        }
        fn fill_caps(&self, _capset_id: u32, _version: u32, out: &mut [u8]) {
            out.fill(0);
        }
        fn ctx_create(&mut self, _ctx_id: u32, _ctx_flags: u32, _name: &[u8]) -> Result<(), i32> {
            Ok(())
        }
        fn ctx_destroy(&mut self, _ctx_id: u32) {}
        fn ctx_attach_resource(&mut self, _ctx_id: u32, _res_id: u32) {}
        fn ctx_detach_resource(&mut self, _ctx_id: u32, _res_id: u32) {}
        fn submit_cmd(&mut self, _ctx_id: u32, _cmd_words: &[u32], _in_fences: &[u64]) -> Result<(), i32> {
            Ok(())
        }
        fn create_blob(&mut self, _args: &CreateBlobArgs) -> Result<(), i32> {
            Err(-libc::EINVAL)
        }
        fn resource_unref(&mut self, _res_id: u32) {}
        fn attach_backing(&mut self, _res_id: u32, _iovecs: *const libc::iovec, _num_iovs: u32) -> Result<(), i32> {
            Ok(())
        }
        fn detach_backing(&mut self, _res_id: u32) {}
        fn transfer_write(
            &mut self,
            _ctx_id: u32,
            _res_id: u32,
            _box_: &crate::backend::VirglBox,
            _level: u32,
            _stride: u32,
            _layer_stride: u32,
            _offset: u64,
        ) -> Result<(), i32> {
            Ok(())
        }
        fn transfer_read(
            &mut self,
            _ctx_id: u32,
            _res_id: u32,
            _box_: &crate::backend::VirglBox,
            _level: u32,
            _stride: u32,
            _layer_stride: u32,
            _offset: u64,
        ) -> Result<(), i32> {
            Ok(())
        }
        fn export_blob(&mut self, _res_id: u32) -> Result<(BlobFdType, OwnedFd), i32> {
            Err(-libc::EINVAL)
        }
        fn get_map_info(&self, _res_id: u32) -> Result<u32, i32> {
            Err(-libc::EINVAL)
        }
        fn create_context_fence(&mut self, _ctx_id: u32, _flags: u32, _ring_idx: u32, _fence_id: u64) -> Result<(), i32> {
            Ok(())
        }
        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    #[derive(Default)]
    struct DummySink;

    impl DisplaySink for DummySink {
        fn frame_shm(&mut self, _display: u32, _width: u32, _height: u32, _pixels: Vec<u8>) {}
        fn cursor_shm(&mut self, _w: u32, _h: u32, _p: &[u8], _x: i32, _y: i32, _hx: u32, _hy: u32) {}
        fn import_dmabuf(&mut self, _id: u64, _dmabuf: &DmabufInfo, _fd: BorrowedFd<'_>) -> io::Result<()> {
            Ok(())
        }
        fn frame_dmabuf(&mut self, _display: u32, _id: u64) -> io::Result<()> {
            Ok(())
        }
        fn cursor_dmabuf(&mut self, _id: u64, _x: i32, _y: i32, _hx: u32, _hy: u32) -> io::Result<()> {
            Ok(())
        }
        fn destroy_dmabuf(&mut self, _id: u64) {}
        fn scanout_removed(&mut self, _display: u32) {}
    }

    fn query_features(
        client: &mut UnixStream,
        server: &mut VhostGpuServer<DummyBackend>,
        sink: &mut DummySink,
    ) -> u64 {
        let req = VhostUserMsgHeader {
            request: 1, // FE_GET_FEATURES
            flags: 0x1,
            size: 0,
        };
        client.write_all(as_pod_bytes(&req)).unwrap();
        server.poll_once(sink).unwrap();
        let mut rep_hdr_bytes = [0u8; std::mem::size_of::<VhostUserMsgHeader>()];
        client.read_exact(&mut rep_hdr_bytes).unwrap();
        let rep_hdr: VhostUserMsgHeader = read_pod(&rep_hdr_bytes).unwrap();
        assert_eq!(rep_hdr.request, 1);
        assert_eq!(rep_hdr.size, 8);
        let mut val_bytes = [0u8; 8];
        client.read_exact(&mut val_bytes).unwrap();
        u64::from_ne_bytes(val_bytes)
    }

    fn ack_features(
        client: &mut UnixStream,
        server: &mut VhostGpuServer<DummyBackend>,
        sink: &mut DummySink,
        features: u64,
    ) {
        let req = VhostUserMsgHeader {
            request: 2, // FE_SET_FEATURES
            flags: 0x1,
            size: 8,
        };
        client.write_all(as_pod_bytes(&req)).unwrap();
        client.write_all(&features.to_ne_bytes()).unwrap();
        server.poll_once(sink).unwrap();
    }

    #[test]
    fn guest_disconnect_and_reconnect_resets_device_and_preserves_display_config() {
        let sock_path = std::env::temp_dir().join(format!("vvv-gpu-reconnect-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let mut server = VhostGpuServer::bind_with_backend(
            sock_path.clone(),
            DummyBackend { resets: 0 },
            ScanoutMode::DmaBuf,
        )
        .unwrap();
        let mut sink = DummySink;

        let mut client1 = UnixStream::connect(&sock_path).unwrap();
        server.poll_once(&mut sink).unwrap();
        assert!(!server.guest_exited());
        assert!(!server.take_guest_disconnected());
        let feats1 = query_features(&mut client1, &mut server, &mut sink);
        let color = 1 << protocol::VVV_GPU_F_COLOR_SCANOUT;
        assert_ne!(feats1 & color, 0);
        assert!(!server.color_negotiated());
        ack_features(&mut client1, &mut server, &mut sink, feats1);
        assert!(server.color_negotiated());
        assert_eq!(server.device.viewer_hdr, None);
        server.set_viewer_hdr(true).unwrap();
        assert_eq!(server.device.viewer_hdr, Some(true));

        server.resize(1920, 1080, 192, 120).unwrap();
        assert_eq!(server.display_config(), (1920, 1080, 192, 120));

        drop(client1);
        server.poll_once(&mut sink).unwrap();
        assert!(server.guest_exited());
        assert!(server.take_guest_disconnected());
        assert!(!server.take_guest_disconnected());
        assert_eq!(server.device.backend.resets, 1);
        assert_eq!(server.display_config(), (1920, 1080, 192, 120));

        let mut client2 = UnixStream::connect(&sock_path).unwrap();
        server.poll_once(&mut sink).unwrap();
        assert!(!server.guest_exited());
        assert!(!server.take_guest_disconnected());
        let feats2 = query_features(&mut client2, &mut server, &mut sink);
        assert_eq!(feats2, feats1);
        // An unpatched driver can reuse the daemon without inheriting HDR.
        ack_features(&mut client2, &mut server, &mut sink, feats2 & !color);
        assert!(!server.color_negotiated());
        server.set_viewer_hdr(true).unwrap();
        assert_eq!(server.device.viewer_hdr, None);

        // Replacing an active connection resets the device and flags guest_disconnected.
        let mut client3 = UnixStream::connect(&sock_path).unwrap();
        server.poll_once(&mut sink).unwrap();
        assert!(!server.guest_exited());
        assert!(server.take_guest_disconnected());
        assert_eq!(server.device.backend.resets, 2);
        let feats3 = query_features(&mut client3, &mut server, &mut sink);
        assert_eq!(feats3, feats1);
    }
}
