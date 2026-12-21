//! Standalone Apple Paravirtualized Graphics (`vvv-pvg`) daemon.
//!
//! Listens on `<session_dir>/pvg.sock` for `crosvm-vmapple` MMIO / RAM / IRQ attachment, spawns an
//! isolated per-boot Reims + `metal2vulkan` worker subprocess, and streams zero-copy exported
//! Vulkan `DMA_BUF_EXT` scanouts over `<session_dir>/scanout.sock` to `vvv-bridge`.
#[allow(dead_code)]
mod lease;
#[cfg(vvv_pvg)]
mod video;

use anyhow::{Context, Result, bail};
#[cfg(vvv_pvg)]
use std::os::unix::net::UnixStream;
use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
#[cfg(not(vvv_pvg))]
use vvv_bridge_proto as _;
use vvv_pvg_proto::bind_unix;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

const USAGE: &str = "usage: vvv-pvg [SESSION_DIR | --socket PATH] [--scanout-socket PATH] [--shm] [--persistent] [--vram-mib N] [--ready-fd FD]";

struct SocketCleanup(PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn setup_renderer_env() -> Result<()> {
    let exe = env::current_exe().context("resolving vvv-pvg executable")?;
    let base = exe.parent().unwrap_or_else(|| Path::new("."));
    let home = base.join("renderer-home");
    let cache = home.join(".cache");
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    // SAFETY: called once at single-threaded process startup before spawning threads or children.
    unsafe {
        env::set_var("HOME", &home);
        env::set_var("XDG_CACHE_HOME", &cache);
        env::set_var("REIMS_VGPU_WINDOW", "0");
        env::set_var("VVV_PVG_UHD_CACHE", "1");
        if env::var_os("VK_DRIVER_FILES").is_none()
            && Path::new("/usr/share/vulkan/icd.d/nvidia_icd.json").is_file()
        {
            env::set_var("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json");
        }
        if env::var_os("NODEVICE_SELECT").is_none()
            && env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
        {
            env::set_var("NODEVICE_SELECT", "1");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    // SAFETY: standard POSIX signal dispositions configured at process startup.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let mut args = env::args_os().skip(1).peekable();
    if args.peek().and_then(|s| s.to_str()) == Some("--worker") {
        let _ = args.next();
        return run_worker_cli(args);
    }

    // SAFETY: async-signal-safe atomic store handler installed before threads start.
    unsafe {
        let prev_int = libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
        if prev_int == libc::SIG_IGN {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
        }
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
    }

    let mut session_dir: Option<PathBuf> = None;
    let mut socket_override: Option<PathBuf> = None;
    let mut scanout_override: Option<PathBuf> = None;
    let mut shm = false;
    let mut persistent = false;
    let mut ready_fd: Option<OwnedFd> = None;

    while let Some(arg) = args.next() {
        if arg == "--shm" {
            shm = true;
        } else if arg == "--persistent" {
            persistent = true;
        } else if arg == "--vram-mib" {
            let val = args.next().context(USAGE)?;
            let _: u32 = val.to_str().context(USAGE)?.parse().context(USAGE)?;
        } else if arg == "--socket" {
            socket_override = Some(PathBuf::from(args.next().context(USAGE)?));
        } else if arg == "--scanout-socket" {
            scanout_override = Some(PathBuf::from(args.next().context(USAGE)?));
        } else if arg == "--ready-fd" {
            let raw_str = args.next().context(USAGE)?;
            let raw: RawFd = raw_str.to_str().context(USAGE)?.parse().context(USAGE)?;
            if raw < 3 || unsafe { libc::fcntl(raw, libc::F_GETFD) } < 0 {
                bail!("invalid --ready-fd {raw}");
            }
            unsafe {
                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            ready_fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        } else if session_dir.is_none() {
            session_dir = Some(PathBuf::from(arg));
        } else {
            bail!(USAGE);
        }
    }

    let (pvg_sock, scanout_sock) = match (session_dir, socket_override) {
        (Some(sdir), None) => {
            let abs = std::path::absolute(&sdir)?;
            let dir = if abs.as_os_str().len() > 70 {
                sdir
            } else {
                abs
            };
            let scan = scanout_override.unwrap_or_else(|| dir.join("scanout.sock"));
            (dir.join("pvg.sock"), Some(scan))
        }
        (None, Some(sock)) => (sock, scanout_override),
        _ => bail!(USAGE),
    };

    ensure_compiled_with_reims()?;
    setup_renderer_env()?;

    let listener =
        bind_unix(&pvg_sock).with_context(|| format!("binding {}", pvg_sock.display()))?;
    listener.set_nonblocking(true)?;
    let _cleanup = SocketCleanup(pvg_sock);

    if let Some(fd) = ready_fd {
        let mut file = File::from(fd);
        let _ = file.write_all(b"1\n");
    }

    let exe = env::current_exe().context("resolving current vvv-pvg executable")?;
    while !STOP.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if rc == 0 {
            continue;
        }
        let conn = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        conn.set_nonblocking(false)?;
        let raw_conn = conn.as_raw_fd();
        let mut cmd = Command::new(&exe);
        cmd.arg("--worker").arg(raw_conn.to_string());
        if shm {
            cmd.arg("--shm");
        }
        if let Some(scan) = &scanout_sock {
            cmd.arg("--scanout-socket").arg(scan);
        }
        // SAFETY: `pre_exec` runs between `fork` and `exec` using only async-signal-safe syscalls.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let flags = libc::fcntl(raw_conn, libc::F_GETFD);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::fcntl(raw_conn, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut worker = cmd.spawn().context("spawning vvv-pvg --worker")?;
        drop(conn);

        let status = loop {
            if STOP.load(Ordering::Acquire) {
                let _ = unsafe { libc::kill(worker.id() as libc::pid_t, libc::SIGTERM) };
                break worker.wait()?;
            }
            if let Some(st) = worker.try_wait()? {
                break st;
            }
            thread::sleep(Duration::from_millis(50));
        };

        if STOP.load(Ordering::Acquire) {
            break;
        }
        if !status.success() {
            bail!("vvv-pvg renderer worker exited abnormally ({status})");
        }
        if !persistent {
            break;
        }
    }
    Ok(())
}

#[cfg(not(vvv_pvg))]
fn ensure_compiled_with_reims() -> Result<()> {
    bail!("vvv-pvg must be built with tools/vmapple/build-pvg (--cfg vvv_pvg)");
}

#[cfg(vvv_pvg)]
fn ensure_compiled_with_reims() -> Result<()> {
    Ok(())
}

#[cfg(not(vvv_pvg))]
fn run_worker_cli(_args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    bail!("vvv-pvg must be built with tools/vmapple/build-pvg (--cfg vvv_pvg)");
}

#[cfg(vvv_pvg)]
fn run_worker_cli(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    let fd_os = args.next().context("missing --worker fd")?;
    let raw_fd: RawFd = fd_os
        .to_str()
        .context("invalid --worker fd")?
        .parse()
        .context("invalid --worker fd")?;
    unsafe {
        let flags = libc::fcntl(raw_fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(raw_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
    let stream = unsafe { UnixStream::from_raw_fd(raw_fd) };
    let mut shm = false;
    let mut scanout_sock: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--shm" {
            shm = true;
        } else if arg == "--scanout-socket" {
            scanout_sock = Some(PathBuf::from(
                args.next().context("missing --scanout-socket path")?,
            ));
        } else {
            bail!("unexpected --worker argument: {arg:?}");
        }
    }
    worker_impl::run_worker(stream, scanout_sock, shm)
}

#[cfg(vvv_pvg)]
mod worker_impl {
    use crate::lease;
    use anyhow::{Context, Result, ensure};
    use reims_vgpu::{
        Device, DeviceConfig, Display, DisplayConfig, DisplayMode, FrameTarget, HostCallbacks,
        IoSurfaceDevice, IoSurfaceDeviceConfig, MemoryFile, MemoryMap, PixelFormat, RaiseInterrupt,
    };
    use std::{
        env,
        fs::File,
        io::{self, PipeReader, PipeWriter, Read, Write},
        os::{
            fd::{AsFd, AsRawFd, OwnedFd},
            unix::net::{UnixListener, UnixStream},
        },
        path::{Path, PathBuf},
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use vvv_bridge_proto::{Dmabuf, protocol as wire};
    use vvv_pvg_proto::{MmioShm, recv_init, send_ready_ack, signal_eventfd};

    struct GuestRamMapping {
        ptr: *mut u8,
        len: usize,
    }

    impl Drop for GuestRamMapping {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.len > 0 {
                unsafe {
                    libc::munmap(self.ptr.cast(), self.len);
                }
            }
        }
    }

    pub struct PvgRuntime {
        _ram: GuestRamMapping,
        gpu: Device,
        surface: IoSurfaceDevice,
    }

    // Match vvv-gpu's one-packet protocol. The per-boot worker owns the
    // Vulkan device, and only queries the driver when a preview asks.
    fn serve_vram(gpu: Device) -> io::Result<()> {
        use rustix::net::{
            self, AddressFamily, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
        };
        use std::os::unix::fs::FileTypeExt;

        let path = Path::new("vram.sock");
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            std::fs::remove_file(path)?;
        }
        let listener = net::socket_with(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        net::bind(&listener, &SocketAddrUnix::new(path)?)?;
        net::listen(&listener, 8)?;
        thread::Builder::new()
            .name("pvg-vram".into())
            .spawn(move || {
                loop {
                    let client = match net::accept_with(&listener, SocketFlags::CLOEXEC) {
                        Ok(fd) => fd,
                        Err(rustix::io::Errno::INTR | rustix::io::Errno::CONNABORTED) => continue,
                        Err(err) => {
                            eprintln!("PVG memory stats stopped: {err}");
                            break;
                        }
                    };
                    // The driver's dynamic budget is shared. PVG has no session cap.
                    if let Some(used) = gpu.device_local_usage() {
                        let packet = format!("[{used},0]");
                        let _ = net::send(
                            client,
                            packet.as_bytes(),
                            SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
                        );
                    }
                }
            })?;
        Ok(())
    }

    fn eventfd_irq(fd: OwnedFd, label: &'static str) -> RaiseInterrupt {
        Arc::new(move |_| {
            if let Err(e) = signal_eventfd(fd.as_fd()) {
                eprintln!("PVG {label} interrupt signal failed: {e}");
            }
        })
    }

    enum Change {
        Mode(u16, u16),
        Present,
        Resize(u16, u16, u16),
        Local(bool),
        Disconnected,
    }

    impl PvgRuntime {
        fn new(
            ram_fd: OwnedFd,
            ram_gpa: u64,
            ram_size: u64,
            ram_shm_offset: u64,
            irq_iosurface_fd: OwnedFd,
            irq_gpu_fd: OwnedFd,
            dir: &Path,
            hz: u16,
            touchscreen: bool,
            bridge: Option<(PathBuf, bool)>,
        ) -> Result<Self> {
            ensure!(ram_size > 0, "empty guest RAM region");
            let mapped = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    ram_size as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    ram_fd.as_raw_fd(),
                    ram_shm_offset as libc::off_t,
                )
            };
            if mapped == libc::MAP_FAILED {
                return Err(io::Error::last_os_error()).context("mmap guest RAM in vvv-pvg");
            }
            let ram_guard = GuestRamMapping {
                ptr: mapped.cast::<u8>(),
                len: ram_size as usize,
            };

            let mut map = MemoryMap::new();
            // SAFETY: `ram_guard` outlives `gpu` and `surface` in `PvgRuntime` (field drop order
            // drops `surface` and `gpu` before `_ram`).
            unsafe {
                map.push_with_file(
                    ram_gpa,
                    ram_size,
                    ram_guard.ptr,
                    Some(MemoryFile {
                        fd: Arc::new(ram_fd),
                        offset: ram_shm_offset,
                    }),
                );
            }

            let gpu = Device::new(DeviceConfig {
                memory_map: Some(map.clone()),
                use_iosurface_mapper: true,
                process_isolation: true,
                callbacks: HostCallbacks {
                    raise_interrupt: Some(eventfd_irq(irq_gpu_fd, "gpu")),
                    ..Default::default()
                },
                ..Default::default()
            })?;
            let surface = IoSurfaceDevice::new(IoSurfaceDeviceConfig {
                memory_map: Some(map),
                raise_interrupt: Some(eventfd_irq(irq_iosurface_fd, "iosurface")),
            })?;

            let (tx, rx) = mpsc::channel();
            let mode_tx = tx.clone();
            let resize_tx = tx.clone();
            let local_tx = tx.clone();
            let mut config = DisplayConfig::new(0, 1);
            config.name = Some("vvv".into());
            if touchscreen {
                // Keep the single panel's identity when macOS reads a new mode list.
                config.set_display_uuid("8F040D72-362F-448A-9454-0B7E64C9EB46".into());
            }
            // macOS infers HiDPI from the fixed physical display size. Keep
            // a 1920-wide Retina client above its density threshold (~147 ppi).
            config.size_in_millimeters = (320., 220.);
            config.callbacks.mode_change = Some(Arc::new(move |w, h, _| {
                let _ = mode_tx.send(Change::Mode(w, h));
            }));
            config.callbacks.new_frame = Some(Arc::new(move || {
                let _ = tx.send(Change::Present);
            }));
            let front = Arc::new(Screen::default());
            let glyph = front.clone();
            config.callbacks.cursor_glyph = Some(Arc::new(move |g| {
                let mut bytes = g.rgba.to_vec();
                for pixel in bytes.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
                let mut state = glyph.latest.lock().unwrap();
                state.shape = Some(wire::encode_cursor_shm(
                    g.width,
                    g.height,
                    0,
                    0,
                    g.hot_spot.0.into(),
                    g.hot_spot.1.into(),
                    &bytes,
                ));
                state.version += 1;
                glyph.ready.notify_all();
            }));
            config.callbacks.cursor_move = Some(Arc::new(|| {}));
            let visibility = front.clone();
            config.callbacks.cursor_show = Some(Arc::new(move |show| {
                let mut state = visibility.latest.lock().unwrap();
                state.visible = Some(show != 0);
                state.version += 1;
                visibility.ready.notify_all();
            }));
            let display = gpu.new_display(config)?;
            let initial_hz = hz;
            let export_dmabuf = matches!(bridge, Some((_, false)));
            display.set_modes(&[DisplayMode::new(3840, 2160, initial_hz.into())]);
            let dev = gpu.clone_ref();
            let stats = File::create(dir.join("frames.log"))?;
            let listener = vvv_pvg_proto::bind_unix(&dir.join("display.sock"))?;
            if let Some((scanout_path, shm)) = bridge {
                let display = front.clone();
                thread::Builder::new()
                    .name("bridge-out".into())
                    .spawn(move || connect_bridge(scanout_path, display, shm, resize_tx))?;
            }
            let screen = front.clone();
            thread::Builder::new()
                .name("screen".into())
                .spawn(move || serve(listener, screen, local_tx))?;
            thread::Builder::new()
                .name("scanout".into())
                .stack_size(16 << 20)
                .spawn(move || {
                    if let Err(e) = render(
                        dev,
                        display,
                        rx,
                        front,
                        stats,
                        hz,
                        initial_hz,
                        export_dmabuf,
                    ) {
                        eprintln!("scanout error: {e:#}");
                        std::process::exit(1);
                    }
                })?;
            Ok(Self {
                _ram: ram_guard,
                gpu,
                surface,
            })
        }

        fn mmio_read(&self, address: u64, size: u8) -> u64 {
            let offset = address & 0xffff;
            let is_surface = address >= 0x3021_0000;
            if is_surface {
                let val = self.surface.mmio_read(offset);
                if size == 4 { val & 0xffff_ffff } else { val }
            } else if size == 4 {
                u64::from(self.gpu.mmio_read(offset))
            } else {
                let lo = u64::from(self.gpu.mmio_read(offset));
                let hi = u64::from(self.gpu.mmio_read(offset + 4));
                lo | (hi << 32)
            }
        }

        fn mmio_write(&self, address: u64, size: u8, value: u64) {
            let offset = address & 0xffff;
            let is_surface = address >= 0x3021_0000;
            if is_surface {
                let masked = if size == 4 {
                    value & 0xffff_ffff
                } else {
                    value
                };
                self.surface.mmio_write(offset, masked);
            } else if size == 4 {
                self.gpu.mmio_write(offset, value as u32);
            } else {
                self.gpu.mmio_write(offset, value as u32);
                self.gpu.mmio_write(offset + 4, (value >> 32) as u32);
            }
        }
    }

    pub fn run_worker(
        stream: UnixStream,
        scanout_sock: Option<PathBuf>,
        cli_shm: bool,
    ) -> Result<()> {
        let (init, fds) = recv_init(&stream).context("receiving PVG init handshake")?;
        let resolved_scanout = match scanout_sock {
            Some(s) => Some(std::path::absolute(s)?),
            None => Some(init.work_dir.join("scanout.sock"))
                .filter(|p| p.exists())
                .or_else(|| init.work_dir.parent().map(|p| p.join("scanout.sock"))),
        };
        env::set_current_dir(&init.work_dir)
            .with_context(|| format!("entering PVG boot dir {}", init.work_dir.display()))?;
        // Point Reims/metal2vulkan temporary files at the boot directory before Device::new.
        unsafe {
            env::set_var("TMPDIR", ".");
        }
        let bridge = if init.bridged {
            let abs_scan =
                resolved_scanout.context("missing scanout.sock path for bridged PVG session")?;
            let short_scan = if abs_scan.as_os_str().len() > 90 {
                if abs_scan.parent() == Some(init.work_dir.as_path()) {
                    PathBuf::from("scanout.sock")
                } else if abs_scan.parent() == init.work_dir.parent() {
                    PathBuf::from("../scanout.sock")
                } else {
                    abs_scan
                }
            } else {
                abs_scan
            };
            Some((short_scan, init.shm || cli_shm))
        } else {
            None
        };
        let mmio =
            Arc::new(MmioShm::map(fds.mmio_shm_fd.as_fd()).context("mapping PVG MMIO shm page")?);
        let runtime = PvgRuntime::new(
            fds.ram_fd,
            init.ram_gpa,
            init.ram_size,
            init.ram_shm_offset,
            fds.irq_iosurface_fd,
            fds.irq_gpu_fd,
            Path::new("."),
            init.refresh_hz,
            init.touchscreen,
            bridge,
        )?;
        if init.bridged
            && let Err(err) = serve_vram(runtime.gpu.clone_ref())
        {
            eprintln!("PVG memory stats unavailable: {err}");
        }
        if init.video {
            crate::video::spawn(stream.try_clone()?, runtime.surface.clone_ref())?;
        }
        send_ready_ack(&stream, init.video).context("sending PVG ready ack")?;

        let eof_mmio = mmio.clone();
        thread::Builder::new()
            .name("pvg-eof".into())
            .spawn(move || {
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: 0,
                    revents: 0,
                };
                loop {
                    pfd.revents = 0;
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, -1) };
                    if rc < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    eof_mmio.close();
                    return;
                }
            })?;

        mmio.serve(
            |address, size| runtime.mmio_read(address, size),
            |address, size, value| runtime.mmio_write(address, size, value),
        );
        // Exit immediately on clean guest disconnect so the kernel reclaims all Reims/Vulkan
        // threads and shared RAM mappings deterministically before the next guest boot.
        std::process::exit(0);
    }

    struct TargetSlot {
        id: u64,
        target: Arc<FrameTarget>,
    }

    #[derive(Clone)]
    struct Completed {
        slot_idx: usize,
        id: u64,
        target: Arc<FrameTarget>,
        width: u32,
        hz: u16,
        seq: u64,
        ns: i64,
    }

    #[derive(Default)]
    struct Screen {
        latest: Mutex<ScreenState>,
        ready: Condvar,
    }

    #[derive(Default)]
    struct ScreenState {
        frame: Option<Completed>,
        leases: [Option<PipeReader>; lease::SLOTS],
        version: u64,
        visible: Option<bool>,
        shape: Option<wire::OutMsg>,
        announced_hz: u16,
    }

    fn connect_bridge(path: PathBuf, front: Arc<Screen>, shm: bool, tx: mpsc::Sender<Change>) {
        loop {
            let Ok(stream) = UnixStream::connect(&path) else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            serve_stream(stream, &front, Some(shm), &tx);
            thread::sleep(Duration::from_millis(200));
        }
    }

    fn serve(listener: UnixListener, front: Arc<Screen>, tx: mpsc::Sender<Change>) {
        for stream in listener.incoming().flatten() {
            serve_stream(stream, &front, None, &tx);
        }
    }

    fn serve_stream(
        stream: UnixStream,
        front: &Screen,
        bridge: Option<bool>,
        tx: &mpsc::Sender<Change>,
    ) {
        let Ok(mut input) = stream.try_clone() else {
            return;
        };
        let closed = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                if bridge.is_some() {
                    let mut msg = [0; wire::HEADER_LEN + 16];
                    while input.read_exact(&mut msg).is_ok() {
                        let wire::DecodeFrame::Complete {
                            value:
                                wire::StreamerCommand::Resize {
                                    width,
                                    height,
                                    refresh_hz,
                                    ..
                                },
                            ..
                        } = wire::decode_streamer_command(&msg)
                        else {
                            break;
                        };
                        if tx
                            .send(Change::Resize(
                                width as u16,
                                height as u16,
                                refresh_hz as u16,
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                    let _ = tx.send(Change::Disconnected);
                } else {
                    let _ = tx.send(Change::Local(true));
                    let _ = input.read(&mut [0u8; 1]);
                    let _ = tx.send(Change::Local(false));
                }
                let _guard = front.latest.lock().unwrap();
                closed.store(true, Ordering::Relaxed);
                front.ready.notify_all();
            });
            if let Err(err) = send_frames(&stream, front, bridge, &closed)
                && bridge.is_some()
            {
                eprintln!("scanout disconnected: {err:#}");
            }
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
    }

    fn mapped_rows(target: &FrameTarget) -> &[u8] {
        let stride = target.width() as usize * 4;
        assert!(!target.mapped_pixels().is_null());
        // SAFETY: published only after frame.wait. The caller's Completed Arc keeps
        // the target out of the free pool for the entire read.
        unsafe {
            std::slice::from_raw_parts(target.mapped_pixels(), stride * target.height() as usize)
        }
    }

    fn send_frames(
        mut stream: &UnixStream,
        front: &Screen,
        bridge: Option<bool>,
        closed: &AtomicBool,
    ) -> Result<()> {
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut packed = Vec::new();
        let mut leases = vvv_bridge_proto::shm::LeasePool::default();
        let mut out_mode = (0u32, 0u32);
        let mut out_hz = 0u16;
        let mut imported: Vec<u64> = Vec::new();
        let (mut last, mut cursor) = (0u64, 0u64);
        if bridge.is_some() {
            let state = front.latest.lock().unwrap();
            let (w, h, hz) = state
                .frame
                .as_ref()
                .map_or((3840, 2160, state.announced_hz), |f| {
                    (f.width, f.target.height(), f.hz)
                });
            drop(state);
            wire::send_msg_blocking(
                stream.as_fd(),
                wire::encode_display_config(w, h, 192, hz.into()),
            )?;
            out_mode = (w, h);
            out_hz = hz;
        }
        loop {
            let mut wait_leases: Vec<PipeReader> = Vec::new();
            let (frame, writer, shape, hz_only) = {
                let mut state = front
                    .ready
                    .wait_while(front.latest.lock().unwrap(), |s| {
                        !closed.load(Ordering::Relaxed)
                            && s.frame.as_ref().is_none_or(|f| f.seq == last)
                            && (bridge.is_none()
                                || (s.version == cursor
                                    && (s.announced_hz == 0 || s.announced_hz == out_hz)))
                    })
                    .unwrap();
                if closed.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let hz_only = if bridge.is_some()
                    && state.announced_hz != 0
                    && state.announced_hz != out_hz
                {
                    Some(state.announced_hz)
                } else {
                    None
                };
                let shape = if bridge.is_some() && cursor != state.version {
                    cursor = state.version;
                    if state.visible == Some(false) {
                        Some(wire::encode_cursor_hide())
                    } else {
                        state.shape.as_ref().map(|msg| wire::OutMsg {
                            bytes: msg.bytes.clone(),
                            offset: 0,
                            fd: None,
                        })
                    }
                } else {
                    None
                };
                let mut candidate = state.frame.as_ref().filter(|f| f.seq != last).cloned();
                let writer: Option<PipeWriter> = if bridge == Some(false)
                    && let Some(f) = &candidate
                {
                    for slot_lease in &mut state.leases {
                        if slot_lease
                            .as_ref()
                            .is_some_and(|r| lease::released(r).unwrap_or(false))
                        {
                            *slot_lease = None;
                        }
                    }
                    let active = state.leases.iter().filter(|l| l.is_some()).count();
                    if state.leases[f.slot_idx].is_some() || active >= lease::BRIDGE_LEASES {
                        for slot_lease in state.leases.iter().flatten() {
                            if let Ok(dup) = slot_lease.try_clone() {
                                wait_leases.push(dup);
                            }
                        }
                        candidate = None;
                        None
                    } else {
                        let (reader, writer) = std::io::pipe()?;
                        state.leases[f.slot_idx] = Some(reader);
                        Some(writer)
                    }
                } else {
                    None
                };
                if let Some(f) = &candidate {
                    last = f.seq;
                }
                (candidate, writer, shape, hz_only)
            };
            if let Some(shape) = shape {
                wire::send_msg_blocking(stream.as_fd(), shape)?;
            }
            if let Some(hz) = hz_only
                && bridge.is_some()
                && frame.is_none()
                && out_mode != (0, 0)
            {
                wire::send_msg_blocking(
                    stream.as_fd(),
                    wire::encode_display_config(out_mode.0, out_mode.1, 192, hz.into()),
                )?;
                out_hz = hz;
            }
            if !wait_leases.is_empty() {
                lease::wait_any(&wait_leases, 20)?;
                continue;
            }
            let Some(frame) = frame else { continue };
            let target = &frame.target;
            let (w, h) = (frame.width, target.height());
            match bridge {
                Some(shm) => {
                    let send = |msg| wire::send_msg_blocking(stream.as_fd(), msg);
                    if out_mode != (w, h) {
                        for old_id in imported.drain(..) {
                            send(wire::encode_destroy_dmabuf(old_id))?;
                        }
                    }
                    if out_mode != (w, h) || out_hz != frame.hz {
                        send(wire::encode_display_config(w, h, 192, frame.hz.into()))?;
                        out_hz = frame.hz;
                        if out_mode != (w, h) {
                            eprintln!(
                                "bridge mode {w}x{h}, {}",
                                if shm { "SHM" } else { "Reims DMA-BUF" }
                            );
                            out_mode = (w, h);
                        }
                    }
                    if shm {
                        let Some(fd) = leases.publish_rows(
                            mapped_rows(target),
                            target.width() as usize * 4,
                            w as usize * 4,
                        )?
                        else {
                            // Retry the latest snapshot, including on a now idle desktop.
                            last = 0;
                            drop(frame);
                            std::thread::sleep(Duration::from_millis(4));
                            continue;
                        };
                        send(wire::leased_frame(0, w, h, frame.ns as u64, fd))?;
                    } else {
                        if !imported.contains(&frame.id) {
                            let fd = target
                                .dmabuf()
                                .context("missing Reims scanout DMA-BUF")?
                                .try_clone_to_owned()?;
                            let info = Dmabuf {
                                width: w,
                                height: h,
                                fourcc: u32::from_le_bytes(*b"XR24"),
                                stride: target.width() * 4,
                                offset: 0,
                                modifier: 0,
                                opaque_size: target.opaque_size(),
                            };
                            send(wire::encode_import_dmabuf_with_fd(frame.id, &info, fd))?;
                            imported.push(frame.id);
                        }
                        let mut present = wire::encode_present(0, frame.id, frame.ns as u64);
                        present.fd = writer.map(Into::into);
                        send(present)?;
                    }
                }
                None => {
                    if target.mapped_pixels().is_null() {
                        continue;
                    }
                    let data = mapped_rows(target);
                    let data = if w == target.width() {
                        data
                    } else {
                        packed.clear();
                        for row in data.chunks_exact(target.width() as usize * 4) {
                            packed.extend_from_slice(&row[..w as usize * 4]);
                        }
                        &packed[..]
                    };
                    writeln!(stream, "BGRA {w} {h} {} {}", frame.seq, frame.ns)?;
                    stream.write_all(data)?;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        dev: Device,
        display: Display,
        rx: mpsc::Receiver<Change>,
        front: Arc<Screen>,
        mut stats: File,
        local_hz: u16,
        initial_hz: u16,
        export_dmabuf: bool,
    ) -> Result<()> {
        let mut offered = (3840, 2160, initial_hz);
        let mut remote_hz = initial_hz;
        let mut local = false;
        let mut mode = (0u32, 0u32);
        let mut pool: Vec<TargetSlot> = Vec::new();
        let mut next_id = 0u64;
        let mut count = 0u64;
        let mut pending_present = false;
        loop {
            let mut present = pending_present;
            let mut requested = offered;
            let first = if pending_present {
                match rx.recv_timeout(Duration::from_millis(2)) {
                    Ok(ev) => Some(ev),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(ev) => Some(ev),
                    Err(_) => break,
                }
            };
            for event in first.into_iter().chain(rx.try_iter()) {
                match event {
                    Change::Mode(w, h) => {
                        eprintln!("PVG mode {w}x{h}");
                        mode = (w as u32, h as u32);
                        pool.clear();
                        let mut state = front.latest.lock().unwrap();
                        state.frame = None;
                        state.leases = std::array::from_fn(|_| None);
                    }
                    Change::Present => present = true,
                    Change::Resize(w, h, hz) => {
                        requested.0 = w;
                        requested.1 = h;
                        remote_hz = hz;
                    }
                    Change::Local(active) => {
                        if local != active {
                            local = active;
                            if export_dmabuf {
                                pool.clear();
                                let mut state = front.latest.lock().unwrap();
                                state.frame = None;
                                state.leases = std::array::from_fn(|_| None);
                            }
                        }
                    }
                    Change::Disconnected => remote_hz = local_hz,
                }
            }
            // Keep macOS on the session's max refresh grid (e.g. 120 Hz) so 4K compositing
            // and WebGL avoid the 60 -> 30 Hz half-rate cliff (half-rate of 120 Hz is 60 Hz),
            // while announcing `remote_hz` to vvv-bridge so streamers still pace at target_fps.
            requested.2 = local_hz.max(remote_hz);
            if requested != offered {
                offered = requested;
                let (w, h, hz) = offered;
                eprintln!("PVG requested {w}x{h} @ {hz} Hz");
                display.set_modes(&[DisplayMode::new(w, h, hz.into())]);
            }
            {
                let mut state = front.latest.lock().unwrap();
                if state.announced_hz != remote_hz {
                    state.announced_hz = remote_hz;
                    front.ready.notify_all();
                }
            }
            if !present || mode.0 == 0 || mode.1 == 0 {
                pending_present = false;
                continue;
            }
            let free_slot = {
                let mut state = front.latest.lock().unwrap();
                for slot_lease in &mut state.leases {
                    if slot_lease
                        .as_ref()
                        .is_some_and(|r| lease::released(r).unwrap_or(false))
                    {
                        *slot_lease = None;
                    }
                }
                (0..pool.len())
                    .find(|&i| Arc::strong_count(&pool[i].target) == 1 && state.leases[i].is_none())
            };
            let slot_idx = match free_slot {
                Some(i) => i,
                None if pool.len() < lease::SLOTS => {
                    let target = if export_dmabuf && !local {
                        let t =
                            dev.new_exported_frame_target(mode.0, mode.1, PixelFormat::Bgra8Unorm)?;
                        ensure!(
                            t.dmabuf().is_some() && t.opaque_size().is_some(),
                            "missing exported Reims OPAQUE_FD scanout"
                        );
                        t
                    } else {
                        let aligned_w = mode.0.next_multiple_of(64);
                        let t = dev.new_mapped_frame_target(
                            aligned_w,
                            mode.1,
                            PixelFormat::Bgra8Unorm,
                        )?;
                        ensure!(!t.mapped_pixels().is_null(), "unmapped BGRA target");
                        t
                    };
                    next_id += 1;
                    pool.push(TargetSlot {
                        id: next_id,
                        target: Arc::new(target),
                    });
                    pool.len() - 1
                }
                None => {
                    pending_present = true;
                    continue;
                }
            };
            pending_present = false;
            let slot = &pool[slot_idx];
            let viewport = reims_vgpu::Region {
                x: 0,
                y: 0,
                width: mode.0.into(),
                height: mode.1.into(),
            };
            let mut frame = match display.encode_frame(&slot.target, Some(viewport)) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("encode: {e}");
                    continue;
                }
            };
            frame.commit()?;
            frame.wait()?;
            drop(frame);
            count += 1;
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: now is a writable timespec.
            unsafe {
                libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
            }
            let ns = now.tv_sec * 1_000_000_000 + now.tv_nsec;
            front.latest.lock().unwrap().frame = Some(Completed {
                slot_idx,
                id: slot.id,
                target: slot.target.clone(),
                width: mode.0,
                hz: remote_hz,
                seq: count,
                ns,
            });
            front.ready.notify_all();
            writeln!(
                stats,
                "{ns} {count} {} {} {}",
                mode.0,
                mode.1,
                display.guest_present_count()
            )?;
        }
        Ok(())
    }
}
