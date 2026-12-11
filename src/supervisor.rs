//! Per-session rootless supervisor managing `passt`, `vvv-bridge`, `crosvm`, `vvv-vnc`, and `vvv-rdp`.
use crate::{
    control::{ControlCommand, ControlReply, StreamerAction, StreamerName},
    provision::{
        apply_cpu_affinity_current, ensure_private_dir, find_bridge, find_crosvm, find_rdp,
        find_vnc, prepare_session, resolve_passt, resolve_rtc_enabled,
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
        fd::{FromRawFd, OwnedFd, RawFd},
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
            if spec.vnc.apple_hdr {
                std_cmd.arg("--apple-hdr");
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

fn create_noncloexec_pipe() -> io::Result<(OwnedFd, RawFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // Mark read end CLOEXEC so child processes do not inherit it; keep write end open for bridge.
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    Ok((read_fd, fds[1]))
}

pub async fn run_supervisor(
    workspace: &Path,
    session_dir: &Path,
    spec: SessionSpec,
) -> Result<()> {
    let sd_notify = SdNotify::take_from_env();
    ensure_private_dir(session_dir)?;
    let lock = acquire_supervisor_lock(&session_dir.join("supervisor.lock"), &spec.name)?;

    // Validate `/dev/kvm` access early with an actionable error.
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("cannot open /dev/kvm read-write; ensure your user is in the 'kvm' group")?;

    let crosvm_bin = find_crosvm(workspace)?;
    let bridge_bin = find_bridge(workspace)?;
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
    for f in ["vm.log", "bridge.log", "passt.log", "vnc.log", "rdp.log", "session.log"] {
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
    let net_repair = session_dir.join("net.sock.repair");
    for stale in [
        &control_sock,
        &crosvm_sock,
        &console_vu_sock,
        &net_sock,
        &net_repair,
    ] {
        let _ = fs::remove_file(stale);
    }

    let control_listener = UnixListener::bind(&control_sock)
        .with_context(|| format!("binding {}", control_sock.display()))?;

    // 1. Optional unprivileged `passt --vhost-user` network backend
    let passt_bin = resolve_passt(workspace, spec.net.mode)?;
    let mut passt_child: Option<Child> = None;
    if let Some(pbin) = &passt_bin {
        let mut std_cmd = std::process::Command::new(pbin);
        std_cmd
            .args(["--vhost-user", "-f", "-q", "-e", "-s"])
            .arg(&net_sock)
            .args(["-P", "/dev/null", "-t"])
            .arg(spec.net.tcp_ports.as_deref().unwrap_or("none"))
            .arg("-u")
            .arg(spec.net.udp_ports.as_deref().unwrap_or("none"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_isolated_child(&mut std_cmd, None);
        let mut child = Command::from(std_cmd)
            .spawn()
            .with_context(|| format!("spawning {}", pbin.display()))?;
        pipe_child_output(
            &mut child,
            "passt",
            logs_dir.join("passt.log"),
            sink.clone(),
            false,
        )?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !net_sock.exists() {
            if let Some(status) = child.try_wait()? {
                bail!("passt exited early ({status}) before binding net.sock");
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = child.kill().await;
                bail!("timed out waiting for passt net.sock");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        passt_child = Some(child);
    }

    // 2. `vvv-bridge` with event-driven `--ready-fd`
    let (bridge_ready_rx, bridge_ready_wfd) = create_noncloexec_pipe()?;
    let mut bridge_std = std::process::Command::new(&bridge_bin);
    bridge_std.arg(session_dir);
    if spec.shm {
        bridge_std.arg("--shm");
    }
    bridge_std
        .arg("--ready-fd")
        .arg(bridge_ready_wfd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if env::var_os("VK_DRIVER_FILES").is_none()
        && Path::new("/usr/share/vulkan/icd.d/nvidia_icd.json").is_file()
    {
        bridge_std.env("VK_DRIVER_FILES", "/usr/share/vulkan/icd.d/nvidia_icd.json");
    }
    if env::var_os("NODEVICE_SELECT").is_none()
        && env::var_os("VK_LOADER_LAYERS_DISABLE").is_none()
    {
        bridge_std.env("NODEVICE_SELECT", "1");
    }
    configure_isolated_child(&mut bridge_std, None);
    let mut bridge_child = Command::from(bridge_std)
        .spawn()
        .with_context(|| format!("spawning {}", bridge_bin.display()))?;
    unsafe {
        libc::close(bridge_ready_wfd);
    }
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

    // 2b. `crosvm device console` multiport vhost-user backend for `com.redhat.spice.0`
    // (`--serial hardware=virtio-console` in crosvm only creates an unnamed single-port `/dev/hvc0`
    // console, which triggers guest `serial-getty@hvc0`; multiport vhost-user console exposes
    // `/dev/virtio-ports/com.redhat.spice.0` cleanly without an HVC TTY).
    let mut console_vu_std = std::process::Command::new(&crosvm_bin);
    console_vu_std
        .args(["device", "console", "--socket-path"])
        .arg(&console_vu_sock)
        .arg("--port")
        .arg(format!(
            "type=unix-stream,name=com.redhat.spice.0,path={},input-unix-stream",
            session_dir.join("vdagent.sock").display()
        ))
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
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !console_vu_sock.exists() {
            if let Some(status) = console_vu_child.try_wait()? {
                bail!("crosvm device console exited early ({status}) before binding console-vu.sock");
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = console_vu_child.kill().await;
                bail!("timed out waiting for console-vu.sock");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let mut console_vu_slot = Some(console_vu_child);

    // 3. `crosvm run --socket crosvm.sock`
    let rtc_enabled = resolve_rtc_enabled(&crosvm_bin, spec.rtc);
    let irqchip = match env::var("CROSVM_IRQCHIP") {
        Ok(val) if val.is_empty() => None,
        Ok(val) => Some(val),
        Err(_) if cfg!(target_arch = "aarch64") => Some("kernel[allow-vgic-its]".to_owned()),
        Err(_) => None,
    };
    let mut crosvm_std = std::process::Command::new(&crosvm_bin);
    crosvm_std
        .arg("run")
        .arg("--disable-sandbox")
        .arg("--socket")
        .arg(&crosvm_sock);
    if let Some(ic) = &irqchip {
        crosvm_std.arg("--irqchip").arg(ic);
    }
    crosvm_std
        .arg("--cpus")
        .arg(spec.cpus.to_string())
        .arg("--mem")
        .arg(spec.mem_mib.to_string())
        .arg("--block")
        .arg(&prepared.disk);
    for extra in &prepared.extra_disks {
        let mut arg = extra.path.to_string_lossy().into_owned();
        if extra.read_only {
            arg.push_str(",ro=true");
        }
        crosvm_std.arg("--block").arg(arg);
    }
    if let Some(initrd) = &prepared.initrd {
        crosvm_std.arg("--initrd").arg(initrd);
    }
    crosvm_std.arg("--vhost-user").arg(format!(
        "type=gpu,socket={},max-queue-size=256",
        session_dir.join("gpu.sock").display()
    ));
    if rtc_enabled {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=rtc,socket={},max-queue-size=64",
            session_dir.join("rtc.sock").display()
        ));
    }
    if spec.audio {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=sound,socket={},max-queue-size=256",
            session_dir.join("snd.sock").display()
        ));
    }
    if passt_child.is_some() {
        crosvm_std.arg("--vhost-user").arg(format!(
            "type=net,socket={},max-queue-size=1024",
            net_sock.display()
        ));
    }
    crosvm_std
        .arg("--input")
        .arg(format!(
            "keyboard[path={}]",
            session_dir.join("keyboard.sock").display()
        ))
        .arg("--input")
        .arg(format!(
            "custom[path={},config-path={}]",
            session_dir.join("mouse.sock").display(),
            prepared.tablet_cfg.display()
        ))
        .arg("--input")
        .arg(format!(
            "mouse[path={}]",
            session_dir.join("mouse-rel.sock").display()
        ))
        .arg("--input")
        .arg(format!(
            "multi-touch[path={},width=65535,height=65535]",
            session_dir.join("touch.sock").display()
        ));
    if spec.gamepad {
        crosvm_std.arg("--input").arg(format!(
            "custom[path={},config-path={}]",
            session_dir.join("gamepad.sock").display(),
            prepared.gamepad_cfg.display()
        ));
    }
    crosvm_std.arg("--vhost-user").arg(format!(
        "type=console,socket={},max-queue-size=256",
        console_vu_sock.display()
    ));
    let vm_log_out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join("vm.log"))
        .context("opening vm.log")?;
    let vm_log_err = vm_log_out.try_clone()?;
    crosvm_std
        .arg("-p")
        .arg(&prepared.cmdline)
        .arg(&prepared.kernel)
        .stdin(Stdio::null())
        .stdout(Stdio::from(vm_log_out))
        .stderr(Stdio::from(vm_log_err));
    configure_isolated_child(&mut crosvm_std, prepared.cpu_affinity.clone());
    let mut crosvm_child = Command::from(crosvm_std)
        .spawn()
        .with_context(|| format!("spawning {}", crosvm_bin.display()))?;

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
    sink.emit(
        "vvv",
        &format!(
            "session {:?} running (vm_pid={:?}, vnc={vnc_summary}, rdp={rdp_summary})",
            spec.name,
            crosvm_child.id(),
        ),
        true,
    );

    if let Some(sd) = &sd_notify {
        sd.notify_ready(&format!("running (vnc={vnc_summary}, rdp={rdp_summary})"));
    }

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut stop_waiters: Vec<oneshot::Sender<()>> = Vec::new();
    let mut shutdown_stage: u8 = 0;
    let mut stage_deadline: Option<tokio::time::Instant> = None;
    let mut bridge_slot = Some(bridge_child);

    loop {
        let next_restart = [vnc_mgr.restart_at, rdp_mgr.restart_at]
            .into_iter()
            .flatten()
            .min();

        tokio::select! {
            res = crosvm_child.wait() => {
                let status = res?;
                sink.emit("vvv", &format!("crosvm exited ({status})"), true);
                break;
            }
            _ = async {
                match &mut bridge_slot {
                    Some(b) => { let _ = b.wait().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                bridge_slot = None;
                if shutdown_stage == 0 {
                    sink.emit("vvv", "vvv-bridge exited unexpectedly; stopping VM", true);
                    shutdown_stage = 2;
                    stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                    let _ = Command::new(&crosvm_bin).arg("stop").arg(&crosvm_sock).status().await;
                    send_signal(crosvm_child.id(), libc::SIGTERM);
                }
            }
            status = async {
                match &mut vnc_mgr.child {
                    Some(c) => c.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                vnc_mgr.child = None;
                if shutdown_stage == 0 && vnc_mgr.desired {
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
                if shutdown_stage == 0 && rdp_mgr.desired {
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
                        if shutdown_stage == 0 && mgr.desired {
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
            }
            _ = async {
                if let Some(dl) = stage_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if shutdown_stage == 1 {
                    shutdown_stage = 2;
                    stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                    sink.emit("vvv", "graceful poweroff timed out; requesting crosvm stop", true);
                    let _ = Command::new(&crosvm_bin).arg("stop").arg(&crosvm_sock).status().await;
                    send_signal(crosvm_child.id(), libc::SIGTERM);
                } else if shutdown_stage >= 2 {
                    sink.emit("vvv", "crosvm stop timed out; sending SIGKILL", true);
                    let _ = crosvm_child.kill().await;
                    stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                }
            }
            _ = sigint.recv() => {
                if let Some(sd) = &sd_notify {
                    sd.notify_stopping("Shutting down guest...");
                }
                advance_shutdown(
                    &mut shutdown_stage,
                    &mut stage_deadline,
                    DEFAULT_GRACEFUL_TIMEOUT_SECS,
                    &bridge_slot,
                    &crosvm_bin,
                    &crosvm_sock,
                    &mut crosvm_child,
                    &sink,
                ).await;
            }
            _ = sigterm.recv() => {
                if let Some(sd) = &sd_notify {
                    sd.notify_stopping("Shutting down guest...");
                }
                advance_shutdown(
                    &mut shutdown_stage,
                    &mut stage_deadline,
                    DEFAULT_GRACEFUL_TIMEOUT_SECS,
                    &bridge_slot,
                    &crosvm_bin,
                    &crosvm_sock,
                    &mut crosvm_child,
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
                                    crosvm_child.id(),
                                    bridge_slot.as_ref().and_then(Child::id),
                                    &vnc_mgr,
                                    &rdp_mgr,
                                    shutdown_stage,
                                    started_at.elapsed().as_secs(),
                                );
                                let _ = stream.write_all(ControlReply::ok(lines).encode().as_bytes()).await;
                            }
                            Ok(ControlCommand::Stop { timeout_secs }) => {
                                if shutdown_stage == 0 {
                                    if let Some(sd) = &sd_notify {
                                        sd.notify_stopping("Shutting down guest...");
                                    }
                                    advance_shutdown(
                                        &mut shutdown_stage,
                                        &mut stage_deadline,
                                        timeout_secs.max(1),
                                        &bridge_slot,
                                        &crosvm_bin,
                                        &crosvm_sock,
                                        &mut crosvm_child,
                                        &sink,
                                    ).await;
                                }
                                let (tx, rx) = oneshot::channel();
                                stop_waiters.push(tx);
                                tokio::spawn(async move {
                                    let _ = rx.await;
                                    let reply = ControlReply::ok(vec!["stopped".into()]);
                                    let _ = stream.write_all(reply.encode().as_bytes()).await;
                                });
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
                                if action != StreamerAction::Status
                                    && let Some(sd) = &sd_notify
                                {
                                    let vnc_s = if vnc_mgr.child.is_some() {
                                        spec.vnc.listen.to_string()
                                    } else {
                                        vnc_mgr.state_label().to_owned()
                                    };
                                    let rdp_s = if rdp_mgr.child.is_some() {
                                        spec.rdp.listen.to_string()
                                    } else {
                                        rdp_mgr.state_label().to_owned()
                                    };
                                    sd.notify_status(&format!("running (vnc={vnc_s}, rdp={rdp_s})"));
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

    // Tear down streamers first, then wait briefly for vvv-bridge EOF exit, then passt.
    terminate_child(&mut vnc_mgr.child, Duration::from_secs(2)).await;
    terminate_child(&mut rdp_mgr.child, Duration::from_secs(2)).await;
    if let Some(mut bridge) = bridge_slot.take() {
        if tokio::time::timeout(Duration::from_secs(1), bridge.wait())
            .await
            .is_err()
        {
            send_signal(bridge.id(), libc::SIGTERM);
            if tokio::time::timeout(Duration::from_secs(2), bridge.wait())
                .await
                .is_err()
            {
                let _ = bridge.kill().await;
                let _ = bridge.wait().await;
            }
        }
    }
    terminate_child(&mut console_vu_slot, Duration::from_secs(2)).await;
    let mut passt_slot = passt_child;
    terminate_child(&mut passt_slot, Duration::from_secs(2)).await;

    for stale in [
        &control_sock,
        &crosvm_sock,
        &console_vu_sock,
        &net_sock,
        &net_repair,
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
async fn advance_shutdown(
    shutdown_stage: &mut u8,
    stage_deadline: &mut Option<tokio::time::Instant>,
    graceful_secs: u64,
    bridge_slot: &Option<Child>,
    crosvm_bin: &Path,
    crosvm_sock: &Path,
    crosvm_child: &mut Child,
    sink: &LogSink,
) {
    if *shutdown_stage == 0 {
        if let Some(bridge) = bridge_slot
            && bridge.id().is_some()
        {
            *shutdown_stage = 1;
            *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(graceful_secs));
            sink.emit(
                "vvv",
                &format!("initiating graceful guest shutdown ({graceful_secs}s timeout)"),
                true,
            );
            send_signal(bridge.id(), libc::SIGUSR1);
            return;
        }
        *shutdown_stage = 2;
        *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
        let _ = Command::new(crosvm_bin).arg("stop").arg(crosvm_sock).status().await;
        send_signal(crosvm_child.id(), libc::SIGTERM);
    } else if *shutdown_stage == 1 {
        *shutdown_stage = 2;
        *stage_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
        sink.emit("vvv", "escalating shutdown to crosvm stop", true);
        let _ = Command::new(crosvm_bin).arg("stop").arg(crosvm_sock).status().await;
        send_signal(crosvm_child.id(), libc::SIGTERM);
    } else {
        *shutdown_stage = 3;
        let _ = crosvm_child.kill().await;
    }
}

fn format_status_lines(
    spec: &SessionSpec,
    vm_pid: Option<u32>,
    bridge_pid: Option<u32>,
    vnc: &ManagedStreamer,
    rdp: &ManagedStreamer,
    shutdown_stage: u8,
    uptime_secs: u64,
) -> Vec<String> {
    let vm_state = if shutdown_stage == 0 {
        "running"
    } else {
        "stopping"
    };
    vec![
        format!(
            "session={} state={vm_state} uptime={uptime_secs}s cpus={} mem_mib={} shm={}",
            spec.name, spec.cpus, spec.mem_mib, spec.shm
        ),
        format!(
            "vm_pid={} bridge_pid={}",
            vm_pid.map_or_else(|| "-".into(), |p| p.to_string()),
            bridge_pid.map_or_else(|| "-".into(), |p| p.to_string()),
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
