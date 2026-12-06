//! `vhost-user-gpu` device server behind a narrow `VenusBackend` boundary.

pub mod backend;
pub mod device;
pub mod edid;
pub mod protocol;

pub use backend::VenusBackend;
#[cfg(feature = "virgl")]
pub use backend::VirglVenusBackend;
pub use device::{DisplaySink, DmabufInfo, VirtioGpuDevice, VhostDeviceAdapter};
use protocol::NUM_QUEUES;
use rustix::event::{PollFd, PollFlags};
use std::io;
use std::path::PathBuf;
use vhost_core::vhost::{BackendReq, VhostServer, VhostState};

pub struct VhostGpuServer<B: VenusBackend> {
    server: VhostServer,
    device: VirtioGpuDevice<B>,
    guest_exited: bool,
}

impl<B: VenusBackend> VhostGpuServer<B> {
    pub fn bind_with_backend(
        sock_path: PathBuf,
        backend: B,
        shm_fallback: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            server: VhostServer::bind(sock_path)?,
            device: VirtioGpuDevice::new(backend, shm_fallback),
            guest_exited: false,
        })
    }

    pub fn display_config(&self) -> (u32, u32, u32, u32) {
        self.device.display_config()
    }

    pub fn guest_exited(&self) -> bool {
        self.guest_exited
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
        let device = &mut self.device;
        self.server.accept_latest(NUM_QUEUES, |old| {
            if let Some(mut old) = old {
                device.reset_device(old.backend_req(), sink);
                for q in &mut old.queues {
                    q.reset();
                }
            }
            Ok(())
        })?;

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
                return Ok(());
            }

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
            if self.device.retire_fences(&mut conn.queues[0]) {
                conn.queues[0].signal_used();
            }
        } else {
            let _ = self.device.backend.take_retired_fences();
        }
        Ok(())
    }
}
