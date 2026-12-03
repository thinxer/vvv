//! Workspace entry point for the crosvm-backed receivers.
use std::env;
use std::error::Error;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::{fs::DirBuilderExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const F_SETFD: i32 = 2;
const SIGTERM: i32 = 15;
const ESRCH: i32 = 3;
const DEFAULT_STOP_TIMEOUT_SECS: u64 = 25;

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

const USAGE: &str =
    "vvv serve --protocol rdp|apple|both --session NAME [--dev-login] [--shm] [--avg-bitrate BPS] [--max-fps HZ] [-- RECEIVER_OPTIONS...]
vvv guest --session NAME [--shm] [--no-net | --tcp-ports SPEC | --udp-ports SPEC] [--kernel PATH --disk PATH [--initrd PATH] | --example kde|debian|macos]
vvv set-password --session NAME -- --user USER [--password-file PATH]
vvv stop --session NAME [--guest | --receiver | --all] [--timeout SECS]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopTarget {
    Guest,
    Receiver,
    All,
}

fn set_stop_target(
    slot: &mut Option<StopTarget>,
    target: StopTarget,
) -> Result<(), Box<dyn Error>> {
    if let Some(prev) = *slot
        && prev != target
    {
        return Err("specify at most one of --guest, --receiver, or --all".into());
    }
    *slot = Some(target);
    Ok(())
}

fn workspace() -> Result<PathBuf, Box<dyn Error>> {
    if let Some(path) = env::var_os("VVV_ROOT") {
        return Ok(fs::canonicalize(path)?);
    }
    for start in [env::current_exe()?, env::current_dir()?] {
        for dir in start.ancestors() {
            if dir.join("guest/start-session.sh").is_file()
                && dir.join("crates/combined/Cargo.toml").is_file()
            {
                return Ok(dir.to_owned());
            }
        }
    }
    Err("cannot find workspace; set VVV_ROOT".into())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let action = args.next().unwrap_or_else(|| "--help".into());
    if matches!(action.as_str(), "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut protocol = None;
    let mut session = None;
    let mut dev = false;
    let mut shm = false;
    let mut no_net = false;
    let mut tcp_ports: Option<String> = None;
    let mut udp_ports: Option<String> = None;
    let mut stop_target = None;
    let mut stop_timeout = Duration::from_secs(DEFAULT_STOP_TIMEOUT_SECS);
    let (mut kernel, mut disk, mut initrd, mut example) = (None, None, None, None);
    let mut options = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--protocol" if action == "serve" => {
                protocol = Some(args.next().ok_or("missing protocol")?)
            }
            "--kernel" if action == "guest" => {
                kernel = Some(PathBuf::from(args.next().ok_or("missing kernel path")?))
            }
            "--disk" if action == "guest" => {
                disk = Some(PathBuf::from(args.next().ok_or("missing disk path")?))
            }
            "--initrd" if action == "guest" => {
                initrd = Some(PathBuf::from(args.next().ok_or("missing initrd path")?))
            }
            "--example" if action == "guest" => {
                example = Some(args.next().ok_or("missing example name")?)
            }
            "--session" => session = Some(args.next().ok_or("missing session name")?),
            "--shm" if matches!(action.as_str(), "serve" | "guest") => shm = true,
            "--no-net" if action == "guest" => no_net = true,
            "--tcp-ports" if action == "guest" => {
                tcp_ports = Some(args.next().ok_or("missing TCP port forwarding spec")?)
            }
            "--udp-ports" if action == "guest" => {
                udp_ports = Some(args.next().ok_or("missing UDP port forwarding spec")?)
            }
            "--guest" if action == "stop" => set_stop_target(&mut stop_target, StopTarget::Guest)?,
            "--receiver" if action == "stop" => {
                set_stop_target(&mut stop_target, StopTarget::Receiver)?
            }
            "--all" if action == "stop" => set_stop_target(&mut stop_target, StopTarget::All)?,
            "--timeout" if action == "stop" => {
                let secs: u64 = args
                    .next()
                    .ok_or("missing timeout in seconds")?
                    .parse()?;
                stop_timeout = Duration::from_secs(secs);
            }
            "--avg-bitrate" if action == "serve" => {
                let bitrate = args
                    .next()
                    .ok_or("missing average bitrate in bits per second")?
                    .parse::<std::num::NonZeroU32>()?;
                options.extend([arg, bitrate.to_string()]);
            }
            "--max-fps" if action == "serve" => {
                let fps = args
                    .next()
                    .ok_or("missing maximum refresh rate in Hz")?
                    .parse::<u32>()?;
                if !(24..=120).contains(&fps) {
                    return Err("max fps must be between 24 and 120".into());
                }
                options.extend([arg, fps.to_string()]);
            }
            "--dev-login" if action == "serve" => dev = true,
            "--" => {
                options.extend(args);
                break;
            }
            _ => return Err(format!("unexpected option {arg}\n{USAGE}").into()),
        }
    }
    let name = session.ok_or("specify --session NAME")?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("session names accept letters, digits, hyphens and underscores".into());
    }
    let root = workspace()?;
    let state = root.join(".local/sessions").join(&name);
    let receiver = root.join("target/release/vvv-combined");
    let mut receiver_lock: Option<File> = None;
    let mut cmd = match (action.as_str(), protocol.as_deref()) {
        ("stop", None) if options.is_empty() => {
            return stop_session(
                &state,
                &name,
                stop_target.unwrap_or(StopTarget::All),
                stop_timeout,
            );
        }
        ("guest", None) if options.is_empty() => {
            ensure_state_dir(&state)?;
            let mut cmd = match (example.as_deref(), kernel, disk, initrd) {
                (None, Some(kernel), Some(disk), initrd) => vvv::GuestConfig {
                    kernel,
                    disk,
                    initrd,
                }
                .command(&root, &state)?,
                (Some(profile @ ("kde" | "debian" | "macos")), None, None, None) => {
                    let mut cmd = Command::new(root.join("guest/start-session.sh"));
                    cmd.arg(&state)
                        .env("VVV_EXAMPLE", profile)
                        .env_remove("VVV_GUEST_DISK")
                        .env_remove("VVV_GUEST_KERNEL");
                    cmd
                }
                (None, None, None, None) if state.join("kde.img").is_file() => {
                    let mut cmd = Command::new(root.join("guest/start-session.sh"));
                    cmd.arg(&state)
                        .env("VVV_EXAMPLE", "kde")
                        .env_remove("VVV_GUEST_DISK")
                        .env_remove("VVV_GUEST_KERNEL");
                    cmd
                }
                (None, None, None, None) if state.join("debian.img").is_file() => {
                    let mut cmd = Command::new(root.join("guest/start-session.sh"));
                    cmd.arg(&state)
                        .env("VVV_EXAMPLE", "debian")
                        .env_remove("VVV_GUEST_DISK")
                        .env_remove("VVV_GUEST_KERNEL");
                    cmd
                }
                (None, None, None, None) if state.join("macos-host.img").is_file() => {
                    let mut cmd = Command::new(root.join("guest/start-session.sh"));
                    cmd.arg(&state)
                        .env("VVV_EXAMPLE", "macos")
                        .env_remove("VVV_GUEST_DISK")
                        .env_remove("VVV_GUEST_KERNEL");
                    cmd
                }
                _ => {
                    return Err(
                        "supply --kernel and --disk (optional --initrd), or --example kde|debian|macos"
                            .into(),
                    );
                }
            };
            if no_net && (tcp_ports.is_some() || udp_ports.is_some()) {
                return Err("--no-net cannot be combined with --tcp-ports or --udp-ports".into());
            }
            if shm {
                cmd.env("VVV_BRIDGE_SHM", "1");
            }
            if no_net {
                cmd.env("VVV_NET", "0");
            } else {
                if let Some(spec) = tcp_ports {
                    cmd.env("VVV_NET", "1").env("VVV_NET_TCP_PORTS", spec);
                }
                if let Some(spec) = udp_ports {
                    cmd.env("VVV_NET", "1").env("VVV_NET_UDP_PORTS", spec);
                }
            }
            cmd
        }
        ("serve", Some(mode @ ("rdp" | "apple" | "both"))) => {
            if !receiver.is_file() {
                return Err("missing combined receiver; run ./build.sh".into());
            }
            ensure_state_dir(&state)?;
            let busy = format!("Receiver already running in {}", state.display());
            receiver_lock = Some(acquire_pid_lock(&state.join("receiver.lock"), &busy)?);
            let mut cmd = Command::new(receiver);
            cmd.arg("--protocol")
                .arg(mode)
                .arg("--socket")
                .arg(state.join("streamer.sock"));
            if mode == "rdp"
                && !options
                    .iter()
                    .any(|arg| arg == "--listen" || arg.starts_with("--listen="))
            {
                cmd.args(["--listen", "0.0.0.0:5990"]);
            }
            if mode != "rdp" {
                if dev {
                    cmd.arg("--dev-login");
                } else {
                    cmd.arg("--srp-file").arg(state.join("verifier"));
                }
            }
            if shm {
                cmd.arg("--shm");
            }
            cmd
        }
        ("set-password", None) => {
            ensure_state_dir(&state)?;
            let mut cmd = Command::new(receiver);
            cmd.arg("set-password")
                .arg("--srp-file")
                .arg(state.join("verifier"));
            cmd
        }
        _ => return Err(USAGE.into()),
    };
    if let Some(lock) = receiver_lock {
        clear_cloexec(&lock)?;
        std::mem::forget(lock);
    }
    let error = cmd.current_dir(root).args(options).exec();
    Err(error.into())
}

fn ensure_state_dir(state: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(state)
}

fn acquire_pid_lock(lock_path: &Path, busy_message: &str) -> Result<File, Box<dyn Error>> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(busy_message.into()),
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(file)
}

fn clear_cloexec(file: &File) -> io::Result<()> {
    if unsafe { fcntl(file.as_raw_fd(), F_SETFD, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct PendingStop {
    label: &'static str,
    lock_path: PathBuf,
    file: File,
    pid: i32,
}

fn read_locked_pid_with_retry(file: &File, lock_path: &Path) -> Result<Option<i32>, Box<dyn Error>> {
    for attempt in 0..10 {
        let raw = fs::read_to_string(lock_path)?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let pid = trimmed.parse::<i32>().map_err(|_| {
                format!("invalid PID in locked {}: {:?}", lock_path.display(), trimmed)
            })?;
            if pid <= 1 {
                return Err(format!(
                    "invalid PID {pid} in locked {}",
                    lock_path.display()
                )
                .into());
            }
            return Ok(Some(pid));
        }
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                return Ok(None);
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        if attempt < 9 {
            thread::sleep(Duration::from_millis(20));
        }
    }
    Err(format!(
        "{} is locked without a PID; stop it manually",
        lock_path.display()
    )
    .into())
}

fn probe_and_signal(
    lock_path: &Path,
    label: &'static str,
) -> Result<Option<PendingStop>, Box<dyn Error>> {
    let file = match OpenOptions::new().read(true).open(lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            return Ok(None);
        }
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    let Some(pid) = read_locked_pid_with_retry(&file, lock_path)? else {
        return Ok(None);
    };
    let rc = unsafe { kill(pid, SIGTERM) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ESRCH) {
            return Err(format!("failed to signal {label} (pid {pid}): {err}").into());
        }
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                return Ok(None);
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
    Ok(Some(PendingStop {
        label,
        lock_path: lock_path.to_path_buf(),
        file,
        pid,
    }))
}

fn wait_for_stops(
    mut pending: Vec<PendingStop>,
    timeout: Duration,
) -> Result<Vec<(&'static str, i32)>, Box<dyn Error>> {
    let mut stopped = Vec::with_capacity(pending.len());
    let deadline = Instant::now() + timeout;
    loop {
        let mut next = Vec::with_capacity(pending.len());
        for entry in pending {
            match entry.file.try_lock() {
                Ok(()) => {
                    let _ = entry.file.unlock();
                    stopped.push((entry.label, entry.pid));
                }
                Err(TryLockError::WouldBlock) => next.push(entry),
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        pending = next;
        if pending.is_empty() {
            return Ok(stopped);
        }
        let now = Instant::now();
        if now >= deadline {
            let details: Vec<String> = pending
                .into_iter()
                .map(|p| format!("{} (pid {}, lock {})", p.label, p.pid, p.lock_path.display()))
                .collect();
            return Err(format!(
                "timed out after {}s waiting for {}",
                timeout.as_secs(),
                details.join(", ")
            )
            .into());
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
}

fn stop_session(
    state: &Path,
    name: &str,
    target: StopTarget,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let mut pending = Vec::new();
    if matches!(target, StopTarget::Guest | StopTarget::All)
        && let Some(entry) = probe_and_signal(&state.join("guest.lock"), "guest")?
    {
        pending.push(entry);
    }
    if matches!(target, StopTarget::Receiver | StopTarget::All)
        && let Some(entry) = probe_and_signal(&state.join("receiver.lock"), "receiver")?
    {
        pending.push(entry);
    }
    if pending.is_empty() {
        println!("session {name}: not running");
        return Ok(());
    }
    for (label, pid) in wait_for_stops(pending, timeout)? {
        println!("stopped {label} (pid {pid})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!("vvv-test-{label}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn acquire_pid_lock_writes_pid_and_preserves_on_contention() {
        let dir = TempDir::new("lock");
        let lock_path = dir.0.join("receiver.lock");
        let first = acquire_pid_lock(&lock_path, "busy").unwrap();
        let expected = format!("{}\n", std::process::id());
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected);

        let err = acquire_pid_lock(&lock_path, "already running").unwrap_err();
        assert_eq!(err.to_string(), "already running");
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected);

        first.unlock().unwrap();
        drop(first);
        let second = acquire_pid_lock(&lock_path, "busy").unwrap();
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected);
        second.unlock().unwrap();
        drop(second);
    }

    #[test]
    fn probe_and_signal_handles_missing_unlocked_and_invalid_pids() {
        let dir = TempDir::new("probe");
        assert!(
            probe_and_signal(&dir.0.join("missing.lock"), "guest")
                .unwrap()
                .is_none()
        );

        let stale = dir.0.join("stale.lock");
        fs::write(&stale, "999999\n").unwrap();
        assert!(probe_and_signal(&stale, "guest").unwrap().is_none());

        let zero_lock = dir.0.join("zero.lock");
        let mut held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&zero_lock)
            .unwrap();
        held.try_lock().unwrap();
        writeln!(held, "0").unwrap();
        held.flush().unwrap();
        let err = match probe_and_signal(&zero_lock, "guest") {
            Ok(_) => panic!("expected invalid PID error"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("invalid PID 0"), "got: {err}");
        drop(held);
    }

    #[test]
    fn stop_session_stops_bash_locked_child_and_reports_stopped() {
        let dir = TempDir::new("stop");
        let state = dir.0.join("demo");
        fs::create_dir_all(&state).unwrap();
        let lock_path = state.join("guest.lock");

        let mut child = Command::new("bash")
            .arg("-c")
            .arg(
                "exec 9<>\"$1\"; flock -n 9 || exit 2; truncate -s 0 \"$1\"; printf '%d\\n' \"$$\" >&9; exec sleep 30",
            )
            .arg("_")
            .arg(&lock_path)
            .spawn()
            .unwrap();

        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let wait_start = Instant::now();
        loop {
            match probe.try_lock() {
                Ok(()) => probe.unlock().unwrap(),
                Err(TryLockError::WouldBlock) => break,
                Err(TryLockError::Error(err)) => panic!("unexpected lock error: {err}"),
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited unexpectedly before holding lock"
            );
            assert!(wait_start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
        drop(probe);

        stop_session(&state, "demo", StopTarget::Guest, Duration::from_secs(5)).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());

        // Stopping again is a clean no-op.
        stop_session(&state, "demo", StopTarget::All, Duration::from_secs(1)).unwrap();
    }
}
