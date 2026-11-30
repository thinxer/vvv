//! `vhost-user-gpu` device server behind a narrow `VenusBackend` boundary.

pub mod backend;
pub mod device;
pub mod edid;
pub mod protocol;
pub mod vhost;
pub mod vring;

pub use backend::{VenusBackend, VirglVenusBackend};
pub use device::{DisplaySink, DmabufInfo, VirtioGpuDevice, VhostDeviceAdapter};
use rustix::event::{PollFd, PollFlags};
use std::fs;
use std::io;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use vhost::VhostState;

pub struct VhostGpuServer<B: VenusBackend = VirglVenusBackend> {
    sock_path: PathBuf,
    listener: UnixListener,
    conn: Option<VhostState>,
    device: VirtioGpuDevice<B>,
    guest_exited: bool,
}

impl VhostGpuServer<VirglVenusBackend> {
    pub fn bind(sock_path: PathBuf, shm_fallback: bool) -> Result<Self, Box<dyn std::error::Error>> {
        Self::bind_with_backend(sock_path, VirglVenusBackend::new()?, shm_fallback)
    }
}

impl<B: VenusBackend> VhostGpuServer<B> {
    pub fn bind_with_backend(
        sock_path: PathBuf,
        backend: B,
        shm_fallback: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            sock_path,
            listener,
            conn: None,
            device: VirtioGpuDevice::new(backend, shm_fallback),
            guest_exited: false,
        })
    }

    pub fn display_config(&self) -> (u32, u32, u32) {
        self.device.display_config()
    }

    pub fn guest_exited(&self) -> bool {
        self.guest_exited
    }

    pub fn resize(&mut self, width: u32, height: u32, dpi: u32) -> io::Result<()> {
        let req = self.conn.as_ref().and_then(|c| c.backend_req.as_ref());
        self.device.resize(width, height, dpi, req)
    }

    pub fn push_poll_fds<'a>(&'a self, out: &mut Vec<PollFd<'a>>) {
        out.push(PollFd::new(&self.listener, PollFlags::IN));
        if let Some(conn) = &self.conn {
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
        // 1. Accept incoming vhost-user connection if not yet connected.
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(mut old) = self.conn.take() {
                        self.device
                            .reset_device(old.backend_req.as_ref(), sink);
                        for q in &mut old.queues {
                            q.reset();
                        }
                    }
                    self.conn = Some(VhostState::new(stream)?);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        // 2. Service vhost-user protocol requests.
        if let Some(conn) = &mut self.conn {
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
                self.device
                    .reset_device(conn.backend_req.as_ref(), sink);
                self.conn = None;
                self.guest_exited = true;
                return Ok(());
            }

            // 3. Drain kick eventfds and process ctrlq (0) + cursorq (1).
            for q in &conn.queues {
                q.drain_kick();
            }
            let (ctrl_slice, cursor_slice) = conn.queues.split_at_mut(1);
            self.device.process_ctrlq(
                &conn.mem,
                &mut ctrl_slice[0],
                conn.backend_req.as_ref(),
                sink,
            )?;
            self.device
                .process_cursorq(&conn.mem, &mut cursor_slice[0], sink)?;
        }

        // 4. Retire any fences completed asynchronously by Venus sync thread.
        if let Some(conn) = &mut self.conn {
            if self.device.retire_fences(&mut conn.queues[0]) {
                conn.queues[0].signal_used();
            }
        } else {
            let _ = self.device.backend.take_retired_fences();
        }
        Ok(())
    }
}

impl<B: VenusBackend> Drop for VhostGpuServer<B> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}
