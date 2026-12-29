//! Exercise the supervisor boundary with no macOS image or KVM.
use std::{
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::{
            fs::{DirBuilderExt, FileExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Child, Command},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use vvv_pvg_proto::{self as wire, MmioShm, PVG_MMIO_BASE, PvgInit};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Daemon {
    child: Child,
    dir: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Daemon {
    fn start(name: &str) -> io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("pvg-{}-{name}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let (mut rx, tx) = UnixStream::pair()?;
        rx.set_read_timeout(Some(TIMEOUT))?;
        let fd = tx.as_raw_fd();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vvv-pvg"));
        cmd.current_dir(&dir)
            .env("VVV_C1_CACHE", dir.join("cache"))
            .args([".", "--persistent", "--ready-fd"])
            .arg(fd.to_string());
        // SAFETY: only fcntl runs between fork and exec. tx stays open until spawn returns.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let daemon = Self {
            child: cmd.spawn()?,
            dir,
        };
        drop(tx);
        let mut ready = Vec::new();
        rx.read_to_end(&mut ready)?;
        assert_eq!(ready, b"1\n");
        Ok(daemon)
    }

    fn connect(&self, name: &str) -> io::Result<UnixStream> {
        // A linked worktree can put TMPDIR beyond the Unix socket path limit.
        // Keep the directory open for the lookup without changing the test's cwd.
        let dir = File::open(&self.dir)?;
        UnixStream::connect(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
    }

    fn stop(mut self) -> io::Result<()> {
        // SAFETY: the child belongs to this test and has not been reaped.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as _, libc::SIGTERM) },
            0
        );
        let start = Instant::now();
        while self.child.try_wait()?.is_none() {
            assert!(start.elapsed() < TIMEOUT, "daemon did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(self.child.wait()?.success());
        assert!(!self.dir.join("pvg.sock").exists());
        assert!(!self.dir.join("gmem.sock").exists());
        Ok(())
    }
}

#[test]
fn signals_readiness_and_stops_while_idle() -> io::Result<()> {
    let daemon = Daemon::start("idle")?;
    assert!(daemon.dir.join("pvg.sock").exists());
    assert!(daemon.dir.join("cache/driver").is_dir());
    daemon.stop()
}

#[test]
#[ignore = "requires Vulkan host pointer import"]
fn consecutive_boots_have_fresh_devices_and_capture_sockets() -> io::Result<()> {
    let daemon = Daemon::start("boots")?;
    // As in the VMM, workers map the control window on connection and
    // require the file to retain its size for the life of the mapping.
    // SAFETY: a terminated name and a fresh, owned fd on success.
    let fd = unsafe {
        libc::memfd_create(
            c"pvg-test".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ram = unsafe { File::from_raw_fd(fd) };
    ram.set_len(1 << 20)?;
    // SAFETY: ram owns the fd. F_ADD_SEALS takes an integer mask.
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut connected = None;
    for (bridged, touchscreen, video, stop_live) in [
        (true, true, true, false),
        (false, false, false, false),
        (true, false, true, true),
    ] {
        let stream = daemon.connect("pvg.sock")?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let (mmio, fd) = MmioShm::create()?;
        let init = PvgInit {
            ram_gpa: 1 << 32,
            ram_size: ram.metadata()?.len(),
            ram_shm_offset: 0,
            refresh_hz: 60,
            bridged,
            video,
            touchscreen,
            gb10_split: false,
            work_dir: ".".into(),
        };
        let gpu_irq = wire::create_eventfd()?;
        let accepted = wire::send_init(
            &stream,
            &init,
            ram.as_fd(),
            wire::create_eventfd()?.as_fd(),
            gpu_irq.as_fd(),
            fd.as_fd(),
        )?;
        // Vulkan hosts without CUDA can still run the graphics checks.
        if accepted {
            assert!(video);
            for _ in 0..2 {
                let channels = wire::video::VideoChannels::activate(&stream)?;
                channels.requests.set_read_timeout(Some(TIMEOUT))?;
                assert_ne!(channels.request(b"malformed")?, 0);
                channels.shutdown();
            }
        }
        assert_eq!(daemon.dir.join("gmem.sock").exists(), init.bridged);
        let _capture = daemon.connect("display.sock")?;
        // Bound a stalled MMIO read even if the worker exits before replying.
        thread::scope(|scope| -> io::Result<()> {
            let (done, wait) = mpsc::channel::<()>();
            let ring = &mmio;
            scope.spawn(move || {
                if wait.recv_timeout(TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout) {
                    ring.close();
                }
            });
            let reg = PVG_MMIO_BASE + 0x1034;
            let mut value = [0; 4];
            mmio.mmio_read(reg, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 0);
            mmio.mmio_write(reg, &42u32.to_le_bytes())?;
            mmio.mmio_read(reg, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 42);
            // Connect display 0 through the root FIFO. Reuse the display
            // page on boot two to catch stale touchscreen identity.
            let page = 16 * 1024u32;
            let root = (init.ram_gpa / u64::from(page)) as u32;
            let connect: Vec<_> = [1, 20, 256, 0, root + 1]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            ram.write_all_at(&connect, 128)?;
            for (offset, word) in [
                (0x101c, root + 2),
                (0x1030, root),
                (0x1010, 128),
                (0x1004, page),
                (0x1000, 1),
                (0x1008, 20),
            ] {
                mmio.mmio_write(PVG_MMIO_BASE + offset, &word.to_le_bytes())?;
            }
            mmio.mmio_read(PVG_MMIO_BASE + 0x100c, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 20);
            ram.read_exact_at(&mut value, 0)?;
            assert_eq!(u32::from_le_bytes(value), 256);
            // Simulate KVM consuming the edge without a guest read of the
            // stamp mask. No new MMIO or GPU work should be needed to retry.
            assert!(wire::drain_eventfd(gpu_irq.as_fd())?);
            mmio.mmio_read(PVG_MMIO_BASE + 0x1014, &mut value)?;
            // A retry must not republish a stamp over a reused slot.
            ram.write_all_at(&512u32.to_le_bytes(), 0)?;
            let mut irq = libc::pollfd {
                fd: gpu_irq.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: irq is a single initialized descriptor owned by this boot.
            assert_eq!(unsafe { libc::poll(&mut irq, 1, 1500) }, 1);
            assert!(wire::drain_eventfd(gpu_irq.as_fd())?);
            ram.read_exact_at(&mut value, 0)?;
            assert_eq!(u32::from_le_bytes(value), 512);
            mmio.mmio_read(PVG_MMIO_BASE + 0x1018, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 1);
            mmio.mmio_read(PVG_MMIO_BASE + 0x1018, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 0);
            wire::drain_eventfd(gpu_irq.as_fd())?;
            // SAFETY: the descriptor stays live across the poll.
            assert_eq!(unsafe { libc::poll(&mut irq, 1, 200) }, 0);
            // Another command rearms the edge. Tear down the root before
            // acknowledging it and verify that the old mask is gone.
            let noop: Vec<_> = [0, 12, 768]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            ram.write_all_at(&noop, 148)?;
            mmio.mmio_write(PVG_MMIO_BASE + 0x1008, &32u32.to_le_bytes())?;
            assert!(wire::drain_eventfd(gpu_irq.as_fd())?);
            // Two root commands in one doorbell. The newly created last
            // child must run in the first sweep, after the create stamp and
            // before the next root command removes it.
            let node = 2 * u64::from(page) + 0x400 + 30 * 20;
            let write_words = |offset, words: &[u32]| {
                let bytes: Vec<_> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
                ram.write_all_at(&bytes, offset)
            };
            write_words(31 * 4, &[0])?;
            write_words(node, &[20, 0, 0, 31, root + 3])?;
            write_words(3 * u64::from(page), &[root + 4, 0])?;
            write_words(4 * u64::from(page), &[1 << 16, 20, 1280, 0, 1024])?;
            write_words(160, &[48, 16, 1024, 31, 49, 16, 1536, 31])?;
            mmio.mmio_write(PVG_MMIO_BASE + 0x1008, &64u32.to_le_bytes())?;
            mmio.mmio_read(PVG_MMIO_BASE + 0x100c, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 64);
            ram.read_exact_at(&mut value, 31 * 4)?;
            assert_eq!(u32::from_le_bytes(value), 1280);
            ram.read_exact_at(&mut value, node + 12)?;
            assert_eq!(u32::from_le_bytes(value), 31);
            mmio.mmio_write(PVG_MMIO_BASE + 0x101c, &0u32.to_le_bytes())?;
            mmio.mmio_read(PVG_MMIO_BASE + 0x1018, &mut value)?;
            assert_eq!(u32::from_le_bytes(value), 0);
            let mut uuid = [0; 39];
            ram.read_exact_at(&mut uuid, u64::from(page) + 0xa74)?;
            if touchscreen {
                assert_eq!(&uuid[..36], wire::TOUCH_DISPLAY_UUID.as_bytes());
                assert_eq!(&uuid[36..], &[0; 3]);
            } else {
                assert_eq!(uuid, [0; 39]);
            }
            drop(done);
            Ok(())
        })?;
        // Normal disconnects quiesce on EOF. The last worker must also
        // release gmem.sock if the supervisor stops before the guest.
        if stop_live {
            connected = Some(stream);
        }
    }
    daemon.stop()?;
    drop(connected);
    Ok(())
}
