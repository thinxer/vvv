//! `systemd --user` unit management (`vvv@<session>.service`) and zero-dependency `sd_notify`.
use crate::{
    control::{ControlCommand, probe_locked_supervisor_pid, send_control},
    provision::{ensure_private_dir, validate_session_name},
    spec::SessionSpec,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr as UnixSocketAddr, UnixDatagram},
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

/// Environment variables forwarded from the `vvv up -d` caller into `vvv@<session>.service`.
const FORWARDED_ENV_VARS: &[&str] = &[
    "CROSVM_BIN",
    "CROSVM_IRQCHIP",
    "VVV_NET_BIN",
    "VVV_FDK_AAC_LIB",
    "VVV_VENUS_BACKEND",
    "VK_DRIVER_FILES",
    "RUST_LOG",
];

/// Minimal `sd_notify(3)` client over `$NOTIFY_SOCKET` (pathname or abstract Linux socket).
#[derive(Clone, Debug)]
pub struct SdNotify {
    raw_target: String,
}

impl SdNotify {
    /// Capture `$NOTIFY_SOCKET` from the current process environment and unset it so children do not inherit it.
    pub fn take_from_env() -> Option<Self> {
        let raw = env::var("NOTIFY_SOCKET").ok().filter(|s| !s.is_empty())?;
        // SAFETY: called once on supervisor startup before spawning child worker tasks that read env.
        unsafe {
            env::remove_var("NOTIFY_SOCKET");
        }
        Some(Self { raw_target: raw })
    }

    pub fn notify(&self, payload: &str) {
        let Ok(sock) = UnixDatagram::unbound() else {
            return;
        };
        let addr = if let Some(abstract_name) = self.raw_target.strip_prefix('@') {
            UnixSocketAddr::from_abstract_name(abstract_name.as_bytes())
        } else {
            UnixSocketAddr::from_pathname(&self.raw_target)
        };
        if let Ok(addr) = addr {
            let _ = sock.send_to_addr(payload.as_bytes(), &addr);
        }
    }

    pub fn notify_status(&self, status: &str) {
        let clean = status.replace('\n', " ");
        self.notify(&format!("STATUS={clean}\n"));
    }

    pub fn notify_ready(&self, status: &str) {
        let clean = status.replace('\n', " ");
        self.notify(&format!("READY=1\nSTATUS={clean}\n"));
    }

    pub fn notify_stopping(&self, status: &str) {
        let clean = status.replace('\n', " ");
        self.notify(&format!("STOPPING=1\nSTATUS={clean}\n"));
    }
}

pub fn unit_name(session: &str) -> String {
    format!("vvv@{session}.service")
}

// A VMApple worktree can run alongside an existing Linux installation.
// Never repoint the user's vvv@.service template at the experimental tree.
fn apple_unit(session: &str) -> String {
    format!("vvv-vmapple-{session}.service")
}

pub fn uses_transient_unit(session_dir: &Path) -> bool {
    SessionSpec::load(&session_dir.join("session.conf")).is_ok_and(|s| s.vmapple.is_some())
}

pub fn session_unit(session_dir: &Path, session: &str) -> String {
    if uses_transient_unit(session_dir) {
        apple_unit(session)
    } else {
        unit_name(session)
    }
}

pub fn user_systemd_dir() -> Result<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(xdg).join("systemd/user"));
    }
    let home = env::var_os("HOME").context("HOME is not set; cannot locate ~/.config/systemd/user")?;
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

fn escape_systemd_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn escape_systemd_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ' ' => out.push_str("\\ "),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out
}

pub fn render_template_unit(workspace: &Path, vvv_exe: &Path) -> String {
    let ws = escape_systemd_path(&workspace.to_string_lossy());
    let exe = escape_systemd_quoted(&vvv_exe.to_string_lossy());
    let env_file = format!("-{ws}/.local/sessions/%i/systemd.env");

    format!(
        "# Managed by vvv — rootless VM and streamer session supervisor\n\
         [Unit]\n\
         Description=vvv VM session (%i)\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=notify\n\
         NotifyAccess=main\n\
         WorkingDirectory={ws}\n\
         EnvironmentFile={env_file}\n\
         ExecStart={exe} up %i\n\
         KillMode=mixed\n\
         KillSignal=SIGTERM\n\
         TimeoutStartSec=300\n\
         TimeoutStopSec=40\n\
         Restart=no\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

fn ensure_systemd_user_available() -> Result<()> {
    let out = Command::new("systemctl")
        .args(["--user", "--version"])
        .output()
        .context("running `systemctl --user` (systemd user manager is required for background mode)")?;
    ensure!(
        out.status.success(),
        "`systemctl --user` failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Write or refresh `~/.config/systemd/user/vvv@.service` and reload the user daemon if changed.
pub fn ensure_user_unit(workspace: &Path, vvv_exe: &Path) -> Result<PathBuf> {
    ensure_systemd_user_available()?;
    let ws_abs = workspace
        .canonicalize()
        .context("canonicalizing workspace path for vvv@.service")?;
    let exe_abs = vvv_exe
        .canonicalize()
        .context("canonicalizing vvv executable path for vvv@.service")?;

    let dir = user_systemd_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let unit_path = dir.join("vvv@.service");
    let rendered = render_template_unit(&ws_abs, &exe_abs);

    let needs_write = match fs::read_to_string(&unit_path) {
        Ok(existing) => existing != rendered,
        Err(_) => true,
    };
    if needs_write {
        fs::write(&unit_path, rendered)
            .with_context(|| format!("writing {}", unit_path.display()))?;
    }

    // Always run daemon-reload if the unit changed or systemd hasn't loaded it yet.
    let load_state = Command::new("systemctl")
        .args(["--user", "show", "-p", "LoadState", "--value", "vvv@probe.service"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    if needs_write || load_state != "loaded" {
        let status = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()
            .context("running `systemctl --user daemon-reload`")?;
        ensure!(status.success(), "`systemctl --user daemon-reload` failed ({status})");
    }
    Ok(unit_path)
}

fn write_session_env_file(session_dir: &Path) -> Result<()> {
    ensure_private_dir(session_dir)?;
    let env_path = session_dir.join("systemd.env");
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&env_path)
        .with_context(|| format!("writing {}", env_path.display()))?;
    writeln!(f, "# Environment overrides captured by vvv")?;
    for &key in FORWARDED_ENV_VARS {
        if let Ok(val) = env::var(key)
            && !val.is_empty()
        {
            let escaped = val.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ");
            writeln!(f, "{key}=\"{escaped}\"")?;
        }
    }
    Ok(())
}

pub fn is_unit_active(session: &str) -> bool {
    active(&unit_name(session))
}

fn active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn unit_state_summary(session: &str) -> Option<(String, String)> {
    state_summary(&unit_name(session))
}

pub fn state_summary(unit: &str) -> Option<(String, String)> {
    let active = Command::new("systemctl")
        .args(["--user", "is-active", unit])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())?;
    let enabled = Command::new("systemctl")
        .args(["--user", "is-enabled", unit])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|| "unknown".into());
    if active.is_empty() {
        None
    } else {
        Some((active, enabled))
    }
}

pub fn is_linger_enabled() -> Option<bool> {
    let user = env::var("USER").ok()?;
    let out = Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger", "--value"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    match String::from_utf8_lossy(&out.stdout).trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn collect_failure_diagnostics(unit: &str, session_dir: &Path) -> String {
    let mut details = String::new();
    if let Ok(out) = Command::new("journalctl")
        .args(["--user", "-u", unit, "-n", "20", "--no-pager", "-o", "cat"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            details.push_str(trimmed);
        }
    }
    if details.is_empty()
        && let Ok(log) = fs::read_to_string(session_dir.join("logs/session.log"))
    {
        let tail: Vec<&str> = log.lines().rev().take(15).collect();
        for line in tail.into_iter().rev() {
            details.push_str(line);
            details.push('\n');
        }
    }
    details.trim().to_owned()
}

// A transient unit name remains reserved until systemd collects the old
// unit, even after its process releases the session lock. List units to
// avoid reloading an absent unit while checking for collection.
fn wait_for_unit_collection(unit: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let out = Command::new("systemctl")
            .args([
                "--user",
                "list-units",
                "--all",
                "--no-legend",
                "--no-pager",
                unit,
            ])
            .output()
            .with_context(|| format!("checking {unit}"))?;
        ensure!(
            out.status.success(),
            "checking {unit}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if out.stdout.is_empty() {
            return Ok(());
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "systemd still has {unit} loaded"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Start the session via `systemd --user` and wait for `Type=notify` (`READY=1`).
pub fn start_session_service(
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
    vvv_exe: &Path,
) -> Result<String> {
    validate_session_name(&spec.name)?;
    if let Some(pid) = probe_locked_supervisor_pid(session_dir)? {
        bail!("session {:?} is already running (pid {pid})", spec.name);
    }
    crate::provision::resolve_net(workspace, &spec.net)?;
    ensure_private_dir(session_dir)?;
    spec.save(&session_dir.join("session.conf"))?;
    write_session_env_file(session_dir)?;
    if spec.vmapple.is_some() {
        let unit = apple_unit(&spec.name);
        wait_for_unit_collection(&unit)?;
        let out = Command::new("systemd-run")
            .args([
                "--user",
                "--collect",
                "--service-type=notify",
                "--unit",
                &unit,
            ])
            .args(["--property=KillMode=mixed", "--property=TimeoutStopSec=40"])
            .arg("--property=TimeoutStartSec=16min")
            .arg(format!(
                "--property=EnvironmentFile={}",
                session_dir.join("systemd.env").display()
            ))
            .arg("--working-directory")
            .arg(workspace)
            .arg(vvv_exe)
            .arg("up")
            .arg(&spec.name)
            .output()
            .with_context(|| format!("starting {unit}"))?;
        ensure!(
            out.status.success(),
            "starting {unit}: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            collect_failure_diagnostics(&unit, session_dir)
        );
        return Ok(unit);
    }
    ensure_user_unit(workspace, vvv_exe)?;

    let unit = unit_name(&spec.name);
    let _ = Command::new("systemctl")
        .args(["--user", "reset-failed", &unit])
        .output();

    let out = Command::new("systemctl")
        .args(["--user", "start", &unit])
        .output()
        .with_context(|| format!("starting {unit}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let diag = collect_failure_diagnostics(&unit, session_dir);
        if diag.is_empty() {
            bail!("failed to start {unit}: {stderr}");
        }
        bail!("failed to start {unit}: {stderr}\n{diag}");
    }
    Ok(unit)
}

/// Stop a running session (works for both `vvv@<session>.service` and foreground `vvv up <session>`).
pub fn stop_session(session_dir: &Path, name: &str, timeout_secs: u64) -> Result<bool> {
    validate_session_name(name)?;
    let unit = session_unit(session_dir, name);
    let mut stopped_any = false;

    if probe_locked_supervisor_pid(session_dir)?.is_some() {
        let reply = send_control(
            session_dir,
            &ControlCommand::Stop { timeout_secs },
            Duration::from_secs(timeout_secs.saturating_add(15)),
        )?;
        ensure!(reply.ok, "stopping {name}: {}", reply.lines.join("\n"));
        stopped_any = true;
    }

    if active(&unit) {
        let out = Command::new("systemctl")
            .args(["--user", "stop", &unit])
            .output()
            .with_context(|| format!("stopping {unit}"))?;
        ensure!(
            out.status.success(),
            "`systemctl --user stop {unit}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        stopped_any = true;
    }

    if !uses_transient_unit(session_dir) {
        let _ = Command::new("systemctl")
            .args(["--user", "reset-failed", &unit])
            .output();
    }
    Ok(stopped_any)
}

/// Gracefully reboot a running guest VM in-place without disconnecting viewers.
pub fn reboot_session(session_dir: &Path, name: &str, timeout_secs: u64) -> Result<String> {
    validate_session_name(name)?;
    ensure!(
        probe_locked_supervisor_pid(session_dir)?.is_some(),
        "session {name:?} is not running"
    );
    let reply = send_control(
        session_dir,
        &ControlCommand::Reboot { timeout_secs },
        Duration::from_secs(timeout_secs.saturating_add(20)),
    )?;
    ensure!(reply.ok, "rebooting {name}: {}", reply.lines.join("\n"));
    Ok(reply.lines.join("\n"))
}

pub fn enable_session_service(
    workspace: &Path,
    session_dir: &Path,
    name: &str,
    vvv_exe: &Path,
) -> Result<String> {
    validate_session_name(name)?;
    ensure!(
        session_dir.join("session.conf").is_file(),
        "session {name:?} has no saved session.conf; run `vvv up {name} ...` first"
    );
    ensure!(
        !uses_transient_unit(session_dir),
        "VMApple uses a transient unit. Start it with vvv up {name} -d"
    );
    ensure_user_unit(workspace, vvv_exe)?;
    let unit = unit_name(name);
    let out = Command::new("systemctl")
        .args(["--user", "enable", &unit])
        .output()
        .with_context(|| format!("enabling {unit}"))?;
    ensure!(
        out.status.success(),
        "failed to enable {unit}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(unit)
}

pub fn disable_session_service(name: &str) -> Result<String> {
    validate_session_name(name)?;
    ensure_systemd_user_available()?;
    let unit = unit_name(name);
    let out = Command::new("systemctl")
        .args(["--user", "disable", &unit])
        .output()
        .with_context(|| format!("disabling {unit}"))?;
    ensure!(
        out.status.success(),
        "failed to disable {unit}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(unit)
}

/// Best-effort cleanup of unit enablement and failed state when removing a session directory.
pub fn cleanup_session_unit(name: &str) {
    let unit = unit_name(name);
    let _ = Command::new("systemctl")
        .args(["--user", "disable", &unit])
        .output();
    let _ = Command::new("systemctl")
        .args(["--user", "reset-failed", &unit])
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_unit_preserves_instance_specifier_and_escapes_paths() {
        let rendered = render_template_unit(
            Path::new("/home/user/my%dir/vvv"),
            Path::new("/home/user/my%dir/vvv/target/debug/vvv"),
        );
        assert!(rendered.contains("Type=notify\n"));
        assert!(rendered.contains("KillMode=mixed\n"));
        assert!(rendered.contains("WorkingDirectory=/home/user/my%%dir/vvv\n"));
        assert!(rendered.contains(
            "EnvironmentFile=-/home/user/my%%dir/vvv/.local/sessions/%i/systemd.env\n"
        ));
        assert!(rendered.contains(
            "ExecStart=\"/home/user/my%%dir/vvv/target/debug/vvv\" up %i\n"
        ));
    }

    #[test]
    fn sd_notify_delivers_datagram_to_unix_socket() -> Result<()> {
        let sock_path = env::temp_dir().join(format!("vvv-sdnotify-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock_path);
        let rx = UnixDatagram::bind(&sock_path)?;
        let notifier = SdNotify {
            raw_target: sock_path.to_string_lossy().into_owned(),
        };
        notifier.notify_ready("vnc=[::]:5990 rdp=[::]:3389");
        let mut buf = [0u8; 256];
        let n = rx.recv(&mut buf)?;
        let msg = std::str::from_utf8(&buf[..n])?;
        assert_eq!(msg, "READY=1\nSTATUS=vnc=[::]:5990 rdp=[::]:3389\n");
        let _ = fs::remove_file(&sock_path);
        Ok(())
    }
}
