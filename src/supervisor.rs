//! Per-session rootless supervisor managing `vvv-net`, `vvv-bridge`, `vvv-gpu`, `crosvm`, `vvv-vnc`, and `vvv-rdp`.
use crate::{
    control::{ControlCommand, ControlReply, StreamerAction, StreamerName},
    provision::{
        PreparedBoot, apply_cpu_affinity_current, ensure_private_dir, find_bridge, find_crosvm,
        find_crosvm_vmapple, find_gpu, find_pvg, find_rdp, find_vnc, prepare_session,
        resolve_balloon_enabled, resolve_direct_block_enabled, resolve_net, resolve_rtc_enabled,
    },
    spec::SessionSpec,
    systemd::SdNotify,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::{Child, Command},
    sync::oneshot,
};

const DEFAULT_GRACEFUL_TIMEOUT_SECS: u64 = 15;
const CROSVM_EXIT_RESET: i32 = 32;
const CROSVM_EXIT_WATCHDOG_RESET: i32 = 36;
const VM_STABLE_UPTIME: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleAction {
    Running,
    Rebooting { stage: u8 },
    Stopping { stage: u8 },
}

impl LifecycleAction {
    fn is_stopping(self) -> bool {
        matches!(self, Self::Stopping { .. })
    }

    fn stage(self) -> u8 {
        match self {
            Self::Running => 0,
            Self::Rebooting { stage } | Self::Stopping { stage } => stage,
        }
    }
}

fn compute_vm_restart_delay(uptime: Duration, consecutive_fast_restarts: &mut u32) -> Duration {
    if uptime >= VM_STABLE_UPTIME {
        *consecutive_fast_restarts = 0;
        Duration::ZERO
    } else {
        *consecutive_fast_restarts = consecutive_fast_restarts.saturating_add(1);
        if *consecutive_fast_restarts <= 1 {
            Duration::ZERO
        } else {
            Duration::from_millis((250u64 << (*consecutive_fast_restarts - 2).min(5)).min(5000))
        }
    }
}

struct PidLock {
    _file: File,
}

fn acquire_supervisor_lock(lock_path: &Path, session_name: &str) -> Result<PidLock> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            bail!("session {session_name:?} is already running")
        }
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    writeln!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(PidLock { _file: file })
}

#[derive(Clone)]
struct LogSink {
    combined: Arc<Mutex<File>>,
    systemd_mode: bool,
}

impl LogSink {
    fn new(combined_path: &Path, systemd_mode: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(combined_path)
            .with_context(|| format!("opening {}", combined_path.display()))?;
        Ok(Self {
            combined: Arc::new(Mutex::new(file)),
            systemd_mode,
        })
    }

    fn emit(&self, tag: &str, line: &str, echo_fg: bool) {
        if let Ok(mut guard) = self.combined.lock() {
            let _ = writeln!(guard, "[{tag}] {line}");
        }
        // Under systemd, emit concise `[vvv]` supervisor events to the unit journal while keeping
        // full child logs in `.local/sessions/<name>/logs/*.log`.
        if (!self.systemd_mode && echo_fg) || (self.systemd_mode && tag == "vvv") {
            eprintln!("[{tag}] {line}");
        }
    }
}

fn pipe_child_output(
    child: &mut Child,
    tag: &'static str,
    component_log_path: PathBuf,
    sink: LogSink,
    echo_fg: bool,
) -> Result<()> {
    let comp_file = Arc::new(Mutex::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&component_log_path)
            .with_context(|| format!("opening {}", component_log_path.display()))?,
    ));
    if let Some(stdout) = child.stdout.take() {
        let cf = comp_file.clone();
        let sk = sink.clone();
        tokio::spawn(async move {
            let mut segments = BufReader::new(stdout).split(b'\n');
            while let Ok(Some(mut raw)) = segments.next_segment().await {
                if raw.last() == Some(&b'\r') {
                    raw.pop();
                }
                let line = String::from_utf8_lossy(&raw);
                if let Ok(mut g) = cf.lock() {
                    let _ = writeln!(g, "{line}");
                }
                sk.emit(tag, &line, echo_fg);
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let cf = comp_file;
        let sk = sink;
        tokio::spawn(async move {
            let mut segments = BufReader::new(stderr).split(b'\n');
            while let Ok(Some(mut raw)) = segments.next_segment().await {
                if raw.last() == Some(&b'\r') {
                    raw.pop();
                }
                let line = String::from_utf8_lossy(&raw);
                if let Ok(mut g) = cf.lock() {
                    let _ = writeln!(g, "{line}");
                }
                sk.emit(tag, &line, echo_fg);
            }
        });
    }
    Ok(())
}

fn configure_isolated_child(cmd: &mut std::process::Command, affinity: Option<Vec<usize>>) {
    cmd.env_remove("NOTIFY_SOCKET");
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if let Some(cores) = &affinity {
                let _ = apply_cpu_affinity_current(cores);
            }
            Ok(())
        });
    }
}

fn send_signal(pid: Option<u32>, sig: i32) {
    if let Some(pid) = pid
        && let Ok(pid_i32) = i32::try_from(pid)
    {
        unsafe {
            libc::kill(pid_i32, sig);
        }
    }
}

async fn terminate_child(slot: &mut Option<Child>, grace: Duration) {
    let Some(mut child) = slot.take() else {
        return;
    };
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    send_signal(child.id(), libc::SIGTERM);
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

struct ManagedStreamer {
    kind: StreamerName,
    bin: Option<PathBuf>,
    desired: bool,
    child: Option<Child>,
    restarts: u32,
    restart_at: Option<tokio::time::Instant>,
}

impl ManagedStreamer {
    fn state_label(&self) -> &'static str {
        if self.child.is_some() {
            "running"
        } else if self.restart_at.is_some() {
            "restarting"
        } else if self.desired {
            "starting"
        } else {
            "stopped"
        }
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }
}

fn spawn_streamer_process(
    kind: StreamerName,
    bin: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
    logs_dir: &Path,
    sink: &LogSink,
) -> Result<Child> {
    let streamer_sock = session_dir.join("streamer.sock");
    let mut std_cmd = std::process::Command::new(bin);
    std_cmd
        .arg("--socket")
        .arg(&streamer_sock)
        .arg("--max-fps")
        .arg(spec.max_fps.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if spec.shm {
        std_cmd.arg("--shm");
    }
    match kind {
        StreamerName::Vnc => {
            std_cmd
                .arg("--listen")
                .arg(spec.vnc.listen.to_string())
                .arg("--media-port")
                .arg(spec.vnc.media_port.to_string());
            if spec.vnc.dev_login {
                std_cmd.arg("--dev-login");
            } else {
                let verifier = session_dir.join("verifier");
                ensure!(
                    verifier.is_file(),
                    "missing VNC SRP verifier at {}; pass --dev-login or run `vvv set-password {}`",
                    verifier.display(),
                    spec.name
                );
                std_cmd.arg("--srp-file").arg(verifier);
            }
            if spec.vnc.apple_420 {
                std_cmd.arg("--apple-420");
            }
        }
        StreamerName::Rdp => {
            std_cmd.arg("--listen").arg(spec.rdp.listen.to_string());
            if spec.rdp.rdp_444 {
                std_cmd.arg("--rdp-444");
            }
            if spec.rdp.software {
                std_cmd.arg("--software");
            }
        }
    }
    configure_isolated_child(&mut std_cmd, None);
    let mut cmd = Command::from(std_cmd);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", bin.display()))?;
    let (tag, log_name) = match kind {
        StreamerName::Vnc => ("vnc", "vnc.log"),
        StreamerName::Rdp => ("rdp", "rdp.log"),
    };
    pipe_child_output(
        &mut child,
        tag,
        logs_dir.join(log_name),
        sink.clone(),
        true,
    )?;
    Ok(child)
}

fn create_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` returned 0, so both descriptors are newly opened and owned by us.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn spawn_with_ready_pipe(mut cmd: std::process::Command) -> io::Result<(Child, OwnedFd)> {
    let (ready_rx, ready_tx) = create_cloexec_pipe()?;
    let ready_wfd = ready_tx.as_raw_fd();
    cmd.arg("--ready-fd").arg(ready_wfd.to_string());
    // SAFETY: `fcntl(F_GETFD/F_SETFD)` is async-signal-safe and `ready_wfd` stays open in
    // the parent until after `spawn()` returns; `ready_rx` remains `FD_CLOEXEC`.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(ready_wfd, libc::F_GETFD);
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(ready_wfd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = Command::from(cmd).spawn()?;
    drop(ready_tx);
    Ok((child, ready_rx))
}

#[derive(Default)]
struct SupervisorOptions {
    check_kvm: bool,
    crosvm_bin: Option<PathBuf>,
    bridge_bin: Option<PathBuf>,
    gpu_bin: Option<PathBuf>,
}

impl SupervisorOptions {
    fn production() -> Self {
        Self {
            check_kvm: true,
            crosvm_bin: None,
            bridge_bin: None,
            gpu_bin: None,
        }
    }
}

struct GuestSpawnCtx<'a> {
    crosvm_bin: &'a Path,
    gpu_bin: &'a Path,
    net_bin: Option<&'a Path>,
    session_dir: &'a Path,
    crosvm_sock: &'a Path,
    console_vu_sock: &'a Path,
    net_sock: &'a Path,
    rtc_enabled: bool,
    balloon_enabled: bool,
    direct_block: bool,
    irqchip: Option<&'a str>,
    spec: &'a SessionSpec,
    prepared: &'a PreparedBoot,
    logs_dir: &'a Path,
    sink: &'a LogSink,
}

async fn spawn_net_process(
    net_bin: &Path,
    net_sock: &Path,
    spec: &SessionSpec,
    logs_dir: &Path,
    sink: &LogSink,
) -> Result<Child> {
    let _ = fs::remove_file(net_sock);
    let mut std_cmd = std::process::Command::new(net_bin);
    let net = &spec.net;
    std_cmd.arg("--socket").arg(net_sock);
    if let Some(proxy) = net.proxy {
        std_cmd.arg("--proxy").arg(format!("socks5://{proxy}"));
    }
    if let Some(path) = &net.auth_file {
        std_cmd.arg("--auth-file").arg(path);
    }
    if let Some(mtu) = net.mtu {
        std_cmd.arg("--mtu").arg(mtu.to_string());
    }
    if let Some(ip) = net.dns4 {
        std_cmd.arg("--dns4").arg(ip.to_string());
    }
    if let Some(ip) = net.dns6 {
        std_cmd.arg("--dns6").arg(ip.to_string());
    }
    if net.host_loopback {
        std_cmd.arg("--host-loopback");
    }
    std_cmd
        .arg("--tcp-ports")
        .arg(net.tcp_ports.as_deref().unwrap_or("none"))
        .arg("--udp-ports")
        .arg(net.udp_ports.as_deref().unwrap_or("none"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_child(&mut std_cmd, None);
    let mut child = Command::from(std_cmd)
        .spawn()
        .with_context(|| format!("spawning {}", net_bin.display()))?;
    pipe_child_output(
        &mut child,
        "net",
        logs_dir.join("net.log"),
        sink.clone(),
        false,
    )?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !net_sock.exists() {
        if let Some(status) = child.try_wait()? {
            bail!("vvv-net exited early ({status}) before binding net.sock");
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!("timed out waiting for vvv-net net.sock");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(child)
}

async fn spawn_console_vu_process(
    crosvm_bin: &Path,
    session_dir: &Path,
    console_vu_sock: &Path,
    linux: bool,
    logs_dir: &Path,
    sink: &LogSink,
) -> Result<Child> {
    let _ = fs::remove_file(console_vu_sock);
    let mut console_vu_std = std::process::Command::new(crosvm_bin);
    console_vu_std
        .args(["device", "console", "--socket-path"])
        .arg(console_vu_sock)
        .arg("--port")
        .arg(format!(
            "type=unix-stream,name=com.redhat.spice.0,path={},input-unix-stream",
            session_dir.join("vdagent.sock").display()
        ));
    if linux {
        console_vu_std.arg("--port").arg(format!(
            "type=unix-stream,name=org.vvv.display.0,path={},input-unix-stream",
            session_dir.join("display-control.sock").display()
        ));
    }
    console_vu_std
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_child(&mut console_vu_std, None);
    let mut console_vu_child = Command::from(console_vu_std)
        .spawn()
        .with_context(|| format!("spawning {} device console", crosvm_bin.display()))?;
    pipe_child_output(
        &mut console_vu_child,
        "vdagent-vu",
        logs_dir.join("bridge.log"),
        sink.clone(),
        false,
    )?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !console_vu_sock.exists() {
        if let Some(status) = console_vu_child.try_wait()? {
            bail!("crosvm device console exited early ({status}) before binding console-vu.sock");
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = console_vu_child.kill().await;
            let _ = console_vu_child.wait().await;
            bail!("timed out waiting for console-vu.sock");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(console_vu_child)
}

async fn wait_for_vmapple(ready: OwnedFd) -> Result<()> {
    let mut pipe = tokio::fs::File::from_std(File::from(ready));
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(30), pipe.read_exact(&mut byte))
        .await
        .context("timed out waiting for crosvm-vmapple initialization")?
        .context("crosvm-vmapple exited before it was ready, see logs/vm.log")?;
    ensure!(byte == *b"1", "unexpected crosvm-vmapple readiness response");
    Ok(())
}

async fn spawn_guest_process(ctx: &GuestSpawnCtx<'_>, has_net: bool) -> Result<Child> {
    let Some(guest_dir) = &ctx.spec.vmapple else {
        return spawn_crosvm_process(ctx, has_net);
    };
    let abs_guest_dir = std::path::absolute(guest_dir)?;
    let mut cmd = std::process::Command::new(ctx.crosvm_bin);
    cmd.current_dir(ctx.session_dir)
        .arg("--guest-dir")
        .arg(abs_guest_dir)
        .arg("--cpus")
        .arg(ctx.spec.cpus.to_string())
        .arg("--memory-gib")
        .arg((ctx.spec.mem_mib / 1024).to_string())
        .args(["--pvg-socket", "pvg.sock", "--pvg", ".", "--input-dir", "."])
        .arg("--refresh")
        .arg(ctx.spec.max_fps.to_string())
        .args(["--serial-input", "uart.sock"])
        .args(["--vhost-user-console", "console-vu.sock"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if has_net {
        cmd.args(["--vhost-user-net", "net.sock"]);
    }
    if ctx.spec.audio {
        cmd.args(["--vhost-user-snd", "snd.sock"]);
    }
    if ctx.spec.shm {
        cmd.arg("--shm");
    }
    if ctx.spec.hugepages {
        cmd.arg("--hugepages");
    }
    configure_isolated_child(&mut cmd, ctx.prepared.cpu_affinity.clone());
    let (mut child, ready) = spawn_with_ready_pipe(cmd).context("launching crosvm-vmapple")?;
    pipe_child_output(
        &mut child,
        "vmapple",
        ctx.logs_dir.join("vm.log"),
        ctx.sink.clone(),
        false,
    )?;
    if let Err(err) = wait_for_vmapple(ready).await {
        let _ = child.kill().await;
        return Err(err);
    }
    Ok(child)
}

fn spawn_crosvm_process(ctx: &GuestSpawnCtx<'_>, has_net: bool) -> Result<Child> {
    let _ = fs::remove_file(ctx.crosvm_sock);
    let mut crosvm_std = std::process::Command::new(ctx.crosvm_bin);
    crosvm_std
        .arg("--extended-status")
        .arg("run")
        .arg("--disable-sandbox")
        .arg("--socket")
        .arg(ctx.crosvm_sock);
    if let Some(ic) = ctx.irqchip {
        crosvm_std.arg("--irqchip").arg(ic);
    }
    let block_arg = if ctx.direct_block {
        format!("{},direct=true", ctx.prepared.disk.display())
    } else {
        ctx.prepared.disk.to_string_lossy().into_owned()
    };
    crosvm_std
        .arg("--cpus")
        .arg(ctx.spec.cpus.to_string())
        .arg("--mem")
        .arg(ctx.spec.mem_mib.to_string())
        .arg("--block")
        .arg(block_arg);
    if ctx.spec.hugepages {
        crosvm_std.arg("--hugepages");
    }
    if ctx.balloon_enabled {
        crosvm_std.arg("--balloon-page-reporting");
    }
    for extra in &ctx.prepared.extra_disks {
        let mut arg = extra.path.to_string_lossy().into_owned();
        if extra.read_only {
            arg.push_str(",ro=true");
        }
        crosvm_std.arg("--block").arg(arg);
    }
    if let Some(initrd) = &ctx.prepared.initrd {
        crosvm_std.arg("--initrd").arg(initrd);
    }
    crosvm_std.arg("--vhost-user").arg(format!(
        "type=gpu,socket={},max-queue-size=256",
        ctx.session_dir.join("gpu.sock").display()
    ));
    if ctx.rtc_enabled {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=rtc,socket={},max-queue-size=64",
            ctx.session_dir.join("rtc.sock").display()
        ));
    }
    if ctx.spec.audio {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=sound,socket={},max-queue-size=256",
            ctx.session_dir.join("snd.sock").display()
        ));
    }
    if has_net {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=net,socket={},max-queue-size=1024",
            ctx.net_sock.display()
        ));
    }
    crosvm_std
        .arg("--input")
        .arg(format!(
            "custom[path={},config-path={}]",
            ctx.session_dir.join("keyboard.sock").display(),
            ctx.prepared.keyboard_cfg.display()
        ))
        .arg("--input")
        .arg(format!(
            "custom[path={},config-path={}]",
            ctx.session_dir.join("mouse.sock").display(),
            ctx.prepared.tablet_cfg.display()
        ))
        .arg("--input")
        .arg(format!(
            "custom[path={},config-path={}]",
            ctx.session_dir.join("mouse-rel.sock").display(),
            ctx.prepared.mouse_cfg.display()
        ))
        .arg("--input")
        .arg(format!(
            "multi-touch[path={},width=65535,height=65535]",
            ctx.session_dir.join("touch.sock").display()
        ));
    if env::var_os("VVV_LINUX_TRACKPAD").as_deref() == Some(std::ffi::OsStr::new("1")) {
        crosvm_std.arg("--input").arg(format!(
            "multi-touch-trackpad[path={},width=3500,height=2500]",
            ctx.session_dir.join("trackpad.sock").display()
        ));
    }
    if ctx.spec.gamepad {
        crosvm_std.arg("--input").arg(format!(
            "custom[path={},config-path={}]",
            ctx.session_dir.join("gamepad.sock").display(),
            ctx.prepared.gamepad_cfg.display()
        ));
    }
    crosvm_std.arg("--vhost-user").arg(format!(
        "type=console,socket={},max-queue-size=256",
        ctx.console_vu_sock.display()
    ));
    let vm_log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ctx.logs_dir.join("vm.log"))
        .context("opening vm.log")?;
    let vm_log_err = vm_log_out.try_clone()?;
    crosvm_std
        .arg("-p")
        .arg(&ctx.prepared.cmdline)
        .arg(&ctx.prepared.kernel)
        .stdin(Stdio::null())
        .stdout(Stdio::from(vm_log_out))
        .stderr(Stdio::from(vm_log_err));
    configure_isolated_child(&mut crosvm_std, ctx.prepared.cpu_affinity.clone());
    Command::from(crosvm_std)
        .spawn()
        .with_context(|| format!("spawning {}", ctx.crosvm_bin.display()))
}

async fn spawn_gpu_process(
    gpu_bin: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
    logs_dir: &Path,
    sink: &LogSink,
) -> Result<Child> {
    let mut gpu_std = std::process::Command::new(gpu_bin);
    gpu_std.arg(session_dir).arg("--persistent");
    if spec.shm {
        gpu_std.arg("--shm");
    }
    if let Some(vram_mib) = spec.vram_mib {
        gpu_std.arg("--vram-mib").arg(vram_mib.to_string());
    }
    gpu_std
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if env::var_os("VK_DRIVER_FILES").is_none()
        && Path::new("/usr/share/vulkan/icd.d/nvidia_icd.json").is_file()
    {
        gpu_std.env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json");
    }
    if env::var_os("NODEVICE_SELECT").is_none()
        && env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
    {
        gpu_std.env("NODEVICE_SELECT", "1");
    }
    configure_isolated_child(&mut gpu_std, None);
    let (mut gpu_child, gpu_ready_rx) = spawn_with_ready_pipe(gpu_std)
        .with_context(|| format!("spawning {}", gpu_bin.display()))?;
    pipe_child_output(
        &mut gpu_child,
        "gpu",
        logs_dir.join("gpu.log"),
        sink.clone(),
        true,
    )?;

    let mut ready_async = tokio::fs::File::from_std(File::from(gpu_ready_rx));
    let mut ready_buf = [0u8; 8];
    let ready_n = tokio::time::timeout(Duration::from_secs(10), ready_async.read(&mut ready_buf))
        .await
        .context("timed out waiting for vvv-gpu readiness")??;
    drop(ready_async);
    if ready_n == 0 {
        let status = gpu_child.wait().await.ok();
        let detail = fs::read_to_string(logs_dir.join("gpu.log")).unwrap_or_default();
        bail!(
            "vvv-gpu exited before becoming ready (status={status:?}): {}",
            detail.trim()
        );
    }
    Ok(gpu_child)
}

async fn respawn_guest_stack(
    ctx: &GuestSpawnCtx<'_>,
    gpu_slot: &mut Option<Child>,
    net_slot: &mut Option<Child>,
    console_vu_slot: &mut Option<Child>,
) -> Result<Child> {
    if gpu_slot.is_none() {
        *gpu_slot = Some(
            spawn_gpu_process(
                ctx.gpu_bin,
                ctx.session_dir,
                ctx.spec,
                ctx.logs_dir,
                ctx.sink,
            )
            .await?,
        );
    }
    terminate_child(console_vu_slot, Duration::from_secs(2)).await;
    if let Some(net_bin) = ctx.net_bin {
        terminate_child(net_slot, Duration::from_secs(2)).await;
        *net_slot = Some(
            spawn_net_process(
                net_bin,
                ctx.net_sock,
                ctx.spec,
                ctx.logs_dir,
                ctx.sink,
            )
            .await?,
        );
    }
    *console_vu_slot = Some(
        spawn_console_vu_process(
            ctx.crosvm_bin,
            ctx.session_dir,
            ctx.console_vu_sock,
            ctx.spec.vmapple.is_none(),
            ctx.logs_dir,
            ctx.sink,
        )
        .await?,
    );
    spawn_guest_process(ctx, net_slot.is_some()).await
}

fn drain_reboot_waiters(
    waiters: &mut Vec<oneshot::Sender<std::result::Result<String, String>>>,
    outcome: std::result::Result<String, String>,
) {
    for tx in waiters.drain(..) {
        let _ = tx.send(outcome.clone());
    }
}

fn notify_running_status(
    sd_notify: &Option<SdNotify>,
    spec: &SessionSpec,
    vnc: &ManagedStreamer,
    rdp: &ManagedStreamer,
) {
    if let Some(sd) = sd_notify {
        let vnc_s = if vnc.child.is_some() {
            spec.vnc.listen.to_string()
        } else {
            vnc.state_label().to_owned()
        };
        let rdp_s = if rdp.child.is_some() {
            spec.rdp.listen.to_string()
        } else {
            rdp.state_label().to_owned()
        };
        sd.notify_status(&format!("running (vnc={vnc_s}, rdp={rdp_s})"));
    }
}

pub async fn run_supervisor(
    workspace: &Path,
    session_dir: &Path,
    spec: SessionSpec,
) -> Result<()> {
    run_supervisor_inner(workspace, session_dir, spec, SupervisorOptions::production()).await
}

async fn run_supervisor_inner(
    workspace: &Path,
    session_dir: &Path,
    spec: SessionSpec,
    opts: SupervisorOptions,
) -> Result<()> {
    spec.validate_guest()?;
    let apple = spec.vmapple.is_some();
    let net_bin = resolve_net(workspace, &spec.net)?;
    let sd_notify = SdNotify::take_from_env();
    ensure_private_dir(session_dir)?;
    let lock = acquire_supervisor_lock(&session_dir.join("supervisor.lock"), &spec.name)?;

    if opts.check_kvm {
        // Validate `/dev/kvm` access early with an actionable error.
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .context("cannot open /dev/kvm read-write; ensure your user is in the 'kvm' group")?;
    }

    let crosvm_bin = match opts.crosvm_bin {
        Some(bin) => bin,
        None if apple => find_crosvm_vmapple(workspace)?,
        None => find_crosvm(workspace)?,
    };
    let bridge_bin = match opts.bridge_bin {
        Some(bin) => bin,
        None => find_bridge(workspace)?,
    };
    let gpu_bin = match opts.gpu_bin {
        Some(bin) => bin,
        None if apple => find_pvg(workspace)?,
        None => find_gpu(workspace)?,
    };
    let vnc_bin = if spec.vnc.enabled {
        Some(find_vnc(workspace)?)
    } else {
        find_vnc(workspace).ok()
    };
    let rdp_bin = if spec.rdp.enabled {
        Some(find_rdp(workspace)?)
    } else {
        find_rdp(workspace).ok()
    };
    if spec.vnc.enabled && !spec.vnc.dev_login {
        let verifier = session_dir.join("verifier");
        ensure!(
            verifier.is_file(),
            "VNC streamer enabled without credentials; pass --dev-login or run `vvv set-password {}`",
            spec.name
        );
    }

    let logs_dir = session_dir.join("logs");
    ensure_private_dir(&logs_dir)?;
    for f in [
        "vm.log",
        "bridge.log",
        "gpu.log",
        "net.log",
        "vnc.log",
        "rdp.log",
        "session.log",
    ] {
        let _ = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(logs_dir.join(f));
    }
    let sink = LogSink::new(&logs_dir.join("session.log"), sd_notify.is_some())?;
    if let Some(sd) = &sd_notify {
        sd.notify_status("Provisioning guest session...");
    }

    let prepared = prepare_session(workspace, session_dir, &spec)?;
    spec.save(&session_dir.join("session.conf"))?;

    let control_sock = session_dir.join("control.sock");
    let crosvm_sock = session_dir.join("crosvm.sock");
    let console_vu_sock = session_dir.join("console-vu.sock");
    let net_sock = session_dir.join("net.sock");
    for stale in [
        &control_sock,
        &crosvm_sock,
        &console_vu_sock,
        &net_sock,
    ] {
        let _ = fs::remove_file(stale);
    }

    let control_listener = UnixListener::bind(&control_sock)
        .with_context(|| format!("binding {}", control_sock.display()))?;

    // 1. Guest networking
    let mut net_slot: Option<Child> = match net_bin.as_deref() {
        Some(net_bin) => Some(
            spawn_net_process(net_bin, &net_sock, &spec, &logs_dir, &sink).await?,
        ),
        None => None,
    };

    // 2. `vvv-bridge --persistent` with event-driven `--ready-fd`
    let mut bridge_std = std::process::Command::new(&bridge_bin);
    bridge_std.arg(session_dir).arg("--persistent");
    if apple {
        bridge_std.arg("--vmapple");
    }
    bridge_std
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_child(&mut bridge_std, None);
    let (mut bridge_child, bridge_ready_rx) = spawn_with_ready_pipe(bridge_std)
        .with_context(|| format!("spawning {}", bridge_bin.display()))?;
    pipe_child_output(
        &mut bridge_child,
        "bridge",
        logs_dir.join("bridge.log"),
        sink.clone(),
        true,
    )?;

    let mut ready_async = tokio::fs::File::from_std(File::from(bridge_ready_rx));
    let mut ready_buf = [0u8; 8];
    let ready_n = tokio::time::timeout(Duration::from_secs(10), ready_async.read(&mut ready_buf))
        .await
        .context("timed out waiting for vvv-bridge readiness")??;
    drop(ready_async);
    if ready_n == 0 {
        let status = bridge_child.wait().await.ok();
        let detail = fs::read_to_string(logs_dir.join("bridge.log")).unwrap_or_default();
        bail!(
            "vvv-bridge exited before becoming ready (status={status:?}): {}",
            detail.trim()
        );
    }

    // 2a. `vvv-gpu` (Linux) or `vvv-pvg` (macOS) connected to `scanout.sock`
    let mut gpu_slot = Some(
        spawn_gpu_process(&gpu_bin, session_dir, &spec, &logs_dir, &sink).await?,
    );

    // 2b. `crosvm device console` multiport vhost-user backend for clipboard and Linux display control
    // (`--serial hardware=virtio-console` in crosvm only creates an unnamed single-port `/dev/hvc0`
    // console, which triggers guest `serial-getty@hvc0`; multiport vhost-user console exposes
    // `/dev/virtio-ports/com.redhat.spice.0` cleanly without an HVC TTY).
    let mut console_vu_slot = Some(
        spawn_console_vu_process(&crosvm_bin, session_dir, &console_vu_sock, !apple, &logs_dir, &sink)
            .await?,
    );

    // 3. `crosvm --extended-status run --socket crosvm.sock` or `crosvm-vmapple`
    let rtc_enabled = !apple && resolve_rtc_enabled(&crosvm_bin, spec.rtc);
    let balloon_enabled = !apple && resolve_balloon_enabled(&crosvm_bin, spec.balloon);
    let direct_block = !apple && resolve_direct_block_enabled(&prepared.disk, spec.direct_block);
    let irqchip = match env::var("CROSVM_IRQCHIP") {
        Ok(val) if val.is_empty() => None,
        Ok(val) => Some(val),
        Err(_) if cfg!(target_arch = "aarch64") => Some("kernel[allow-vgic-its]".to_owned()),
        Err(_) => None,
    };
    let guest_ctx = GuestSpawnCtx {
        crosvm_bin: &crosvm_bin,
        gpu_bin: &gpu_bin,
        net_bin: net_bin.as_deref(),
        session_dir,
        crosvm_sock: &crosvm_sock,
        console_vu_sock: &console_vu_sock,
        net_sock: &net_sock,
        rtc_enabled,
        balloon_enabled,
        direct_block,
        irqchip: irqchip.as_deref(),
        spec: &spec,
        prepared: &prepared,
        logs_dir: &logs_dir,
        sink: &sink,
    };
    let mut crosvm_slot = Some(spawn_guest_process(&guest_ctx, net_slot.is_some()).await?);

    // 4. Spawn supervised standalone streamers (`vvv-vnc` & `vvv-rdp`)
    let mut vnc_mgr = ManagedStreamer {
        kind: StreamerName::Vnc,
        bin: vnc_bin,
        desired: spec.vnc.enabled,
        child: None,
        restarts: 0,
        restart_at: None,
    };
    let mut rdp_mgr = ManagedStreamer {
        kind: StreamerName::Rdp,
        bin: rdp_bin,
        desired: spec.rdp.enabled,
        child: None,
        restarts: 0,
        restart_at: None,
    };
    for mgr in [&mut vnc_mgr, &mut rdp_mgr] {
        if mgr.desired {
            let bin = mgr
                .bin
                .as_ref()
                .with_context(|| format!("missing {} binary", mgr.kind.as_str()))?;
            mgr.child = Some(spawn_streamer_process(
                mgr.kind,
                bin,
                session_dir,
                &spec,
                &logs_dir,
                &sink,
            )?);
        }
    }

    let vnc_summary = if vnc_mgr.desired {
        spec.vnc.listen.to_string()
    } else {
        "off".into()
    };
    let rdp_summary = if rdp_mgr.desired {
        spec.rdp.listen.to_string()
    } else {
        "off".into()
    };
    let started_at = Instant::now();
    let mut vm_booted_at = started_at;
    let mut vm_restarts: u32 = 0;
    let mut vm_reboots: u32 = 0;
    let mut vm_restart_at: Option<tokio::time::Instant> = None;
    sink.emit(
        "vvv",
        &format!(
            "session {:?} running (vm_pid={:?}, vnc={vnc_summary}, rdp={rdp_summary})",
            spec.name,
            crosvm_slot.as_ref().and_then(Child::id),
        ),
        true,
    );

    if let Some(sd) = &sd_notify {
        sd.notify_ready(&format!("running (vnc={vnc_summary}, rdp={rdp_summary})"));
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut stop_waiters: Vec<oneshot::Sender<()>> = Vec::new();
    let mut reboot_waiters: Vec<oneshot::Sender<std::result::Result<String, String>>> = Vec::new();
    let mut lifecycle = LifecycleAction::Running;
    let mut stage_deadline: Option<tokio::time::Instant> = None;
    let mut bridge_slot = Some(bridge_child);

    loop {
        let next_restart = [vnc_mgr.restart_at, rdp_mgr.restart_at, vm_restart_at]
            .into_iter()
            .flatten()
            .min();

        tokio::select! {
            res = async {
                match &mut crosvm_slot {
                    Some(c) => c.wait().await,
                    None => std::future::pending::<io::Result<std::process::ExitStatus>>().await,
                }
            } => {
                let status = res?;
                crosvm_slot = None;
                match lifecycle {
                    LifecycleAction::Stopping { .. } => {
                        sink.emit("vvv", &format!("guest VM exited ({status})"), true);
                        drain_reboot_waiters(&mut reboot_waiters, Err("aborted by session stop".into()));
                        break;
                    }
                    LifecycleAction::Rebooting { .. } => {
                        lifecycle = LifecycleAction::Running;
                        stage_deadline = None;
                        vm_restarts = 0;
                        sink.emit(
                            "vvv",
                            &format!("guest stopped for reboot ({status}); respawning VM"),
                            true,
                        );
                        match respawn_guest_stack(&guest_ctx, &mut gpu_slot, &mut net_slot, &mut console_vu_slot).await {
                            Ok(child) => {
                                let new_pid = child.id();
                                crosvm_slot = Some(child);
                                vm_booted_at = Instant::now();
                                vm_reboots = vm_reboots.saturating_add(1);
                                sink.emit(
                                    "vvv",
                                    &format!("guest rebooted (vm_pid={new_pid:?}, reboots={vm_reboots})"),
                                    true,
                                );
                                notify_running_status(&sd_notify, &spec, &vnc_mgr, &rdp_mgr);
                                let msg = format!(
                                    "rebooted (vm_pid={})",
                                    new_pid.map_or_else(|| "-".into(), |p| p.to_string())
                                );
                                drain_reboot_waiters(&mut reboot_waiters, Ok(msg));
                            }
                            Err(err) => {
                                let err_msg = format!("{err:#}");
                                sink.emit("vvv", &format!("failed to respawn guest VM: {err_msg}"), true);
                                drain_reboot_waiters(&mut reboot_waiters, Err(err_msg));
                                break;
                            }
                        }
                    }
                    LifecycleAction::Running => {
                        if matches!(status.code(), Some(CROSVM_EXIT_RESET | CROSVM_EXIT_WATCHDOG_RESET)) {
                            let delay = compute_vm_restart_delay(vm_booted_at.elapsed(), &mut vm_restarts);
                            if delay.is_zero() {
                                sink.emit(
                                    "vvv",
                                    &format!("guest requested reset ({status}); respawning VM"),
                                    true,
                                );
                                match respawn_guest_stack(&guest_ctx, &mut gpu_slot, &mut net_slot, &mut console_vu_slot).await {
                                    Ok(child) => {
                                        let new_pid = child.id();
                                        crosvm_slot = Some(child);
                                        vm_booted_at = Instant::now();
                                        vm_reboots = vm_reboots.saturating_add(1);
                                        sink.emit(
                                            "vvv",
                                            &format!("guest rebooted (vm_pid={new_pid:?}, reboots={vm_reboots})"),
                                            true,
                                        );
                                        notify_running_status(&sd_notify, &spec, &vnc_mgr, &rdp_mgr);
                                    }
                                    Err(err) => {
                                        sink.emit("vvv", &format!("failed to respawn guest VM: {err:#}"), true);
                                        break;
                                    }
                                }
                            } else {
                                sink.emit(
                                    "vvv",
                                    &format!(
                                        "guest requested reset ({status}); respawning VM in {}ms",
                                        delay.as_millis()
                                    ),
                                    true,
                                );
                                vm_restart_at = Some(tokio::time::Instant::now() + delay);
                                if let Some(sd) = &sd_notify {
                                    sd.notify_status("rebooting guest...");
                                }
                            }
                        } else {
                            sink.emit("vvv", &format!("guest VM exited ({status})"), true);
                            break;
                        }
                    }
                }
            }
            status = async {
                match &mut gpu_slot {
                    Some(g) => g.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                gpu_slot = None;
                if !lifecycle.is_stopping() {
                    sink.emit(
                        "vvv",
                        &format!("vvv-gpu exited unexpectedly ({status:?}); respawning vvv-gpu and guest VM"),
                        true,
                    );
                    if crosvm_slot.is_some() {
                        if !apple {
                            let _ = Command::new(&crosvm_bin).arg("stop").arg(&crosvm_sock).status().await;
                        }
                        terminate_child(&mut crosvm_slot, Duration::from_secs(2)).await;
                    }
                    if matches!(lifecycle, LifecycleAction::Rebooting { .. }) {
                        lifecycle = LifecycleAction::Running;
                        stage_deadline = None;
                    }
                    let delay = compute_vm_restart_delay(vm_booted_at.elapsed(), &mut vm_restarts);
                    vm_restart_at = Some(tokio::time::Instant::now() + delay);
                    if let Some(sd) = &sd_notify {
                        sd.notify_status("recovering vvv-gpu...");
                    }
                }
            }
            _ = async {
                match &mut bridge_slot {
                    Some(b) => { let _ = b.wait().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                bridge_slot = None;
                if !lifecycle.is_stopping() {
                    sink.emit("vvv", "vvv-bridge exited unexpectedly; stopping VM", true);
                    drain_reboot_waiters(&mut reboot_waiters, Err("vvv-bridge exited unexpectedly".into()));
                    vm_restart_at = None;
                    lifecycle = LifecycleAction::Stopping { stage: 2 };
                    if let Some(sd) = &sd_notify {
                        sd.notify_stopping("Shutting down guest...");
                    }
                    if let Some(crosvm_child) = crosvm_slot.as_mut() {
                        stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                        if !apple {
                            let _ = Command::new(&crosvm_bin).arg("stop").arg(&crosvm_sock).status().await;
                        }
                        send_signal(crosvm_child.id(), libc::SIGTERM);
                    } else {
                        break;
                    }
                }
            }
            status = async {
                match &mut vnc_mgr.child {
                    Some(c) => c.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                vnc_mgr.child = None;
                if !lifecycle.is_stopping() && vnc_mgr.desired {
                    vnc_mgr.restarts = vnc_mgr.restarts.saturating_add(1);
                    let delay = Duration::from_millis((500u64 << vnc_mgr.restarts.min(4)).min(5000));
                    sink.emit("vvv", &format!("vvv-vnc exited ({status:?}); restarting in {}ms", delay.as_millis()), true);
                    vnc_mgr.restart_at = Some(tokio::time::Instant::now() + delay);
                }
            }
            status = async {
                match &mut rdp_mgr.child {
                    Some(c) => c.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                rdp_mgr.child = None;
                if !lifecycle.is_stopping() && rdp_mgr.desired {
                    rdp_mgr.restarts = rdp_mgr.restarts.saturating_add(1);
                    let delay = Duration::from_millis((500u64 << rdp_mgr.restarts.min(4)).min(5000));
                    sink.emit("vvv", &format!("vvv-rdp exited ({status:?}); restarting in {}ms", delay.as_millis()), true);
                    rdp_mgr.restart_at = Some(tokio::time::Instant::now() + delay);
                }
            }
            _ = async {
                if let Some(at) = next_restart {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                let now = tokio::time::Instant::now();
                for mgr in [&mut vnc_mgr, &mut rdp_mgr] {
                    if mgr.restart_at.is_some_and(|t| now >= t) {
                        mgr.restart_at = None;
                        if !lifecycle.is_stopping() && mgr.desired {
                            if let Some(bin) = mgr.bin.clone() {
                                match spawn_streamer_process(mgr.kind, &bin, session_dir, &spec, &logs_dir, &sink) {
                                    Ok(c) => mgr.child = Some(c),
                                    Err(err) => {
                                        sink.emit("vvv", &format!("failed to restart {}: {err:#}", mgr.kind.as_str()), true);
                                        mgr.restart_at = Some(now + Duration::from_secs(5));
                                    }
                                }
                            }
                        }
                    }
                }
                if vm_restart_at.is_some_and(|t| now >= t) {
                    vm_restart_at = None;
                    if !lifecycle.is_stopping() && crosvm_slot.is_none() {
                        match respawn_guest_stack(&guest_ctx, &mut gpu_slot, &mut net_slot, &mut console_vu_slot).await {
                            Ok(child) => {
                                let new_pid = child.id();
                                crosvm_slot = Some(child);
                                vm_booted_at = Instant::now();
                                vm_reboots = vm_reboots.saturating_add(1);
                                sink.emit(
                                    "vvv",
                                    &format!("guest rebooted (vm_pid={new_pid:?}, reboots={vm_reboots})"),
                                    true,
                                );
                                notify_running_status(&sd_notify, &spec, &vnc_mgr, &rdp_mgr);
                                let msg = format!(
                                    "rebooted (vm_pid={})",
                                    new_pid.map_or_else(|| "-".into(), |p| p.to_string())
                                );
                                drain_reboot_waiters(&mut reboot_waiters, Ok(msg));
                            }
                            Err(err) => {
                                let err_msg = format!("{err:#}");
                                sink.emit("vvv", &format!("failed to respawn guest VM: {err_msg}"), true);
                                drain_reboot_waiters(&mut reboot_waiters, Err(err_msg));
                                break;
                            }
                        }
                    }
                }
            }
            _ = async {
                if let Some(dl) = stage_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(crosvm_child) = crosvm_slot.as_mut() {
                    let cur_stage = lifecycle.stage();
                    if cur_stage == 1 {
                        let reason = if matches!(lifecycle, LifecycleAction::Rebooting { .. }) {
                            "graceful reboot poweroff timed out; requesting crosvm stop"
                        } else {
                            "graceful poweroff timed out; requesting crosvm stop"
                        };
                        lifecycle = match lifecycle {
                            LifecycleAction::Rebooting { .. } => LifecycleAction::Rebooting { stage: 2 },
                            _ => LifecycleAction::Stopping { stage: 2 },
                        };
                        stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                        sink.emit("vvv", reason, true);
                        if !apple {
                            let _ = Command::new(&crosvm_bin).arg("stop").arg(&crosvm_sock).status().await;
                        }
                        send_signal(crosvm_child.id(), libc::SIGTERM);
                    } else if cur_stage >= 2 {
                        lifecycle = match lifecycle {
                            LifecycleAction::Rebooting { .. } => LifecycleAction::Rebooting { stage: 3 },
                            _ => LifecycleAction::Stopping { stage: 3 },
                        };
                        sink.emit("vvv", "crosvm stop timed out; sending SIGKILL", true);
                        let _ = crosvm_child.kill().await;
                        stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    } else {
                        stage_deadline = None;
                    }
                } else {
                    stage_deadline = None;
                }
            }
            _ = sigint.recv() => {
                drain_reboot_waiters(&mut reboot_waiters, Err("aborted by session stop".into()));
                vm_restart_at = None;
                if !lifecycle.is_stopping()
                    && let Some(sd) = &sd_notify
                {
                    sd.notify_stopping("Shutting down guest...");
                }
                let Some(crosvm_child) = crosvm_slot.as_mut() else {
                    break;
                };
                advance_stop_shutdown(
                    &mut lifecycle,
                    &mut stage_deadline,
                    DEFAULT_GRACEFUL_TIMEOUT_SECS,
                    &bridge_slot,
                    (!apple).then_some(crosvm_bin.as_path()),
                    &crosvm_sock,
                    crosvm_child,
                    &sink,
                ).await;
            }
            _ = sigterm.recv() => {
                drain_reboot_waiters(&mut reboot_waiters, Err("aborted by session stop".into()));
                vm_restart_at = None;
                if !lifecycle.is_stopping()
                    && let Some(sd) = &sd_notify
                {
                    sd.notify_stopping("Shutting down guest...");
                }
                let Some(crosvm_child) = crosvm_slot.as_mut() else {
                    break;
                };
                advance_stop_shutdown(
                    &mut lifecycle,
                    &mut stage_deadline,
                    DEFAULT_GRACEFUL_TIMEOUT_SECS,
                    &bridge_slot,
                    (!apple).then_some(crosvm_bin.as_path()),
                    &crosvm_sock,
                    crosvm_child,
                    &sink,
                ).await;
            }
            accepted = control_listener.accept() => {
                if let Ok((mut stream, _)) = accepted {
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        match ControlCommand::decode_line(&line) {
                            Ok(ControlCommand::Status) => {
                                let lines = format_status_lines(
                                    &spec,
                                    crosvm_slot.as_ref().and_then(Child::id),
                                    bridge_slot.as_ref().and_then(Child::id),
                                    gpu_slot.as_ref().and_then(Child::id),
                                    &vnc_mgr,
                                    &rdp_mgr,
                                    lifecycle,
                                    crosvm_slot.is_some(),
                                    started_at.elapsed().as_secs(),
                                );
                                let _ = stream.write_all(ControlReply::ok(lines).encode().as_bytes()).await;
                            }
                            Ok(ControlCommand::Stop { timeout_secs }) => {
                                drain_reboot_waiters(&mut reboot_waiters, Err("aborted by session stop".into()));
                                vm_restart_at = None;
                                if !lifecycle.is_stopping() {
                                    if let Some(sd) = &sd_notify {
                                        sd.notify_stopping("Shutting down guest...");
                                    }
                                    match lifecycle {
                                        LifecycleAction::Rebooting { stage } => {
                                            lifecycle = LifecycleAction::Stopping { stage };
                                            let cap = tokio::time::Instant::now() + Duration::from_secs(timeout_secs.max(1));
                                            if let Some(dl) = stage_deadline {
                                                if cap < dl {
                                                    stage_deadline = Some(cap);
                                                }
                                            } else {
                                                stage_deadline = Some(cap);
                                            }
                                            if crosvm_slot.is_none() {
                                                let (tx, rx) = oneshot::channel();
                                                stop_waiters.push(tx);
                                                tokio::spawn(async move {
                                                    let _ = rx.await;
                                                    let reply = ControlReply::ok(vec!["stopped".into()]);
                                                    let _ = stream.write_all(reply.encode().as_bytes()).await;
                                                });
                                                break;
                                            }
                                        }
                                        LifecycleAction::Running => {
                                            let Some(crosvm_child) = crosvm_slot.as_mut() else {
                                                let (tx, rx) = oneshot::channel();
                                                stop_waiters.push(tx);
                                                tokio::spawn(async move {
                                                    let _ = rx.await;
                                                    let reply = ControlReply::ok(vec!["stopped".into()]);
                                                    let _ = stream.write_all(reply.encode().as_bytes()).await;
                                                });
                                                break;
                                            };
                                            advance_stop_shutdown(
                                                &mut lifecycle,
                                                &mut stage_deadline,
                                                timeout_secs.max(1),
                                                &bridge_slot,
                                                (!apple).then_some(crosvm_bin.as_path()),
                                                &crosvm_sock,
                                                crosvm_child,
                                                &sink,
                                            ).await;
                                        }
                                        LifecycleAction::Stopping { .. } => {}
                                    }
                                }
                                let (tx, rx) = oneshot::channel();
                                stop_waiters.push(tx);
                                tokio::spawn(async move {
                                    let _ = rx.await;
                                    let reply = ControlReply::ok(vec!["stopped".into()]);
                                    let _ = stream.write_all(reply.encode().as_bytes()).await;
                                });
                            }
                            Ok(ControlCommand::Reboot { timeout_secs }) => {
                                if lifecycle.is_stopping() {
                                    let _ = stream
                                        .write_all(ControlReply::err("session is already stopping").encode().as_bytes())
                                        .await;
                                } else if crosvm_slot.is_none() {
                                    vm_restart_at = None;
                                    vm_restarts = 0;
                                    match respawn_guest_stack(&guest_ctx, &mut gpu_slot, &mut net_slot, &mut console_vu_slot).await {
                                        Ok(child) => {
                                            let new_pid = child.id();
                                            crosvm_slot = Some(child);
                                            vm_booted_at = Instant::now();
                                            vm_reboots = vm_reboots.saturating_add(1);
                                            sink.emit(
                                                "vvv",
                                                &format!("guest rebooted (vm_pid={new_pid:?}, reboots={vm_reboots})"),
                                                true,
                                            );
                                            notify_running_status(&sd_notify, &spec, &vnc_mgr, &rdp_mgr);
                                            let msg = format!(
                                                "rebooted (vm_pid={})",
                                                new_pid.map_or_else(|| "-".into(), |p| p.to_string())
                                            );
                                            drain_reboot_waiters(&mut reboot_waiters, Ok(msg.clone()));
                                            let _ = stream
                                                .write_all(ControlReply::ok(vec![msg]).encode().as_bytes())
                                                .await;
                                        }
                                        Err(err) => {
                                            let err_msg = format!("{err:#}");
                                            sink.emit("vvv", &format!("failed to respawn guest VM: {err_msg}"), true);
                                            drain_reboot_waiters(&mut reboot_waiters, Err(err_msg.clone()));
                                            let _ = stream
                                                .write_all(ControlReply::err(err_msg).encode().as_bytes())
                                                .await;
                                            break;
                                        }
                                    }
                                } else {
                                    if matches!(lifecycle, LifecycleAction::Running) {
                                        if let Some(sd) = &sd_notify {
                                            sd.notify_status("Rebooting guest...");
                                        }
                                        let crosvm_child = crosvm_slot.as_mut().unwrap();
                                        initiate_graceful_phase(
                                            &mut lifecycle,
                                            true,
                                            &mut stage_deadline,
                                            timeout_secs.max(1),
                                            &bridge_slot,
                                            (!apple).then_some(crosvm_bin.as_path()),
                                            &crosvm_sock,
                                            crosvm_child,
                                            &sink,
                                        ).await;
                                    }
                                    let (tx, rx) = oneshot::channel();
                                    reboot_waiters.push(tx);
                                    tokio::spawn(async move {
                                        let reply = match rx.await {
                                            Ok(Ok(msg)) => ControlReply::ok(vec![msg]),
                                            Ok(Err(err)) => ControlReply::err(err),
                                            Err(_) => ControlReply::err("supervisor stopped before reboot completed"),
                                        };
                                        let _ = stream.write_all(reply.encode().as_bytes()).await;
                                    });
                                }
                            }
                            Ok(ControlCommand::Streamer { action, target }) => {
                                let reply = handle_streamer_cmd(
                                    action,
                                    target,
                                    workspace,
                                    session_dir,
                                    &spec,
                                    &logs_dir,
                                    &sink,
                                    &mut vnc_mgr,
                                    &mut rdp_mgr,
                                ).await;
                                if action != StreamerAction::Status {
                                    notify_running_status(&sd_notify, &spec, &vnc_mgr, &rdp_mgr);
                                }
                                let _ = stream.write_all(reply.encode().as_bytes()).await;
                            }
                            Err(err) => {
                                let _ = stream.write_all(ControlReply::err(err.to_string()).encode().as_bytes()).await;
                            }
                        }
                    }
                }
            }
        }
    }

    drain_reboot_waiters(&mut reboot_waiters, Err("session stopped".into()));
    terminate_child(&mut crosvm_slot, Duration::from_secs(2)).await;
    terminate_child(&mut vnc_mgr.child, Duration::from_secs(2)).await;
    terminate_child(&mut rdp_mgr.child, Duration::from_secs(2)).await;
    terminate_child(&mut gpu_slot, Duration::from_secs(2)).await;
    terminate_child(&mut bridge_slot, Duration::from_secs(2)).await;
    terminate_child(&mut console_vu_slot, Duration::from_secs(2)).await;
    terminate_child(&mut net_slot, Duration::from_secs(2)).await;

    for stale in [
        &control_sock,
        &crosvm_sock,
        &console_vu_sock,
        &net_sock,
    ] {
        let _ = fs::remove_file(stale);
    }

    drop(lock);
    for tx in stop_waiters {
        let _ = tx.send(());
    }
    // Yield briefly so any pending `STOP` RPC task flushes its reply before runtime teardown.
    tokio::time::sleep(Duration::from_millis(20)).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn initiate_graceful_phase(
    lifecycle: &mut LifecycleAction,
    is_reboot: bool,
    stage_deadline: &mut Option<tokio::time::Instant>,
    graceful_secs: u64,
    bridge_slot: &Option<Child>,
    crosvm_bin: Option<&Path>,
    crosvm_sock: &Path,
    crosvm_child: &mut Child,
    sink: &LogSink,
) {
    let make_stage = |stage| {
        if is_reboot {
            LifecycleAction::Rebooting { stage }
        } else {
            LifecycleAction::Stopping { stage }
        }
    };
    if crosvm_bin.is_some()
        && let Some(bridge) = bridge_slot
        && bridge.id().is_some()
    {
        *lifecycle = make_stage(1);
        *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(graceful_secs));
        let action_label = if is_reboot { "reboot" } else { "shutdown" };
        sink.emit(
            "vvv",
            &format!("initiating graceful guest {action_label} ({graceful_secs}s timeout)"),
            true,
        );
        send_signal(bridge.id(), libc::SIGUSR1);
        return;
    }
    *lifecycle = make_stage(2);
    *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
    if let Some(bin) = crosvm_bin {
        let _ = Command::new(bin).arg("stop").arg(crosvm_sock).status().await;
    }
    send_signal(crosvm_child.id(), libc::SIGTERM);
}

#[allow(clippy::too_many_arguments)]
async fn advance_stop_shutdown(
    lifecycle: &mut LifecycleAction,
    stage_deadline: &mut Option<tokio::time::Instant>,
    graceful_secs: u64,
    bridge_slot: &Option<Child>,
    crosvm_bin: Option<&Path>,
    crosvm_sock: &Path,
    crosvm_child: &mut Child,
    sink: &LogSink,
) {
    let stage = lifecycle.stage();
    if stage == 0 {
        initiate_graceful_phase(
            lifecycle,
            false,
            stage_deadline,
            graceful_secs,
            bridge_slot,
            crosvm_bin,
            crosvm_sock,
            crosvm_child,
            sink,
        )
        .await;
    } else if stage == 1 {
        *lifecycle = LifecycleAction::Stopping { stage: 2 };
        *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
        sink.emit("vvv", "escalating shutdown to crosvm stop", true);
        if let Some(bin) = crosvm_bin {
            let _ = Command::new(bin).arg("stop").arg(crosvm_sock).status().await;
        }
        send_signal(crosvm_child.id(), libc::SIGTERM);
    } else {
        *lifecycle = LifecycleAction::Stopping { stage: 3 };
        let _ = crosvm_child.kill().await;
    }
}

#[allow(clippy::too_many_arguments)]
fn format_status_lines(
    spec: &SessionSpec,
    vm_pid: Option<u32>,
    bridge_pid: Option<u32>,
    gpu_pid: Option<u32>,
    vnc: &ManagedStreamer,
    rdp: &ManagedStreamer,
    lifecycle: LifecycleAction,
    vm_running: bool,
    uptime_secs: u64,
) -> Vec<String> {
    let vm_state = match lifecycle {
        LifecycleAction::Stopping { .. } => "stopping",
        LifecycleAction::Rebooting { .. } => "rebooting",
        LifecycleAction::Running if !vm_running => "rebooting",
        LifecycleAction::Running => "running",
    };
    let vram_suffix = spec
        .vram_mib
        .map(|v| format!(" vram_mib={v}"))
        .unwrap_or_default();
    vec![
        format!(
            "session={} state={vm_state} uptime={uptime_secs}s cpus={} mem_mib={}{vram_suffix} shm={} hugepages_requested={}",
            spec.name, spec.cpus, spec.mem_mib, spec.shm, spec.hugepages
        ),
        format!(
            "vm_pid={} bridge_pid={} gpu_pid={}",
            vm_pid.map_or_else(|| "-".into(), |p| p.to_string()),
            bridge_pid.map_or_else(|| "-".into(), |p| p.to_string()),
            gpu_pid.map_or_else(|| "-".into(), |p| p.to_string()),
        ),
        format!(
            "vnc={} pid={} listen={} media_port={}",
            vnc.state_label(),
            vnc.pid().map_or_else(|| "-".into(), |p| p.to_string()),
            spec.vnc.listen,
            spec.vnc.media_port
        ),
        format!(
            "rdp={} pid={} listen={}",
            rdp.state_label(),
            rdp.pid().map_or_else(|| "-".into(), |p| p.to_string()),
            spec.rdp.listen
        ),
    ]
}

#[allow(clippy::too_many_arguments)]
async fn handle_streamer_cmd(
    action: StreamerAction,
    target: Option<StreamerName>,
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
    logs_dir: &Path,
    sink: &LogSink,
    vnc: &mut ManagedStreamer,
    rdp: &mut ManagedStreamer,
) -> ControlReply {
    if action == StreamerAction::Status {
        let mut lines = Vec::new();
        if matches!(target, None | Some(StreamerName::Vnc)) {
            lines.push(format!(
                "vnc={} pid={} listen={} media_port={}",
                vnc.state_label(),
                vnc.pid().map_or_else(|| "-".into(), |p| p.to_string()),
                spec.vnc.listen,
                spec.vnc.media_port
            ));
        }
        if matches!(target, None | Some(StreamerName::Rdp)) {
            lines.push(format!(
                "rdp={} pid={} listen={}",
                rdp.state_label(),
                rdp.pid().map_or_else(|| "-".into(), |p| p.to_string()),
                spec.rdp.listen
            ));
        }
        return ControlReply::ok(lines);
    }

    let mut msgs = Vec::new();
    for kind in [StreamerName::Vnc, StreamerName::Rdp] {
        if target.is_some_and(|t| t != kind) {
            continue;
        }
        let mgr = match kind {
            StreamerName::Vnc => &mut *vnc,
            StreamerName::Rdp => &mut *rdp,
        };
        match action {
            StreamerAction::Stop => {
                mgr.desired = false;
                mgr.restart_at = None;
                terminate_child(&mut mgr.child, Duration::from_secs(2)).await;
                msgs.push(format!("{}: stopped", kind.as_str()));
            }
            StreamerAction::Start => {
                mgr.desired = true;
                mgr.restart_at = None;
                if mgr.child.is_none() {
                    if mgr.bin.is_none() {
                        mgr.bin = match kind {
                            StreamerName::Vnc => find_vnc(workspace).ok(),
                            StreamerName::Rdp => find_rdp(workspace).ok(),
                        };
                    }
                    let Some(bin) = mgr.bin.clone() else {
                        return ControlReply::err(format!("missing {} binary", kind.as_str()));
                    };
                    match spawn_streamer_process(kind, &bin, session_dir, spec, logs_dir, sink) {
                        Ok(c) => {
                            let pid = c.id().unwrap_or(0);
                            mgr.child = Some(c);
                            msgs.push(format!("{}: started (pid {pid})", kind.as_str()));
                        }
                        Err(err) => return ControlReply::err(format!("{err:#}")),
                    }
                } else {
                    msgs.push(format!("{}: already running", kind.as_str()));
                }
            }
            StreamerAction::Restart => {
                mgr.desired = true;
                mgr.restart_at = None;
                terminate_child(&mut mgr.child, Duration::from_secs(2)).await;
                if mgr.bin.is_none() {
                    mgr.bin = match kind {
                        StreamerName::Vnc => find_vnc(workspace).ok(),
                        StreamerName::Rdp => find_rdp(workspace).ok(),
                    };
                }
                let Some(bin) = mgr.bin.clone() else {
                    return ControlReply::err(format!("missing {} binary", kind.as_str()));
                };
                match spawn_streamer_process(kind, &bin, session_dir, spec, logs_dir, sink) {
                    Ok(c) => {
                        let pid = c.id().unwrap_or(0);
                        mgr.child = Some(c);
                        msgs.push(format!("{}: restarted (pid {pid})", kind.as_str()));
                    }
                    Err(err) => return ControlReply::err(format!("{err:#}")),
                }
            }
            StreamerAction::Status => unreachable!(),
        }
    }
    ControlReply::ok(msgs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::send_control,
        spec::{AutoBool, StreamerSelection},
    };
    use std::os::unix::fs::PermissionsExt;

    fn parse_kv(lines: &[String], key: &str) -> Option<String> {
        lines.iter().find_map(|line| {
            line.split_whitespace()
                .find_map(|tok| tok.strip_prefix(key)?.strip_prefix('=').map(str::to_owned))
        })
    }

    #[tokio::test]
    async fn vmapple_readiness_requires_positive_acknowledgement() -> Result<()> {
        for (payload, expected) in [("", false), ("0", false), ("1", true)] {
            let (rx, tx) = create_cloexec_pipe()?;
            File::from(tx).write_all(payload.as_bytes())?;
            assert_eq!(wait_for_vmapple(rx).await.is_ok(), expected);
        }
        Ok(())
    }

    #[test]
    fn vm_restart_backoff_allows_immediate_first_reboot_and_throttles_storms() {
        let mut restarts = 0;
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::ZERO
        );
        assert_eq!(restarts, 1);

        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(250)
        );
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(500)
        );
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(1000)
        );
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(2000)
        );
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(4000)
        );
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(1), &mut restarts),
            Duration::from_millis(5000)
        );

        // Running >= VM_STABLE_UPTIME resets consecutive fast restarts.
        assert_eq!(
            compute_vm_restart_delay(VM_STABLE_UPTIME, &mut restarts),
            Duration::ZERO
        );
        assert_eq!(restarts, 0);
        assert_eq!(
            compute_vm_restart_delay(Duration::from_secs(2), &mut restarts),
            Duration::ZERO
        );
        assert_eq!(restarts, 1);
    }

    #[tokio::test]
    async fn supervisor_respawns_on_guest_reset_and_handles_in_place_reboot_rpc() -> Result<()> {
        let tmp = env::temp_dir().join(format!("vvv-sup-reboot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        let session_dir = tmp.join("sess");
        fs::create_dir_all(&session_dir)?;
        let kernel = tmp.join("vmlinux");
        let disk = tmp.join("root.img");
        fs::write(&kernel, b"kernel")?;
        fs::write(&disk, b"disk")?;

        let mock_bridge = tmp.join("mock-bridge.py");
        fs::write(
            &mock_bridge,
            r#"#!/usr/bin/env python3
import os, signal, sys, time

session_dir = sys.argv[1]
assert "--persistent" in sys.argv, f"expected --persistent in {sys.argv}"
ready_fd = int(sys.argv[sys.argv.index("--ready-fd") + 1])
os.write(ready_fd, b"1\n")
os.close(ready_fd)

running = True
def on_stop(_sig, _frame):
    global running
    running = False

def on_power(_sig, _frame):
    with open(os.path.join(session_dir, "mock_power_events"), "a") as f:
        f.write("SIGUSR1\n")
    with open(os.path.join(session_dir, "mock_poweroff"), "w") as f:
        f.write("1\n")

signal.signal(signal.SIGTERM, on_stop)
signal.signal(signal.SIGINT, on_stop)
signal.signal(signal.SIGUSR1, on_power)

while running:
    time.sleep(0.02)
"#,
        )?;
        fs::set_permissions(&mock_bridge, fs::Permissions::from_mode(0o755))?;

        let mock_gpu = tmp.join("mock-gpu.py");
        fs::write(
            &mock_gpu,
            r#"#!/usr/bin/env python3
import os, signal, sys, time

session_dir = sys.argv[1]
assert "--persistent" in sys.argv, f"expected --persistent in {sys.argv}"
with open(os.path.join(session_dir, "mock_gpu_pids"), "a") as f:
    f.write(f"{os.getpid()}\n")
ready_fd = int(sys.argv[sys.argv.index("--ready-fd") + 1])
os.write(ready_fd, b"1\n")
os.close(ready_fd)

running = True
def on_stop(_sig, _frame):
    global running
    running = False

signal.signal(signal.SIGTERM, on_stop)
signal.signal(signal.SIGINT, on_stop)

while running:
    time.sleep(0.02)
"#,
        )?;
        fs::set_permissions(&mock_gpu, fs::Permissions::from_mode(0o755))?;

        let mock_crosvm = tmp.join("mock-crosvm.py");
        fs::write(
            &mock_crosvm,
            r#"#!/usr/bin/env python3
import os, signal, socket, sys, time

args = sys.argv[1:]
extended_status = False
if args and args[0] == "--extended-status":
    extended_status = True
    args = args[1:]
cmd = args[0]
if cmd == "device" and len(args) > 1 and args[1] == "console":
    sock_path = args[args.index("--socket-path") + 1]
    session_dir = os.path.dirname(sock_path)
    with open(os.path.join(session_dir, "mock_console_pids"), "a") as f:
        f.write(f"{os.getpid()}\n")
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(1)
    running = True
    def on_term(_s, _f):
        global running
        running = False
    signal.signal(signal.SIGTERM, on_term)
    while running:
        time.sleep(0.02)
    srv.close()
    sys.exit(0)

if cmd == "run":
    if not extended_status:
        sys.exit(99)
    crosvm_sock = args[args.index("--socket") + 1]
    session_dir = os.path.dirname(crosvm_sock)
    with open(crosvm_sock, "w") as f:
        f.write("sock")
    count_path = os.path.join(session_dir, "mock_boot_count")
    try:
        with open(count_path) as f:
            boot_num = int(f.read().strip()) + 1
    except FileNotFoundError:
        boot_num = 1
    with open(count_path, "w") as f:
        f.write(str(boot_num))
    with open(os.path.join(session_dir, "mock_boots.log"), "a") as f:
        f.write(f"{boot_num} {os.getpid()} hugepages={args.count('--hugepages')}\n")
    if boot_num == 1:
        time.sleep(0.05)
        sys.exit(32)
    running = True
    def on_term(_s, _f):
        global running
        running = False
    signal.signal(signal.SIGTERM, on_term)
    poweroff_path = os.path.join(session_dir, "mock_poweroff")
    while running:
        if os.path.exists(poweroff_path):
            try:
                os.unlink(poweroff_path)
            except FileNotFoundError:
                pass
            sys.exit(0)
        time.sleep(0.02)
    sys.exit(0)

if cmd == "stop":
    sys.exit(0)

sys.exit(1)
"#,
        )?;
        fs::set_permissions(&mock_crosvm, fs::Permissions::from_mode(0o755))?;

        let mut spec = SessionSpec::for_custom("mock", kernel, disk, None);
        spec.hugepages = true;
        spec.net.enabled = false;
        spec.rtc = AutoBool::Off;
        spec.apply_streamers(StreamerSelection::None);

        let opts = SupervisorOptions {
            check_kvm: false,
            crosvm_bin: Some(mock_crosvm),
            bridge_bin: Some(mock_bridge),
            gpu_bin: Some(mock_gpu),
        };
        let ws_clone = tmp.clone();
        let sdir_clone = session_dir.clone();
        let sup_task = tokio::spawn(async move {
            run_supervisor_inner(&ws_clone, &sdir_clone, spec, opts).await
        });

        // 1. Wait for Boot 1 (exit 32) to respawn automatically into Boot 2.
        let deadline = Instant::now() + Duration::from_secs(5);
        let (bridge_pid, boot2_pid) = loop {
            if Instant::now() >= deadline {
                panic!("timed out waiting for guest boot 2");
            }
            let boots = fs::read_to_string(session_dir.join("mock_boots.log")).unwrap_or_default();
            if boots.lines().count() >= 2 {
                let sdir = session_dir.clone();
                if let Ok(rep) = tokio::task::spawn_blocking(move || {
                    send_control(&sdir, &ControlCommand::Status, Duration::from_secs(2))
                })
                .await?
                && rep.ok
                && parse_kv(&rep.lines, "state").as_deref() == Some("running")
                && let (Some(bp), Some(vp)) =
                    (parse_kv(&rep.lines, "bridge_pid"), parse_kv(&rep.lines, "vm_pid"))
                && vp != "-"
                {
                    let expected_boot2 = boots.lines().nth(1).unwrap().split_whitespace().nth(1).unwrap();
                    if vp == expected_boot2 {
                        break (bp, vp);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        };

        let boots = fs::read_to_string(session_dir.join("mock_boots.log"))?;
        let boot1_pid = boots.lines().next().unwrap().split_whitespace().nth(1).unwrap();
        assert_ne!(boot1_pid, boot2_pid);
        let console_pids = fs::read_to_string(session_dir.join("mock_console_pids"))?;
        assert_eq!(console_pids.lines().count(), 2);

        // 2. Host-initiated in-place reboot via ControlCommand::Reboot.
        let sdir = session_dir.clone();
        let reboot_rep = tokio::task::spawn_blocking(move || {
            send_control(
                &sdir,
                &ControlCommand::Reboot { timeout_secs: 5 },
                Duration::from_secs(8),
            )
        })
        .await??;
        assert!(reboot_rep.ok, "reboot failed: {:?}", reboot_rep.lines);
        assert!(
            reboot_rep.lines.join("\n").contains("rebooted (vm_pid="),
            "unexpected reboot reply: {:?}",
            reboot_rep.lines
        );

        let power_events = fs::read_to_string(session_dir.join("mock_power_events"))?;
        assert!(power_events.contains("SIGUSR1"));

        let sdir = session_dir.clone();
        let status_after = tokio::task::spawn_blocking(move || {
            send_control(&sdir, &ControlCommand::Status, Duration::from_secs(2))
        })
        .await??;
        assert!(status_after.ok);
        assert_eq!(
            parse_kv(&status_after.lines, "hugepages_requested").as_deref(),
            Some("true")
        );
        assert_eq!(parse_kv(&status_after.lines, "bridge_pid").as_deref(), Some(bridge_pid.as_str()));
        let boot3_pid = parse_kv(&status_after.lines, "vm_pid").unwrap();
        assert_ne!(boot3_pid, "-");
        assert_ne!(boot3_pid, boot2_pid);
        let boot3_deadline = Instant::now() + Duration::from_secs(5);
        let boots_after = loop {
            let content = fs::read_to_string(session_dir.join("mock_boots.log")).unwrap_or_default();
            if content.lines().count() >= 3 {
                break content;
            }
            assert!(
                Instant::now() < boot3_deadline,
                "timed out waiting for boot 3 log entry: {content:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(boots_after.lines().count(), 3);
        assert_eq!(
            boots_after.lines().nth(2).unwrap().split_whitespace().nth(1),
            Some(boot3_pid.as_str())
        );
        let console_pids_after = fs::read_to_string(session_dir.join("mock_console_pids"))?;
        assert_eq!(console_pids_after.lines().count(), 3);

        // 3. vvv-gpu crash recovery: killing gpu_pid respawns vvv-gpu and crosvm while bridge_pid stays alive.
        let old_gpu_pid: u32 = parse_kv(&status_after.lines, "gpu_pid")
            .expect("gpu_pid in status")
            .parse()
            .expect("numeric gpu_pid");
        // SAFETY: Sending SIGKILL to our own mock_gpu test subprocess.
        assert_eq!(unsafe { libc::kill(old_gpu_pid as libc::pid_t, libc::SIGKILL) }, 0);
        let recovery_deadline = Instant::now() + Duration::from_secs(5);
        let (new_gpu_pid, boot4_pid) = loop {
            if Instant::now() >= recovery_deadline {
                panic!("timed out waiting for vvv-gpu crash recovery into boot 4");
            }
            let content = fs::read_to_string(session_dir.join("mock_boots.log")).unwrap_or_default();
            if content.lines().count() >= 4 {
                let sdir = session_dir.clone();
                if let Ok(rep) = tokio::task::spawn_blocking(move || {
                    send_control(&sdir, &ControlCommand::Status, Duration::from_secs(2))
                })
                .await?
                    && rep.ok
                    && parse_kv(&rep.lines, "state").as_deref() == Some("running")
                    && let (Some(gp), Some(vp), Some(bp)) = (
                        parse_kv(&rep.lines, "gpu_pid"),
                        parse_kv(&rep.lines, "vm_pid"),
                        parse_kv(&rep.lines, "bridge_pid"),
                    )
                    && gp != "-"
                    && gp != old_gpu_pid.to_string()
                    && vp != "-"
                    && vp != boot3_pid
                {
                    assert_eq!(bp, bridge_pid, "vvv-bridge must stay alive across vvv-gpu crash");
                    break (gp, vp);
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        assert_ne!(new_gpu_pid, old_gpu_pid.to_string());
        assert_ne!(boot4_pid, boot3_pid);

        // 4. Cleanly stop session via ControlCommand::Stop.
        let sdir = session_dir.clone();
        let stop_rep = tokio::task::spawn_blocking(move || {
            send_control(
                &sdir,
                &ControlCommand::Stop { timeout_secs: 5 },
                Duration::from_secs(8),
            )
        })
        .await??;
        assert!(stop_rep.ok);
        sup_task.await??;

        let boots = fs::read_to_string(session_dir.join("mock_boots.log"))?;
        assert!(
            boots.lines().all(|line| line.ends_with(" hugepages=1")),
            "{boots}"
        );
        let _ = fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn ready_pipe_spawn_failure_does_not_leak_fds() -> Result<()> {
        let count_open_fds = || -> io::Result<usize> {
            Ok(fs::read_dir("/proc/self/fd")?.count())
        };
        let before = count_open_fds()?;
        let missing = Path::new("/nonexistent/vvv-missing-bridge-binary");
        const ATTEMPTS: usize = 64;
        for _ in 0..ATTEMPTS {
            let err = spawn_with_ready_pipe(std::process::Command::new(missing))
                .expect_err("spawning missing executable should fail");
            assert_eq!(err.kind(), io::ErrorKind::NotFound);
        }
        let after = count_open_fds()?;
        // Allow minor jitter from parallel test threads, while still catching any per-attempt leak.
        assert!(
            after <= before + 16,
            "open fd count grew after {ATTEMPTS} failed spawns: before={before}, after={after}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ready_pipe_signals_readiness_and_reports_eof_on_early_exit() -> Result<()> {
        // 1. Child writes readiness token to the inherited `--ready-fd` descriptor.
        let mut ok_cmd = std::process::Command::new("/bin/sh");
        ok_cmd
            .args(["-c", "printf ready > \"/proc/self/fd/$2\"", "_"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut ok_child, ok_rx) = spawn_with_ready_pipe(ok_cmd)?;
        let mut ok_async = tokio::fs::File::from_std(File::from(ok_rx));
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), ok_async.read(&mut buf)).await??;
        assert_eq!(&buf[..n], b"ready");
        let status = ok_child.wait().await?;
        assert!(status.success());

        // 2. Child exits without writing; parent dropped its write end so read hits prompt EOF.
        let mut eof_cmd = std::process::Command::new("/bin/sh");
        eof_cmd
            .args(["-c", "exit 0", "_"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut eof_child, eof_rx) = spawn_with_ready_pipe(eof_cmd)?;
        let mut eof_async = tokio::fs::File::from_std(File::from(eof_rx));
        let n = tokio::time::timeout(Duration::from_secs(2), eof_async.read(&mut buf)).await??;
        assert_eq!(n, 0, "expected immediate EOF when child exits without writing");
        let status = eof_child.wait().await?;
        assert!(status.success());
        Ok(())
    }
}
