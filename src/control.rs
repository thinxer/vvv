//! Unix control socket RPC (`control.sock`) and rootless session directory discovery (`vvv ps`).
use crate::{
    provision::sessions_root,
    spec::{ProfileKind, SessionSpec},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamerName {
    Vnc,
    Rdp,
}

impl StreamerName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vnc => "vnc",
            Self::Rdp => "rdp",
        }
    }
}

impl FromStr for StreamerName {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "vnc" | "apple" => Ok(Self::Vnc),
            "rdp" => Ok(Self::Rdp),
            other => bail!("unknown streamer {other:?} (expected vnc or rdp)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamerAction {
    Status,
    Start,
    Stop,
    Restart,
}

impl StreamerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

impl FromStr for StreamerAction {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "status" => Ok(Self::Status),
            "start" => Ok(Self::Start),
            "stop" => Ok(Self::Stop),
            "restart" => Ok(Self::Restart),
            other => {
                bail!("unknown streamer action {other:?} (expected status, start, stop, or restart)")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    Status,
    Stop { timeout_secs: u64 },
    Reboot { timeout_secs: u64 },
    Streamer {
        action: StreamerAction,
        target: Option<StreamerName>,
    },
}

impl ControlCommand {
    pub fn encode_line(&self) -> String {
        match self {
            Self::Status => "STATUS\n".to_owned(),
            Self::Stop { timeout_secs } => format!("STOP {timeout_secs}\n"),
            Self::Reboot { timeout_secs } => format!("REBOOT {timeout_secs}\n"),
            Self::Streamer { action, target } => {
                let t = target.map_or("all", StreamerName::as_str);
                format!("STREAMER {} {t}\n", action.as_str())
            }
        }
    }

    pub fn decode_line(line: &str) -> Result<Self> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["STATUS"] => Ok(Self::Status),
            ["STOP", secs] => Ok(Self::Stop {
                timeout_secs: secs.parse().context("invalid STOP timeout")?,
            }),
            ["REBOOT", secs] => Ok(Self::Reboot {
                timeout_secs: secs.parse().context("invalid REBOOT timeout")?,
            }),
            ["STREAMER", act, tgt] => {
                let action: StreamerAction = act.parse()?;
                let target = if *tgt == "all" {
                    None
                } else {
                    Some(tgt.parse()?)
                };
                Ok(Self::Streamer { action, target })
            }
            _ => bail!("invalid control command {line:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlReply {
    pub ok: bool,
    pub lines: Vec<String>,
}

impl ControlReply {
    pub fn ok(lines: Vec<String>) -> Self {
        Self { ok: true, lines }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            lines: vec![msg.into()],
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::new();
        out.push_str(if self.ok { "OK " } else { "ERR " });
        out.push_str(&self.lines.len().to_string());
        out.push('\n');
        for line in &self.lines {
            out.push_str(&line.replace('\n', " "));
            out.push('\n');
        }
        out
    }

    pub fn decode<R: BufRead>(reader: &mut R) -> Result<Self> {
        let mut head = String::new();
        if reader.read_line(&mut head)? == 0 {
            bail!("supervisor closed control connection");
        }
        let parts: Vec<&str> = head.split_whitespace().collect();
        ensure!(parts.len() == 2, "malformed control reply header {head:?}");
        let ok = match parts[0] {
            "OK" => true,
            "ERR" => false,
            other => bail!("unknown reply status {other:?}"),
        };
        let count: usize = parts[1].parse().context("invalid reply line count")?;
        let mut lines = Vec::with_capacity(count);
        for _ in 0..count {
            let mut line = String::new();
            ensure!(reader.read_line(&mut line)? > 0, "truncated control reply");
            while matches!(line.as_bytes().last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            lines.push(line);
        }
        Ok(Self { ok, lines })
    }
}

pub fn send_control(
    session_dir: &Path,
    cmd: &ControlCommand,
    timeout: Duration,
) -> Result<ControlReply> {
    let sock_path = session_dir.join("control.sock");
    let mut stream = UnixStream::connect(&sock_path).with_context(|| {
        format!(
            "connecting to {} (is the session running?)",
            sock_path.display()
        )
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(cmd.encode_line().as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    ControlReply::decode(&mut reader)
}

/// Probe `supervisor.lock` without modifying it. Returns `Some(pid)` if actively locked.
pub fn probe_locked_supervisor_pid(session_dir: &Path) -> Result<Option<i32>> {
    let lock_path = session_dir.join("supervisor.lock");
    let file = match OpenOptions::new().read(true).open(&lock_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(None)
        }
        Err(TryLockError::WouldBlock) => {
            let raw = fs::read_to_string(&lock_path).unwrap_or_default();
            Ok(raw.trim().parse::<i32>().ok().filter(|&pid| pid > 1))
        }
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub name: String,
    pub session_dir: PathBuf,
    pub running: bool,
    pub supervisor_pid: Option<i32>,
    pub state: String,
    pub profile: String,
    pub uptime: String,
    pub vnc: String,
    pub rdp: String,
    pub ports: String,
}

fn infer_profile_label(session_dir: &Path, spec: Option<&SessionSpec>) -> String {
    if let Some(s) = spec {
        if s.vmapple.is_some() {
            return "vmapple".into();
        }
        return s
            .profile
            .map_or_else(|| "custom".into(), |p| p.as_str().to_owned());
    }
    if session_dir.join("kde.img").is_file() {
        ProfileKind::Kde.as_str().to_owned()
    } else if session_dir.join("debian.img").is_file() {
        ProfileKind::Debian.as_str().to_owned()
    } else {
        "custom".to_owned()
    }
}

fn format_ports_summary(spec: Option<&SessionSpec>) -> String {
    let Some(spec) = spec else {
        return "-".into();
    };
    let mut parts = Vec::new();
    for (proto, list) in [("tcp", &spec.net.tcp_ports), ("udp", &spec.net.udp_ports)] {
        let Some(list) = list.as_deref().filter(|s| *s != "none") else { continue };
        for item in list.split(',').filter(|s| !s.is_empty()) {
            // Only the port separator becomes an arrow. Keep IPv6 addresses intact.
            let (bind, ports) = item.split_at(item.find('/').map_or(0, |i| i + 1));
            parts.push(format!("{bind}{}/{proto}", ports.replace(':', "->")));
        }
    }
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(",")
    }
}

pub fn format_human_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// Read a field from one line of a supervisor status reply.
pub fn parse_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .find_map(|tok| tok.strip_prefix(key)?.strip_prefix('='))
}

fn is_session_dir(dir: &Path, running: bool) -> bool {
    running
        || dir.join("session.conf").is_file()
        || dir.join("supervisor.lock").is_file()
        || dir.join("kde.img").is_file()
        || dir.join("debian.img").is_file()
}

pub fn list_sessions(workspace: &Path) -> Result<Vec<SessionSummary>> {
    let root = sessions_root(workspace);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if crate::provision::validate_session_name(&name).is_err() {
            continue;
        }
        let session_dir = entry.path();
        let pid = probe_locked_supervisor_pid(&session_dir)?;
        let running = pid.is_some();
        if !is_session_dir(&session_dir, running) {
            continue;
        }
        let spec = SessionSpec::load(&session_dir.join("session.conf")).ok();
        let profile = infer_profile_label(&session_dir, spec.as_ref());
        let ports = format_ports_summary(spec.as_ref());

        if running {
            let mut state = "running".to_owned();
            let mut uptime = "-".to_owned();
            let mut vnc = "-".to_owned();
            let mut rdp = "-".to_owned();
            if let Ok(rep) = send_control(
                &session_dir,
                &ControlCommand::Status,
                Duration::from_secs(2),
            ) && rep.ok
            {
                for line in &rep.lines {
                    if let Some(st) = parse_kv(line, "state") {
                        state = st.to_owned();
                    }
                    if let Some(up) = parse_kv(line, "uptime") {
                        if let Some(secs) = up.strip_suffix('s').and_then(|n| n.parse::<u64>().ok())
                        {
                            uptime = format_human_duration(secs);
                        } else {
                            uptime = up.to_owned();
                        }
                    }
                    if let Some(vst) = parse_kv(line, "vnc") {
                        let listen = parse_kv(line, "listen").unwrap_or("-");
                        vnc = if vst == "running" {
                            listen.to_owned()
                        } else {
                            vst.to_owned()
                        };
                    }
                    if let Some(rst) = parse_kv(line, "rdp") {
                        let listen = parse_kv(line, "listen").unwrap_or("-");
                        rdp = if rst == "running" {
                            listen.to_owned()
                        } else {
                            rst.to_owned()
                        };
                    }
                }
            }
            items.push(SessionSummary {
                name,
                session_dir,
                running: true,
                supervisor_pid: pid,
                state,
                profile,
                uptime,
                vnc,
                rdp,
                ports,
            });
        } else {
            items.push(SessionSummary {
                name,
                session_dir,
                running: false,
                supervisor_pid: None,
                state: "stopped".to_owned(),
                profile,
                uptime: "-".to_owned(),
                vnc: "-".to_owned(),
                rdp: "-".to_owned(),
                ports: "-".to_owned(),
            });
        }
    }
    items.sort_by(|a, b| b.running.cmp(&a.running).then_with(|| a.name.cmp(&b.name)));
    Ok(items)
}

pub fn remove_session(session_dir: &Path) -> Result<()> {
    if let Some(pid) = probe_locked_supervisor_pid(session_dir)? {
        let name = session_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| session_dir.display().to_string());
        bail!(
            "session {name:?} is still running (supervisor pid {pid}); pass `-f` or run `vvv stop {name}` first"
        );
    }
    if session_dir.exists() {
        fs::remove_dir_all(session_dir)
            .with_context(|| format!("removing {}", session_dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn port_summary_preserves_ipv6_addresses() {
        let mut spec = SessionSpec::for_profile("demo", crate::spec::ProfileKind::Kde);
        spec.net.tcp_ports = Some("::1/2222:22".into());
        spec.net.udp_ports = Some("5353:53".into());
        assert_eq!(format_ports_summary(Some(&spec)), "::1/2222->22/tcp,5353->53/udp");
    }

    #[test]
    fn control_wire_roundtrips_commands_and_replies() -> Result<()> {
        for cmd in [
            ControlCommand::Status,
            ControlCommand::Stop { timeout_secs: 20 },
            ControlCommand::Reboot { timeout_secs: 25 },
            ControlCommand::Streamer {
                action: StreamerAction::Restart,
                target: Some(StreamerName::Rdp),
            },
            ControlCommand::Streamer {
                action: StreamerAction::Status,
                target: None,
            },
        ] {
            let encoded = cmd.encode_line();
            assert_eq!(ControlCommand::decode_line(&encoded)?, cmd);
        }

        let rep = ControlReply::ok(vec!["vm=running pid=123".into(), "vnc=running".into()]);
        let raw = rep.encode();
        let mut cursor = Cursor::new(raw.as_bytes());
        assert_eq!(ControlReply::decode(&mut cursor)?, rep);
        assert_eq!(format_human_duration(45), "45s");
        assert_eq!(format_human_duration(125), "2m5s");
        assert_eq!(format_human_duration(3720), "1h2m");
        Ok(())
    }
}
