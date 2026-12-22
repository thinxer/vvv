//! Run one isolated renderer process per VMM connection.
use anyhow::{Context, Result, bail};
use std::os::unix::net::UnixStream;
use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};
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

fn worker_command(exe: &Path) -> Result<Command> {
    let base = exe.parent().unwrap_or_else(|| Path::new("."));
    let home = base.join("renderer-home");
    let cache = home.join(".cache");
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let mut cmd = Command::new(exe);
    cmd.env("HOME", &home).env("XDG_CACHE_HOME", &cache);
    if env::var_os("VK_DRIVER_FILES").is_none()
        && Path::new("/usr/share/vulkan/icd.d/nvidia_icd.json").is_file()
    {
        cmd.env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json");
    }
    if env::var_os("NODEVICE_SELECT").is_none() && env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
    {
        cmd.env("NODEVICE_SELECT", "1");
    }
    cmd.env("TMPDIR", &home);
    // A new binary directory otherwise starts with an empty driver
    // cache, even when the runtime can reuse its Vulkan cache.
    if let Some(cache) = std::env::var_os("VVV_C1_CACHE").filter(|p| !p.is_empty()) {
        let driver = std::path::PathBuf::from(cache).join("driver");
        match std::fs::create_dir_all(&driver) {
            Ok(()) => {
                cmd.env("XDG_CACHE_HOME", driver);
            }
            Err(e) => eprintln!("C1 driver cache {} unavailable: {e}", driver.display()),
        }
    } else {
        cmd.env("VVV_C1_CACHE", home.join("pipelines"));
    }

    Ok(cmd)
}

/// Run the supervisor CLI. Only the worker receives the connected VMM socket.
pub fn run() -> Result<()> {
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
    let mut persistent = false;
    let mut ready_fd: Option<OwnedFd> = None;

    while let Some(arg) = args.next() {
        if arg == "--shm" {
            // The launcher shares this flag with Linux. C1 always uses leases.
            continue;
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
            if ready_fd.is_some() || raw < 3 || unsafe { libc::fcntl(raw, libc::F_GETFD) } < 0 {
                bail!("invalid --ready-fd {raw}");
            }
            // SAFETY: the supervisor transferred this open pipe to the
            // daemon. It is closed before we spawn the first worker.
            ready_fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        } else if session_dir.is_none() && !arg.as_encoded_bytes().starts_with(b"-") {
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

    let exe = env::current_exe().context("resolving PVG executable")?;
    let mut cmd = worker_command(&exe)?;
    cmd.arg("--worker");
    if let Some(scan) = &scanout_sock {
        cmd.arg("--scanout-socket").arg(scan);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let listener =
        bind_unix(&pvg_sock).with_context(|| format!("binding {}", pvg_sock.display()))?;
    listener.set_nonblocking(true)?;
    let _cleanup = SocketCleanup(pvg_sock);

    if let Some(fd) = ready_fd {
        let mut file = File::from(fd);
        file.write_all(b"1\n").context("signaling PVG readiness")?;
    }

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
        cmd.stdin(OwnedFd::from(conn));
        let mut worker = cmd.spawn().context("spawning PVG worker")?;
        // Drop our copy before waiting so a worker failure reaches the VM.
        cmd.stdin(std::process::Stdio::null());

        let mut stopping = None;
        let status = loop {
            if let Some(st) = worker.try_wait()? {
                break st;
            }
            if STOP.load(Ordering::Acquire) {
                // Allow the worker to quiesce and persist its pipelines.
                // A stuck driver must not keep the supervisor waiting.
                let since = stopping.get_or_insert_with(|| {
                    // SAFETY: try_wait has not reaped this child.
                    unsafe { libc::kill(worker.id() as libc::pid_t, libc::SIGTERM) };
                    std::time::Instant::now()
                });
                if since.elapsed() >= Duration::from_millis(2500) {
                    let _ = worker.kill();
                    break worker.wait()?;
                }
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

fn run_worker_cli(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
    // The socket travels as stdin only across exec. Restore the renderer's
    // null stdin, leaving a single close-on-exec connection in the worker.
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    stream
        .peer_addr()
        .context("expected connected PVG socket on stdin")?;
    let mut scanout_sock: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--scanout-socket" {
            scanout_sock = Some(PathBuf::from(
                args.next().context("missing --scanout-socket path")?,
            ));
        } else {
            bail!("unexpected --worker argument: {arg:?}");
        }
    }
    crate::live::run_worker(stream, scanout_sock)
}
