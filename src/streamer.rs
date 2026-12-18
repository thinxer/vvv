//! Action-first CLI. Only live, per-session actions use the supervisor protocol.
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use std::{fs, path::Path, process::Command, time::Duration};
use vvv::{
    ControlCommand, SessionSpec, StreamerAction, StreamerName,
    control::{parse_kv, probe_locked_supervisor_pid},
    provision::sessions_root,
    send_control, session_dir_for,
    systemd::mux,
    validate_session_name,
};

#[derive(Subcommand)]
pub enum Action {
    /// Show runtime state and autostart settings.
    Status(Targets),
    /// Start streamers without changing autostart.
    Start(Targets),
    /// Stop streamers without changing autostart.
    Stop(Targets),
    /// Restart streamers without restarting guests.
    Restart(Targets),
    /// Start automatically at user login (mux) or guest startup (direct).
    Enable(Autostart),
    /// Disable autostart, leaving live streamers alone unless --now is given.
    Disable(Autostart),
    /// Read the mux journal or the selected session log files.
    Logs {
        #[command(flatten)]
        targets: Targets,
        /// Follow new log messages.
        #[arg(short, long)]
        follow: bool,
        /// Number of recent lines to show.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
    },
}

#[derive(Args)]
pub struct Autostart {
    #[command(flatten)]
    targets: Targets,
    /// Also start or stop the streamers now. Never starts a guest.
    #[arg(long)]
    now: bool,
}

#[derive(Args, Default)]
pub struct Targets {
    /// Select VNC / Apple Screen Sharing only.
    #[arg(long, conflicts_with = "rdp")]
    vnc: bool,
    /// Select RDP only.
    #[arg(long)]
    rdp: bool,
    /// Direct streamer session names. Omit for mux.
    sessions: Vec<String>,
}

impl Targets {
    fn protocols(&self) -> &'static [StreamerName] {
        use StreamerName::{Rdp, Vnc};
        if self.vnc {
            &[Vnc]
        } else if self.rdp {
            &[Rdp]
        } else {
            &[Vnc, Rdp]
        }
    }

    fn request(&self, dir: &Path, action: StreamerAction) -> Result<Vec<String>> {
        let target = match self.protocols() {
            [p] => Some(*p),
            _ => None,
        };
        let reply = send_control(
            dir,
            &ControlCommand::Streamer { action, target },
            Duration::from_secs(10),
        )?;
        ensure!(reply.ok, "{}", reply.lines.join("\n"));
        Ok(reply.lines)
    }

    fn change_mux(&self, workspace: &Path, verb: &str, now: bool) -> Result<()> {
        if matches!(verb, "start" | "restart" | "enable") {
            mux::install(workspace, self.protocols())?;
        }
        mux::control(verb, self.protocols(), now)?;
        for &p in self.protocols() {
            println!("{}: {verb} succeeded", mux::unit_name(p));
        }
        if verb == "enable" && vvv::is_linger_enabled() == Some(false) {
            println!("User lingering is off. Enabled mux services start at login.");
        }
        Ok(())
    }

    fn runtime(&self, workspace: &Path, action: StreamerAction) -> Result<()> {
        if self.sessions.is_empty() {
            return self.change_mux(workspace, action.as_str(), false);
        }
        for name in &self.sessions {
            let dir = session_dir_for(workspace, name)?;
            self.direct(&dir, name, action)?;
        }
        Ok(())
    }

    fn direct(&self, dir: &Path, name: &str, action: StreamerAction) -> Result<()> {
        let lines = self
            .request(dir, action)
            .with_context(|| format!("{} streamers for {name}", action.as_str()))?;
        for line in lines {
            println!("{name}: {line}");
        }
        Ok(())
    }

    fn autostart(&self, workspace: &Path, enabled: bool, now: bool) -> Result<()> {
        if self.sessions.is_empty() {
            return self.change_mux(workspace, if enabled { "enable" } else { "disable" }, now);
        }
        for name in &self.sessions {
            let dir = session_dir_for(workspace, name)?;
            let path = dir.join("session.conf");
            let mut spec = SessionSpec::load(&path).with_context(|| format!("loading {name}"))?;
            for &p in self.protocols() {
                match p {
                    StreamerName::Vnc => spec.vnc.enabled = enabled,
                    StreamerName::Rdp => spec.rdp.enabled = enabled,
                }
            }
            spec.save(&path)?;
            for &p in self.protocols() {
                println!(
                    "{name}: {} autostart {}",
                    p.as_str(),
                    if enabled { "enabled" } else { "disabled" }
                );
            }
            if now {
                if probe_locked_supervisor_pid(&dir)?.is_some() {
                    let action = if enabled {
                        StreamerAction::Start
                    } else {
                        StreamerAction::Stop
                    };
                    self.direct(&dir, name, action)?;
                } else {
                    println!("{name}: guest is stopped");
                }
            }
        }
        Ok(())
    }

    fn logs(&self, workspace: &Path, lines: usize, follow: bool) -> Result<()> {
        let mut cmd = if self.sessions.is_empty() {
            let mut cmd = Command::new("journalctl");
            cmd.args(["--user", "--no-pager"]);
            for &p in self.protocols() {
                cmd.arg("-u").arg(mux::unit_name(p));
            }
            if follow {
                cmd.arg("-f");
            }
            cmd.arg("-n").arg(lines.to_string());
            cmd
        } else {
            let mut cmd = Command::new("tail");
            if follow {
                cmd.arg("-F");
            }
            cmd.arg("-n").arg(lines.to_string()).arg("--");
            for name in &self.sessions {
                let dir = session_dir_for(workspace, name)?.join("logs");
                for &p in self.protocols() {
                    cmd.arg(dir.join(format!("{}.log", p.as_str())));
                }
            }
            cmd
        };
        let result = cmd.status().context("reading streamer logs")?;
        ensure!(result.success(), "streamer logs exited with {result}");
        Ok(())
    }

    fn mux_status(&self, workspace: &Path, rows: &mut Vec<[String; 6]>) -> Result<()> {
        let config = mux::Config::load(workspace)?;
        for &p in self.protocols() {
            let status = mux::status(p, &config)?;
            rows.push([
                "mux".into(),
                p.as_str().into(),
                status.state,
                status.pid.map_or_else(|| "-".into(), |pid| pid.to_string()),
                status.listen.to_string(),
                status.autostart,
            ]);
        }
        Ok(())
    }

    fn direct_status(
        &self,
        workspace: &Path,
        name: &str,
        rows: &mut Vec<[String; 6]>,
    ) -> Result<()> {
        let dir = session_dir_for(workspace, name)?;
        let spec = SessionSpec::load(&dir.join("session.conf"))
            .with_context(|| format!("loading {name}"))?;
        let live = if probe_locked_supervisor_pid(&dir)?.is_some() {
            self.request(&dir, StreamerAction::Status)?
        } else {
            Vec::new()
        };
        for &p in self.protocols() {
            let (listen, enabled) = match p {
                StreamerName::Vnc => (spec.vnc.listen, spec.vnc.enabled),
                StreamerName::Rdp => (spec.rdp.listen, spec.rdp.enabled),
            };
            let line = live
                .iter()
                .find(|s| parse_kv(s, p.as_str()).is_some())
                .map_or("", String::as_str);
            rows.push([
                name.into(),
                p.as_str().into(),
                parse_kv(line, p.as_str()).unwrap_or("stopped").into(),
                parse_kv(line, "pid").unwrap_or("-").into(),
                parse_kv(line, "listen").map_or_else(|| listen.to_string(), String::from),
                if enabled { "enabled" } else { "disabled" }.into(),
            ]);
        }
        Ok(())
    }

    fn status(&self, workspace: &Path, all: bool) -> Result<()> {
        let mut rows =
            vec![["TARGET", "PROTOCOL", "STATE", "PID", "LISTEN", "AUTOSTART"].map(String::from)];
        // Keep the overview useful even without a user bus or if one
        // supervisor is unavailable. Explicit status requests still fail.
        if self.sessions.is_empty()
            && let Err(err) = self.mux_status(workspace, &mut rows)
        {
            if !all {
                return Err(err);
            }
            eprintln!("mux: {err:#}");
        }
        let mut sessions = self.sessions.clone();
        let root = sessions_root(workspace);
        if all && root.is_dir() {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if entry.file_type()?.is_dir()
                    && validate_session_name(&name).is_ok()
                    && entry.path().join("session.conf").is_file()
                {
                    sessions.push(name);
                }
            }
            sessions.sort();
        }
        for name in sessions {
            if let Err(err) = self.direct_status(workspace, &name, &mut rows) {
                if !all {
                    return Err(err);
                }
                eprintln!("{name}: {err:#}");
            }
        }
        let widths: [usize; 6] =
            std::array::from_fn(|i| rows.iter().map(|r| r[i].len()).max().unwrap());
        for row in rows {
            for (field, width) in row.iter().zip(widths).take(5) {
                print!("{field:<width$}  ");
            }
            println!("{}", row[5]);
        }
        Ok(())
    }
}

pub fn run(workspace: &Path, action: Option<Action>) -> Result<()> {
    match action {
        None => Targets::default().status(workspace, true),
        Some(Action::Status(t)) => t.status(workspace, false),
        Some(Action::Start(t)) => t.runtime(workspace, StreamerAction::Start),
        Some(Action::Stop(t)) => t.runtime(workspace, StreamerAction::Stop),
        Some(Action::Restart(t)) => t.runtime(workspace, StreamerAction::Restart),
        Some(Action::Enable(a)) => a.targets.autostart(workspace, true, a.now),
        Some(Action::Disable(a)) => a.targets.autostart(workspace, false, a.now),
        Some(Action::Logs {
            targets,
            lines,
            follow,
        }) => targets.logs(workspace, lines, follow),
    }
}
