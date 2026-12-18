//! Workspace-wide mux listeners run independently of the per-guest supervisors.
use super::{escape_systemd_quoted, user_systemd_dir};
use crate::{
    StreamerName,
    provision::{ensure_private_dir, find_rdp, find_vnc},
    spec::unescape_val,
};
use anyhow::{Context, Result, bail, ensure};
use std::{fs, io, net::SocketAddr, path::Path, process::Command};

pub fn unit_name(protocol: StreamerName) -> &'static str {
    match protocol {
        StreamerName::Vnc => "vvv-mux-vnc.service",
        StreamerName::Rdp => "vvv-mux-rdp.service",
    }
}

const DEFAULT_CONFIG: &str = "\
# Run vvv streamer restart after changing these settings.
vnc.listen = \"127.0.0.1:5900\"
vnc.media_port = 5902
rdp.listen = \"127.0.0.1:3389\"
# Exposing the fixed development login beyond loopback requires explicit opt-in.
dev_login = false
";

pub struct Config {
    vnc: SocketAddr,
    media_port: u16,
    rdp: SocketAddr,
    dev_login: bool,
}

impl Config {
    pub fn load(workspace: &Path) -> Result<Self> {
        let path = workspace.join(".local/mux.conf");
        let mut config = Self {
            vnc: ([127, 0, 0, 1], 5900).into(),
            media_port: 5902,
            rdp: ([127, 0, 0, 1], 3389).into(),
            dev_login: false,
        };
        match fs::read_to_string(&path) {
            Ok(text) => {
                for (i, raw) in text.lines().enumerate() {
                    let line = raw.trim();
                    if !line.is_empty() && !line.starts_with('#') {
                        config
                            .parse_line(line)
                            .with_context(|| format!("{}:{}", path.display(), i + 1))?;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
        Ok(config)
    }

    fn parse_line(&mut self, line: &str) -> Result<()> {
        let (key, value) = line.split_once('=').context("expected key = value")?;
        let value = unescape_val(value.trim())?;
        match key.trim() {
            "vnc.listen" => self.vnc = value.parse()?,
            "vnc.media_port" => self.media_port = value.parse()?,
            "rdp.listen" => self.rdp = value.parse()?,
            "dev_login" => self.dev_login = value.parse()?,
            other => bail!("unknown mux setting {other:?}"),
        }
        Ok(())
    }

    pub fn listen(&self, protocol: StreamerName) -> SocketAddr {
        match protocol {
            StreamerName::Vnc => self.vnc,
            StreamerName::Rdp => self.rdp,
        }
    }

    fn render(&self, workspace: &Path, protocol: StreamerName, exe: &Path) -> Result<String> {
        let listen = self.listen(protocol);
        ensure!(
            listen.port() != 0,
            "invalid {}.listen port",
            protocol.as_str()
        );
        ensure!(
            listen.ip().is_loopback() || self.dev_login,
            "set dev_login = true in .local/mux.conf to expose the fixed mux login on {listen}"
        );
        let mut args = format!("--mux --listen {listen}");
        if protocol == StreamerName::Vnc {
            ensure!(
                (1..=65533).contains(&self.media_port),
                "invalid vnc.media_port"
            );
            args.push_str(&format!(" --media-port {}", self.media_port));
        }
        if self.dev_login {
            args.push_str(" --dev-login");
        }
        let ws = workspace.to_str().context("non-UTF-8 mux workspace path")?;
        let bin = exe.to_str().context("non-UTF-8 mux executable path")?;
        ensure!(
            !ws.contains(['\n', '\r']) && !bin.contains(['\n', '\r']),
            "newline in mux path"
        );
        let root = escape_systemd_quoted(&format!("VVV_ROOT={ws}"));
        let wd = ws.replace('%', "%%");
        let exe = escape_systemd_quoted(bin);
        let label = protocol.as_str().to_ascii_uppercase();
        Ok(format!(
            "# Managed by vvv streamer
[Unit]
Description=vvv {label} session picker

[Service]
Type=notify
NotifyAccess=main
TimeoutStartSec=30
WorkingDirectory={wd}
Environment={root}
ExecStart={exe} {args}
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
"
        ))
    }
}

/// Validate every selected listener before replacing any service definitions.
pub fn install(workspace: &Path, protocols: &[StreamerName]) -> Result<()> {
    let config = Config::load(workspace)?;
    let dir = user_systemd_dir()?;
    let mut units = Vec::new();
    for &p in protocols {
        let exe = match p {
            StreamerName::Vnc => find_vnc(workspace)?,
            StreamerName::Rdp => find_rdp(workspace)?,
        };
        units.push((
            dir.join(unit_name(p)),
            config.render(workspace, p, &exe.canonicalize()?)?,
        ));
    }
    ensure_private_dir(&workspace.join(".local"))?;
    let path = workspace.join(".local/mux.conf");
    match fs::File::create_new(&path) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(DEFAULT_CONFIG.as_bytes())?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    }
    fs::create_dir_all(&dir)?;
    let mut changed = false;
    for (path, content) in units {
        if fs::read_to_string(&path).ok().as_ref() != Some(&content) {
            let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
            fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
            fs::rename(&tmp, &path).with_context(|| format!("installing {}", path.display()))?;
            changed = true;
        }
    }
    if changed {
        control("daemon-reload", &[], false)?;
    }
    Ok(())
}

pub fn control(action: &str, protocols: &[StreamerName], now: bool) -> Result<()> {
    let mut cmd = Command::new("systemctl");
    cmd.arg("--user").arg(action);
    if now {
        cmd.arg("--now");
    }
    cmd.args(protocols.iter().copied().map(unit_name));
    let output = cmd.output().context("running systemctl --user")?;
    ensure!(
        output.status.success(),
        "systemctl --user {action}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub struct Status {
    pub state: String,
    pub pid: Option<u32>,
    pub autostart: String,
    pub listen: SocketAddr,
}

pub fn status(protocol: StreamerName, config: &Config) -> Result<Status> {
    let unit = unit_name(protocol);
    let output = Command::new("systemctl")
        .args([
            "--user",
            "show",
            unit,
            "-p",
            "LoadState,ActiveState,SubState,MainPID,UnitFileState,StatusText",
        ])
        .output()
        .context("running systemctl --user show")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or("")
    };
    let missing = field("LoadState=") == "not-found";
    ensure!(
        missing || output.status.success(),
        "querying {unit}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let state = match (field("ActiveState="), field("SubState=")) {
        ("active", "running") => "running",
        ("inactive", _) => "stopped",
        (_, "auto-restart") => "restarting",
        (active, _) => active,
    };
    let pid = field("MainPID=").parse::<u32>().ok().filter(|&p| p != 0);
    // Config edits do not change the address of a process already running.
    let listen = field("StatusText=Listening on ")
        .parse()
        .ok()
        .filter(|_| pid.is_some())
        .unwrap_or_else(|| config.listen(protocol));
    let autostart = match field("UnitFileState=") {
        "" | "transient" => "disabled",
        s => s,
    };
    Ok(Status {
        state: state.into(),
        pid,
        autostart: autostart.into(),
        listen,
    })
}
