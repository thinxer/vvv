//! Count storage owned by this worker, excluding imported guest RAM.
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};
use vvv_bridge_proto::gmem::{Backend, Listener, Snapshot};

static SCANOUT: AtomicU64 = AtomicU64::new(0);

/// Attach this to the owner of a CPU buffer or worker-created memory
/// mapping outside the Vulkan allocator. Borrowed views charge zero.
#[derive(Default)]
pub struct Charge(u64);

impl Charge {
    pub fn new(bytes: usize) -> Self {
        let mut charge = Self::default();
        charge.resize(bytes);
        charge
    }

    pub fn resize(&mut self, bytes: usize) {
        let bytes = bytes as u64;
        if bytes != self.0 {
            SCANOUT.fetch_add(bytes.wrapping_sub(self.0), Ordering::Relaxed);
            self.0 = bytes;
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.resize(0);
    }
}

pub struct Reporter {
    stop: UnixStream,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for Reporter {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn serve(dir: &Path) -> Option<Reporter> {
    match start(dir, metal2vulkan_runtime::renderer_bytes::snapshot) {
        Ok(reporter) => Some(reporter),
        Err(err) => {
            eprintln!("PVG graphics memory stats unavailable: {err}");
            None
        }
    }
}

fn start(
    dir: &Path,
    runtime_bytes: impl Fn() -> Option<u64> + Send + 'static,
) -> io::Result<Reporter> {
    let listener = Listener::bind(dir)?;
    let (stop, rx) = UnixStream::pair()?;
    let worker = thread::Builder::new()
        .name("pvg-gmem".into())
        .spawn(move || {
            let mut fds = [
                PollFd::new(&rx, PollFlags::IN),
                PollFd::new(&listener.fd, PollFlags::IN),
            ];
            loop {
                match poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(_)
                        if fds[0].revents().is_empty()
                            && fds[1].revents().contains(PollFlags::IN) => {}
                    _ => break,
                }
                listener.reply(Snapshot {
                    backend: Backend::C1,
                    vram: None,
                    host_gpu: runtime_bytes()
                        .and_then(|n| n.checked_add(SCANOUT.load(Ordering::Relaxed))),
                });
            }
        })?;
    Ok(Reporter {
        stop,
        worker: Some(worker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::net::{self, AddressFamily, RecvFlags, SocketAddrUnix, SocketType};
    use vvv_bridge_proto::gmem::SOCKET;

    #[test]
    fn reporter_follows_retained_storage_across_worker_restarts() -> io::Result<()> {
        let _guard = crate::gpu::TEST_DEVICE.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("pvg-gmem-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join(SOCKET);
        let read = || -> io::Result<Snapshot> {
            let client = net::socket(AddressFamily::UNIX, SocketType::SEQPACKET, None)?;
            net::connect(&client, &SocketAddrUnix::new(&path)?)?;
            let mut fds = [PollFd::new(&client, PollFlags::IN)];
            let timeout = rustix::event::Timespec {
                tv_sec: 2,
                tv_nsec: 0,
            };
            assert_eq!(poll(&mut fds, Some(&timeout))?, 1);
            let mut buf = [0; 33];
            let (_, len) = net::recv(&client, &mut buf[..], RecvFlags::empty())?;
            Ok(Snapshot::decode(&buf[..len]).unwrap())
        };
        let worker = start(&dir, || Some(1024))?;
        assert_eq!(read()?.host_gpu, Some(1024));
        let mut storage = Charge::new(4096);
        assert_eq!(read()?.host_gpu, Some(5120));
        storage.resize(2048);
        let retained = std::sync::Arc::new(storage);
        let lease = retained.clone();
        drop(retained);
        assert_eq!(read()?.host_gpu, Some(3072));
        drop(lease);
        assert_eq!(read()?.host_gpu, Some(1024));
        drop(worker);
        assert!(!path.exists());
        let second = start(&dir, || None)?;
        assert_eq!(
            read()?,
            Snapshot {
                backend: Backend::C1,
                vram: None,
                host_gpu: None
            }
        );
        drop(second);
        std::fs::remove_dir(dir)
    }
}
