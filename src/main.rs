//! Unified rootless `vvv` VM session manager & streamer supervisor CLI.
mod streamer;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::{
    env,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    net::{IpAddr, SocketAddr},
    os::unix::process::CommandExt,
    path::{self, Path, PathBuf},
    process::Command as StdCommand,
    thread,
    time::Duration,
};
use vvv::{
    AutoBool, ControlCommand, DiskSpec, ProfileKind, SessionSpec, StreamerSelection,
    cleanup_session_unit,
    control::{format_ports_summary, probe_locked_supervisor_pid},
    disable_session_service, enable_session_service, find_workspace, is_linger_enabled,
    list_sessions,
    provision::{ensure_private_dir, find_vnc},
    reboot_session, remove_session, run_supervisor, send_control, session_dir_for,
    start_session_service, stop_session,
    systemd::{ensure_user_unit, start_session_unit},
    unit_name, unit_state_summary,
};

const DEFAULT_STOP_TIMEOUT: u64 = 25;

#[derive(Parser)]
#[command(name = "vvv", about = "Rootless VMM and streamer supervisor")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Provision and run a VM session alongside its supervised `vvv-vnc` and `vvv-rdp` streamers.
    Up(UpArgs),
    /// List guest state, resources, uptime and SSH endpoints. See `vvv streamer` for listeners.
    Ps {
        /// Show only running sessions.
        #[arg(long)]
        running: bool,
    },
    /// Show detailed PIDs, ports, and configuration for a session.
    Status {
        /// Session name.
        session: String,
    },
    /// View or follow logs (`session`, `vm`, `bridge`, `gpu`, `vnc`, `rdp`, `net`).
    Logs(LogsArgs),
    /// View or follow the guest serial console (`ttyS0`).
    Console {
        /// Session name.
        session: String,
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
    },
    /// List all streamers, or manage mux services and per-session streamers.
    #[command(after_help = "Actions target mux by default. Name sessions after the action to target their direct streamers.

  vvv streamer enable --now
  vvv streamer restart --rdp
  vvv streamer restart --rdp arch-gnome")]
    Streamer {
        #[command(subcommand)]
        action: Option<streamer::Action>,
    },
    /// Connect over SSH using the session's forwarded `:22` port (`vvv ssh [user@]<session> [-- args...]`).
    Ssh {
        /// `<session>` or `<user>@<session>`.
        target: String,
        /// Extra arguments passed directly to `ssh`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        ssh_args: Vec<String>,
    },
    /// Create or update the Apple Screen Sharing SRP verifier for a session.
    SetPassword {
        /// Session name.
        session: String,
        #[arg(short, long)]
        user: Option<String>,
        #[arg(long)]
        password_file: Option<PathBuf>,
        #[arg(long)]
        iterations: Option<u32>,
    },
    /// Start saved sessions in the background without changing autostart.
    Start {
        /// Session name(s) to start.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
    },
    /// Gracefully shut down one or more running sessions (VM + streamers + bridge).
    Stop {
        /// Session name(s) to stop.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        #[arg(short = 't', long, default_value_t = DEFAULT_STOP_TIMEOUT)]
        timeout: u64,
    },
    /// Gracefully reboot one or more running guest VMs in-place without disconnecting viewers.
    Reboot {
        /// Session name(s) to reboot.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        #[arg(short = 't', long, default_value_t = 25)]
        timeout: u64,
    },
    /// Restart one or more sessions as `systemd --user` units (`vvv@<session>.service`).
    Restart {
        /// Session name(s) to restart.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        #[arg(short = 't', long, default_value_t = 25)]
        timeout: u64,
    },
    /// Enable autostart at login/boot via `systemctl --user enable vvv@<session>.service`.
    Enable {
        /// Session name(s) to enable.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        /// Also start stopped sessions in the background.
        #[arg(long)]
        now: bool,
    },
    /// Disable autostart via `systemctl --user disable vvv@<session>.service`.
    Disable {
        /// Session name(s) to disable.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        /// Also shut down running sessions gracefully.
        #[arg(long)]
        now: bool,
    },
    /// Remove one or more session directories (pass `-f` to stop running sessions first).
    Rm {
        /// Session name(s) to remove.
        #[arg(required = true, num_args = 1..)]
        sessions: Vec<String>,
        /// Stop running session(s) before removing.
        #[arg(short, long)]
        force: bool,
        #[arg(short = 't', long, default_value_t = 15)]
        timeout: u64,
    },
}

#[derive(Args)]
struct UpArgs {
    /// Session name (letters, digits, `-`, `_`).
    session: String,
    /// Built-in guest profile (`kde` or `debian`).
    #[arg(short = 'P', long)]
    profile: Option<ProfileKind>,
    /// Custom guest kernel path (when not using `--profile`).
    #[arg(long)]
    kernel: Option<PathBuf>,
    /// Custom writable guest root disk path (when not using `--profile`).
    #[arg(long)]
    disk: Option<PathBuf>,
    /// Prepared VMApple guest directory (created with `tools/vmapple/prepare`).
    #[arg(long, conflicts_with_all = ["profile", "kernel", "disk", "initrd", "extra_disks", "cmdline"])]
    vmapple: Option<PathBuf>,
    /// Optional custom initramfs path.
    #[arg(long)]
    initrd: Option<PathBuf>,
    /// Additional block devices (`PATH` or `ro:PATH`).
    #[arg(long = "extra-disk")]
    extra_disks: Vec<String>,
    /// Start and manage the session via `systemd --user` (`vvv@<session>.service`).
    #[arg(short = 'd', long)]
    detach: bool,
    /// Which streamers `vvv` should start and supervise (`both`, `vnc`, `rdp`, or `none`).
    #[arg(long)]
    streamers: Option<StreamerSelection>,
    /// Accept development credentials (`user` / `pass`) on `vvv-vnc`.
    #[arg(long)]
    dev_login: bool,
    /// Use CPU-copied SHM scanouts instead of zero-copy GPU DMA-BUF capture.
    #[arg(long)]
    shm: bool,
    /// Guest vCPU count (new VMApple sessions default to 8, maximum 16).
    #[arg(short = 'c', long)]
    cpus: Option<u32>,
    /// Guest memory (`16384`, `16G`, `24G`, `8192M`).
    #[arg(short = 'm', long, value_parser = parse_mem_mib)]
    mem: Option<u32>,
    /// Request transparent huge pages for guest RAM (default off).
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    hugepages: Option<bool>,
    /// Cap guest Vulkan VRAM usage (`4096`, `4G`, `2048M`; omit for uncapped).
    #[arg(long, value_parser = parse_mem_mib)]
    vram: Option<u32>,
    /// Virtio-balloon free-page reporting (`auto`, `on`, `off`).
    #[arg(long)]
    balloon: Option<AutoBool>,
    /// Use `O_DIRECT` for the guest root block device (`auto`, `on`, `off`).
    #[arg(long)]
    direct_block: Option<AutoBool>,
    /// Maximum virtual display refresh rate in Hz (`24..=120`, default 60 for macOS and 120 for Linux).
    #[arg(long, value_parser = clap::value_parser!(u32).range(24..=120))]
    max_fps: Option<u32>,
    #[command(flatten)]
    network: Option<NetworkArgs>,
    /// Bind IP applied to both VNC (`:5990`) and RDP (`:3389`), e.g. `--bind ::` or `--bind 0.0.0.0`.
    #[arg(long)]
    bind: Option<IpAddr>,
    /// Explicit `vvv-vnc` TCP listen address (default `127.0.0.1:5990`).
    #[arg(long)]
    vnc_listen: Option<SocketAddr>,
    /// `vvv-vnc` UDP media base port (default `5992`).
    #[arg(long)]
    media_port: Option<u16>,
    /// Force HEVC 4:2:0 on `vvv-vnc` instead of 4:4:4.
    #[arg(long)]
    apple_420: bool,
    /// Explicit `vvv-rdp` TCP listen address (default `127.0.0.1:3389`).
    #[arg(long)]
    rdp_listen: Option<SocketAddr>,
    /// Enable experimental two-picture RDP AVC444/AVC444v2 on `vvv-rdp`.
    #[arg(long)]
    rdp_444: bool,
    /// Force ClearCodec software encoding on `vvv-rdp`.
    #[arg(long)]
    rdp_software: bool,
    /// Override guest kernel command line.
    #[arg(long)]
    cmdline: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum LogComponent {
    Session,
    Vm,
    Bridge,
    Gpu,
    Vnc,
    Rdp,
    Net,
}

impl LogComponent {
    fn filename(self) -> &'static str {
        match self {
            Self::Session => "session.log",
            Self::Vm => "vm.log",
            Self::Bridge => "bridge.log",
            Self::Gpu => "gpu.log",
            Self::Vnc => "vnc.log",
            Self::Rdp => "rdp.log",
            Self::Net => "net.log",
        }
    }
}

#[derive(Args)]
struct LogsArgs {
    /// Session name.
    session: String,
    /// Optional component (`session`, `vm`, `bridge`, `gpu`, `vnc`, `rdp`, or `net`).
    #[arg(value_enum)]
    component: Option<LogComponent>,
    /// Explicit component flag (alias for the positional `[COMPONENT]`).
    #[arg(short = 'c', long = "component", value_enum, conflicts_with = "component")]
    component_flag: Option<LogComponent>,
    #[arg(short, long)]
    follow: bool,
    #[arg(short = 'n', long, default_value_t = 100)]
    lines: usize,
}

fn parse_mem_mib(raw: &str) -> Result<u32, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty memory size".into());
    }
    let lower = s.to_ascii_lowercase();
    let (num_str, mult) = if let Some(n) = lower.strip_suffix("gib").or_else(|| lower.strip_suffix('g')) {
        (n, 1024u64)
    } else if let Some(n) = lower.strip_suffix("mib").or_else(|| lower.strip_suffix('m')) {
        (n, 1u64)
    } else {
        (lower.as_str(), 1u64)
    };
    let val: u64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid memory size {raw:?} (examples: 16384, 16G, 8192M)"))?;
    let mib = val
        .checked_mul(mult)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 128)
        .ok_or_else(|| format!("memory size {raw:?} out of range (minimum 128M)"))?;
    Ok(mib)
}

#[derive(Args)]
struct NetworkArgs {
    /// Enable guest networking with the saved upstream settings.
    #[arg(long, conflicts_with = "no_net")]
    net: bool,
    /// Use socks5://IP:PORT or direct for outbound TCP and UDP.
    #[arg(long, conflicts_with = "no_net")]
    net_proxy: Option<String>,
    /// Read SOCKS5 username:password from this file.
    #[arg(long, conflicts_with = "no_net")]
    net_auth_file: Option<PathBuf>,
    /// Advertise this IP as a guest DNS resolver (one per family).
    #[arg(long, conflicts_with = "no_net")]
    net_dns: Vec<IpAddr>,
    #[arg(long, value_parser = clap::value_parser!(u16).range(1280..=1500), conflicts_with = "no_net")]
    net_mtu: Option<u16>,
    /// Map gateway TCP/UDP ports to host loopback, bypassing any proxy.
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true, conflicts_with = "no_net")]
    net_host_loopback: Option<bool>,
    /// Disable guest networking and clear published ports.
    #[arg(long)]
    no_net: bool,
    /// Publish host-to-guest ports (`[IP:]HOST:GUEST[/tcp|/udp]`, e.g. `-p 2222:22`).
    #[arg(short = 'p', long = "publish", conflicts_with = "no_net")]
    publish: Vec<String>,
    /// TCP forwarding list (e.g. `127.0.0.1/2222:22`).
    #[arg(long, conflicts_with = "no_net")]
    tcp_ports: Option<String>,
    /// UDP forwarding list.
    #[arg(long, conflicts_with = "no_net")]
    udp_ports: Option<String>,
}

impl NetworkArgs {
    fn apply(&self, net: &mut vvv::spec::NetSpec) -> Result<()> {
        if self.no_net {
            net.enabled = false;
            net.tcp_ports = None;
            net.udp_ports = None;
            return Ok(());
        }
        // Clap constructs this group only when a networking option was supplied.
        net.enabled = true;
        if let Some(proxy) = &self.net_proxy {
            net.proxy = if proxy == "direct" {
                None
            } else {
                Some(
                    proxy
                        .strip_prefix("socks5://")
                        .context("expected socks5://IP:PORT or direct")?
                        .parse()
                        .context("expected numeric SOCKS5 endpoint")?,
                )
            };
            net.auth_file = None;
        }
        if let Some(file) = &self.net_auth_file {
            net.auth_file = Some(path::absolute(file)?);
        }
        if let Some(mtu) = self.net_mtu {
            net.mtu = Some(mtu);
        }
        if let Some(enable) = self.net_host_loopback {
            net.host_loopback = enable;
        }
        if !self.net_dns.is_empty() {
            net.dns4 = None;
            net.dns6 = None;
        }
        for addr in &self.net_dns {
            match addr {
                IpAddr::V4(ip) => net.dns4 = Some(*ip),
                IpAddr::V6(ip) => net.dns6 = Some(*ip),
            }
        }
        let mut tcp_list: Vec<_> = self.tcp_ports.iter().cloned().collect();
        let mut udp_list: Vec<_> = self.udp_ports.iter().cloned().collect();
        for pub_spec in &self.publish {
            let (is_udp, rule) = vvv_net_config::publish(pub_spec)
                .with_context(|| format!("invalid published port {pub_spec:?}"))?;
            if is_udp {
                udp_list.push(rule);
            } else {
                tcp_list.push(rule);
            }
        }
        if !tcp_list.is_empty() {
            net.tcp_ports = Some(tcp_list.join(","));
        }
        if !udp_list.is_empty() {
            net.udp_ports = Some(udp_list.join(","));
        }
        net.validate()
    }
}

fn build_session_spec(session_dir: &Path, args: &UpArgs) -> Result<SessionSpec> {
    ensure!(
        !(args.profile.is_some() && (args.kernel.is_some() || args.disk.is_some())),
        "specify either -P/--profile or --kernel/--disk, not both"
    );

    let conf_path = session_dir.join("session.conf");
    let mut spec = if let Some(guest_dir) = &args.vmapple {
        SessionSpec::for_vmapple(&args.session, path::absolute(guest_dir)?)
    } else if let Some(profile) = args.profile {
        SessionSpec::for_profile(&args.session, profile)
    } else if args.kernel.is_some() || args.disk.is_some() {
        let kernel = path::absolute(
            args.kernel
                .as_ref()
                .context("supply both --kernel and --disk for a custom guest")?,
        )?;
        let disk = path::absolute(
            args.disk
                .as_ref()
                .context("supply both --kernel and --disk for a custom guest")?,
        )?;
        let initrd = args.initrd.as_ref().map(path::absolute).transpose()?;
        SessionSpec::for_custom(&args.session, kernel, disk, initrd)
    } else if conf_path.is_file() {
        SessionSpec::load(&conf_path)?
    } else if session_dir.join("kde.img").is_file() {
        SessionSpec::for_profile(&args.session, ProfileKind::Kde)
    } else if session_dir.join("debian.img").is_file() {
        SessionSpec::for_profile(&args.session, ProfileKind::Debian)
    } else {
        bail!(
            "new session {:?}: specify `-P kde|debian` or `--kernel PATH --disk PATH`",
            args.session
        );
    };

    if let Some(initrd) = &args.initrd {
        spec.initrd = Some(path::absolute(initrd)?);
    }
    if !args.extra_disks.is_empty() {
        spec.extra_disks = args
            .extra_disks
            .iter()
            .map(|raw| -> Result<DiskSpec> {
                let (p, ro) = if let Some(rest) = raw.strip_prefix("ro:") {
                    (Path::new(rest), true)
                } else if let Some(rest) = raw.strip_prefix("rw:") {
                    (Path::new(rest), false)
                } else {
                    (Path::new(raw.as_str()), false)
                };
                Ok(DiskSpec {
                    path: path::absolute(p)?,
                    read_only: ro,
                })
            })
            .collect::<Result<Vec<_>>>()?;
    }
    if let Some(streamers) = args.streamers {
        spec.apply_streamers(streamers);
    }
    if args.dev_login {
        spec.vnc.dev_login = true;
    }
    if args.shm {
        spec.shm = true;
    }
    if let Some(cpus) = args.cpus {
        spec.cpus = cpus;
    }
    if let Some(mem) = args.mem {
        spec.mem_mib = mem;
    }
    if let Some(hugepages) = args.hugepages {
        spec.hugepages = hugepages;
    }
    if let Some(vram) = args.vram {
        spec.vram_mib = Some(vram);
    }
    if let Some(balloon) = args.balloon {
        spec.balloon = balloon;
    }
    if let Some(direct_block) = args.direct_block {
        spec.direct_block = direct_block;
    }
    if let Some(fps) = args.max_fps {
        spec.max_fps = fps;
    }

    if let Some(network) = &args.network {
        network.apply(&mut spec.net)?;
    }

    if let Some(bind_ip) = args.bind {
        spec.vnc.listen = SocketAddr::new(bind_ip, spec.vnc.listen.port());
        spec.rdp.listen = SocketAddr::new(bind_ip, spec.rdp.listen.port());
    }
    if let Some(addr) = args.vnc_listen {
        spec.vnc.listen = addr;
    }
    if let Some(port) = args.media_port {
        spec.vnc.media_port = port;
    }
    if args.apple_420 {
        spec.vnc.apple_420 = true;
    }
    if let Some(addr) = args.rdp_listen {
        spec.rdp.listen = addr;
    }
    if args.rdp_444 {
        spec.rdp.rdp_444 = true;
    }
    if args.rdp_software {
        spec.rdp.software = true;
    }
    if let Some(cmd) = &args.cmdline {
        spec.cmdline = cmd.clone();
    }
    spec.validate_guest()?;
    Ok(spec)
}

fn load_saved_session(session_dir: &Path, session: &str) -> Result<SessionSpec> {
    let conf = session_dir.join("session.conf");
    ensure!(
        conf.is_file(),
        "session {session:?} has no saved configuration. Run `vvv up {session} ...` first"
    );
    let spec = SessionSpec::load(&conf).with_context(|| format!("loading session {session:?}"))?;
    ensure!(
        spec.name == session,
        "expected session {session:?} in {}, found {:?}",
        conf.display(),
        spec.name
    );
    Ok(spec)
}

fn report_started(session_dir: &Path, unit: &str) -> Result<()> {
    let sup_pid =
        probe_locked_supervisor_pid(session_dir)?.map_or_else(|| "-".into(), |p| p.to_string());
    println!("Started {unit} (supervisor pid {sup_pid})");
    if let Ok(rep) = send_control(session_dir, &ControlCommand::Status, Duration::from_secs(2)) {
        for line in rep.lines {
            println!("  {line}");
        }
    }
    Ok(())
}

fn start_saved_session(workspace: &Path, session: &str, exe: &Path, enable: bool) -> Result<()> {
    let dir = session_dir_for(workspace, session)?;
    load_saved_session(&dir, session)?;
    let running = probe_locked_supervisor_pid(&dir)?;
    if enable {
        let unit = enable_session_service(workspace, &dir, session, exe)?;
        println!("enabled {unit}");
    } else if running.is_none() {
        ensure_user_unit(workspace, exe)?;
    }
    if let Some(pid) = running {
        println!("{session}: already running (supervisor pid {pid})");
        return Ok(());
    }
    let unit = start_session_unit(&dir, session)?;
    report_started(&dir, &unit)
}

fn stop_named_session(workspace: &Path, session: &str, timeout: u64) -> Result<()> {
    let dir = session_dir_for(workspace, session)?;
    if stop_session(&dir, session, timeout)? {
        println!("stopped {session}");
    } else {
        println!("{session}: not running");
    }
    Ok(())
}

fn tail_file(path: &Path, last_lines: usize, follow: bool) -> Result<()> {
    let raw = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let content = String::from_utf8_lossy(&raw);
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(last_lines);
    for line in &all[start..] {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }
    let mut file = File::open(path)?;
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut buf = Vec::new();
    loop {
        file.seek(SeekFrom::Start(pos))?;
        buf.clear();
        let n = file.read_to_end(&mut buf)?;
        if n > 0 {
            print!("{}", String::from_utf8_lossy(&buf));
            pos += n as u64;
        } else {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn print_table<const N: usize>(rows: &[[String; N]]) {
    let widths: [usize; N] =
        std::array::from_fn(|i| rows.iter().map(|row| row[i].len()).max().unwrap_or(0));
    for row in rows {
        for (field, width) in row.iter().zip(widths).take(N - 1) {
            print!("{field:<width$}  ");
        }
        println!("{}", row[N - 1]);
    }
}

fn print_ps_table(sessions: Vec<vvv::SessionSummary>) {
    let mut rows = vec![
        [
            "NAME", "STATE", "PROFILE", "CPUS", "MEMORY", "UPTIME", "SSH",
        ]
        .map(String::from),
    ];
    for s in sessions {
        let memory = match s.mem_mib {
            Some(mib) if mib % 1024 == 0 => format!("{}GiB", mib / 1024),
            Some(mib) => format!("{mib}MiB"),
            None => "-".into(),
        };
        rows.push([
            s.name,
            s.state,
            s.profile,
            s.cpus.map_or_else(|| "-".into(), |n| n.to_string()),
            memory,
            s.uptime,
            s.ssh.map_or_else(|| "-".into(), |addr| addr.to_string()),
        ]);
    }
    print_table(&rows);
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let workspace = find_workspace()?;

    match cli.command {
        Commands::Up(args) => {
            let session_dir = session_dir_for(&workspace, &args.session)?;
            let spec = build_session_spec(&session_dir, &args)?;
            if args.detach {
                let exe = env::current_exe()?;
                let unit = start_session_service(&workspace, &session_dir, &spec, &exe)?;
                report_started(&session_dir, &unit)
            } else {
                run_supervisor(&workspace, &session_dir, spec).await
            }
        }
        Commands::Ps { running } => {
            let mut sessions = list_sessions(&workspace)?;
            if running {
                sessions.retain(|s| s.running);
            }
            if sessions.is_empty() {
                println!(
                    "No sessions found in {}",
                    workspace.join(".local/sessions").display()
                );
                return Ok(());
            }
            print_ps_table(sessions);
            Ok(())
        }
        Commands::Status { session } => {
            let session_dir = session_dir_for(&workspace, &session)?;
            let unit_info = unit_state_summary(&session);
            let show_ports = || {
                if let Ok(spec) = SessionSpec::load(&session_dir.join("session.conf")) {
                    println!("configured_ports={}", format_ports_summary(&spec));
                }
            };
            let Some(sup_pid) = probe_locked_supervisor_pid(&session_dir)? else {
                match unit_info {
                    Some((active, enabled)) => {
                        println!(
                            "session {session}: stopped (unit={} {active}/{enabled})",
                            unit_name(&session)
                        );
                    }
                    None => println!("session {session}: stopped"),
                }
                show_ports();
                return Ok(());
            };
            match unit_info {
                Some((active, enabled)) => println!(
                    "supervisor_pid={sup_pid} unit={} ({active}/{enabled}) dir={}",
                    unit_name(&session),
                    session_dir.display()
                ),
                None => println!("supervisor_pid={sup_pid} dir={}", session_dir.display()),
            }
            let reply = send_control(
                &session_dir,
                &ControlCommand::Status,
                Duration::from_secs(3),
            )?;
            ensure!(reply.ok, "{}", reply.lines.join("\n"));
            for line in reply.lines {
                println!("{line}");
            }
            show_ports();
            Ok(())
        }
        Commands::Logs(args) => {
            let session_dir = session_dir_for(&workspace, &args.session)?;
            let comp = args
                .component
                .or(args.component_flag)
                .unwrap_or(LogComponent::Session);
            let log_path = session_dir.join("logs").join(comp.filename());
            tail_file(&log_path, args.lines, args.follow)
        }
        Commands::Console {
            session,
            follow,
            lines,
        } => {
            let session_dir = session_dir_for(&workspace, &session)?;
            let log_path = session_dir.join("logs/vm.log");
            tail_file(&log_path, lines, follow)
        }
        Commands::Streamer { action } => streamer::run(&workspace, action),
        Commands::Ssh { target, ssh_args } => {
            let (user_opt, session) = match target.split_once('@') {
                Some((u, s)) if !u.is_empty() => (Some(u), s),
                _ => (None, target.as_str()),
            };
            let session_dir = session_dir_for(&workspace, session)?;
            ensure!(
                probe_locked_supervisor_pid(&session_dir)?.is_some(),
                "session {session:?} is not running"
            );
            let spec = SessionSpec::load(&session_dir.join("session.conf"))?;
            let endpoint = spec.net.ssh_endpoint().with_context(|| {
                format!(
                    "session {session:?} has no TCP port forwarded to guest :22 (start with `-p 2222:22`)"
                )
            })?;
            let host = endpoint.ip();
            let dest = match user_opt {
                Some(u) => format!("{u}@{host}"),
                None => host.to_string(),
            };
            let err = StdCommand::new("ssh")
                .arg("-p")
                .arg(endpoint.port().to_string())
                .arg(dest)
                .args(ssh_args)
                .exec();
            Err(err.into())
        }
        Commands::SetPassword {
            session,
            user,
            password_file,
            iterations,
        } => {
            let session_dir = session_dir_for(&workspace, &session)?;
            ensure_private_dir(&session_dir)?;
            let vnc_bin = find_vnc(&workspace)?;
            let mut cmd = StdCommand::new(vnc_bin);
            cmd.arg("set-password")
                .arg("--srp-file")
                .arg(session_dir.join("verifier"));
            if let Some(u) = user {
                cmd.arg("--user").arg(u);
            }
            if let Some(pf) = password_file {
                cmd.arg("--password-file").arg(pf);
            }
            if let Some(it) = iterations {
                cmd.arg("--iterations").arg(it.to_string());
            }
            let status = cmd.status().context("running vvv-vnc set-password")?;
            if !status.success() {
                bail!("set-password failed with {status}");
            }
            Ok(())
        }
        Commands::Start { sessions } => {
            let exe = env::current_exe()?;
            for session in sessions {
                start_saved_session(&workspace, &session, &exe, false)?;
            }
            Ok(())
        }
        Commands::Stop { sessions, timeout } => {
            for session in sessions {
                stop_named_session(&workspace, &session, timeout)?;
            }
            Ok(())
        }
        Commands::Reboot { sessions, timeout } => {
            for session in sessions {
                let session_dir = session_dir_for(&workspace, &session)?;
                let msg = reboot_session(&session_dir, &session, timeout)?;
                if msg.is_empty() {
                    println!("rebooted {session}");
                } else {
                    println!("{session}: {msg}");
                }
            }
            Ok(())
        }
        Commands::Restart { sessions, timeout } => {
            let exe = env::current_exe()?;
            for session in sessions {
                let session_dir = session_dir_for(&workspace, &session)?;
                let spec = load_saved_session(&session_dir, &session)?;
                if stop_session(&session_dir, &session, timeout)? {
                    println!("stopped {session}");
                }
                let unit = start_session_service(&workspace, &session_dir, &spec, &exe)?;
                report_started(&session_dir, &unit)?;
            }
            Ok(())
        }
        Commands::Enable { sessions, now } => {
            let exe = env::current_exe().context("resolving current vvv executable")?;
            for session in sessions {
                if now {
                    start_saved_session(&workspace, &session, &exe, true)?;
                } else {
                    let dir = session_dir_for(&workspace, &session)?;
                    let unit = enable_session_service(&workspace, &dir, &session, &exe)?;
                    println!("enabled {unit}");
                }
            }
            if is_linger_enabled() == Some(false) {
                println!(
                    "hint: user lingering is disabled; run `sudo loginctl enable-linger $USER` so enabled sessions start at boot and survive logout"
                );
            }
            Ok(())
        }
        Commands::Disable { sessions, now } => {
            for session in sessions {
                if now {
                    let dir = session_dir_for(&workspace, &session)?;
                    ensure!(
                        dir.join("session.conf").is_file()
                            || probe_locked_supervisor_pid(&dir)?.is_some(),
                        "no saved or running session {session:?} in this workspace"
                    );
                }
                let unit = disable_session_service(&session)?;
                println!("disabled {unit}");
                if now {
                    stop_named_session(&workspace, &session, DEFAULT_STOP_TIMEOUT)?;
                }
            }
            Ok(())
        }
        Commands::Rm {
            sessions,
            force,
            timeout,
        } => {
            for session in sessions {
                let session_dir = session_dir_for(&workspace, &session)?;
                if force && stop_session(&session_dir, &session, timeout)? {
                    println!("stopped {session}");
                }
                remove_session(&session_dir)?;
                cleanup_session_unit(&session);
                println!("removed {session}");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmapple_up_conflicts_with_linux_flags_and_saves_ports() -> Result<()> {
        assert!(
            Cli::try_parse_from(["vvv", "up", "macos", "--vmapple", "/guests/macos", "--disk", "/x.img"])
                .is_err()
        );
        let cli = Cli::try_parse_from([
            "vvv",
            "up",
            "macos",
            "--vmapple",
            "/guests/macos",
            "--vnc-listen",
            "127.0.0.1:6090",
            "--media-port",
            "6092",
            "--rdp-listen",
            "127.0.0.1:3399",
            "-d",
        ])?;
        let Commands::Up(mut args) = cli.command else {
            unreachable!()
        };
        let spec = build_session_spec(Path::new("macos"), &args)?;
        assert_eq!(spec.vmapple.as_deref(), Some(Path::new("/guests/macos")));
        assert_eq!(spec.cpus, 8);
        assert_eq!(spec.max_fps, 60);
        assert_eq!(spec.vnc.listen.port(), 6090);
        assert_eq!(spec.vnc.media_port, 6092);
        assert_eq!(spec.rdp.listen.port(), 3399);
        assert_eq!(SessionSpec::parse(&spec.serialize())?, spec);
        args.cpus = Some(16);
        args.max_fps = Some(120);
        let spec = build_session_spec(Path::new("macos"), &args)?;
        assert_eq!(spec.cpus, 16);
        assert_eq!(spec.max_fps, 120);
        Ok(())
    }

    #[test]
    fn network_enablement_and_proxy_selection() -> Result<()> {
        let build = |options: &[&str]| -> Result<SessionSpec> {
            let cli = Cli::try_parse_from(["vvv", "up", "demo", "-P", "kde"].into_iter()
                .chain(options.iter().copied()))?;
            let Commands::Up(args) = cli.command else { unreachable!() };
            build_session_spec(Path::new("demo"), &args)
        };
        let spec = build(&["--net-proxy", "socks5://[::1]:1080", "--net-mtu", "1400",
            "--net-dns", "192.0.2.53", "--net-host-loopback"])?;
        assert_eq!(spec.net.proxy, Some("[::1]:1080".parse()?));
        assert!(spec.net.enabled);
        assert!(spec.net.host_loopback);
        let defaults = build(&[])?.net;
        assert!(defaults.enabled);
        assert!(!defaults.host_loopback);
        assert!(!build(&["--no-net"])?.net.enabled);
        assert!(build(&["--net-host-loopback=false"])?.net.enabled);
        assert!(build(&["--net", "--no-net"]).is_err());
        assert!(build(&["--no-net", "-p", "2222:22"]).is_err());
        assert!(build(&["--no-net", "--net-host-loopback"]).is_err());
        assert!(build(&["--net-backend", "rust"]).is_err());
        assert!(build(&["--net-proxy", "socks5://user:secret@127.0.0.1:1080"]).is_err());
        Ok(())
    }

    #[test]
    fn enabling_saved_network_preserves_upstream_settings() -> Result<()> {
        let mut saved = SessionSpec::for_profile("demo", ProfileKind::Kde);
        saved.net.enabled = false;
        saved.net.proxy = Some("[::1]:1080".parse()?);
        saved.net.auth_file = Some("/private/socks-file".into());
        saved.net.mtu = Some(1400);
        saved.net.dns4 = Some("192.0.2.53".parse()?);
        saved.net.host_loopback = true;

        let dir = env::temp_dir().join(format!("vvv-saved-net-{}", std::process::id()));
        fs::create_dir(&dir)?;
        saved.save(&dir.join("session.conf"))?;
        for (options, enabled) in [(vec![], false), (vec!["--net"], true)] {
            let cli = Cli::try_parse_from(["vvv", "up", "demo"].into_iter().chain(options))?;
            let Commands::Up(args) = cli.command else { unreachable!() };
            saved.net.enabled = enabled;
            assert_eq!(build_session_spec(&dir, &args)?.net, saved.net);
        }
        fs::remove_file(dir.join("session.conf"))?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn ssh_finds_guest_port_in_ranges_and_identity_rules() {
        let mut spec = SessionSpec::for_profile("demo", ProfileKind::Kde);
        spec.net.tcp_ports = Some("8080:80,::/2220-2223:20-23".into());
        assert_eq!(spec.net.ssh_endpoint(), Some("[::1]:2222".parse().unwrap()));
        spec.net.tcp_ports = Some("22".into());
        assert_eq!(
            spec.net.ssh_endpoint(),
            Some("127.0.0.1:22".parse().unwrap())
        );
        spec.net.enabled = false;
        assert_eq!(spec.net.ssh_endpoint(), None);
    }

    #[test]
    fn positional_cli_publish_bind_and_mem_suffix_work() -> Result<()> {
        let cli = Cli::try_parse_from([
            "vvv",
            "up",
            "demo",
            "-P",
            "kde",
            "--dev-login",
            "-m",
            "20G",
            "-c",
            "6",
            "--bind",
            "::",
            "-p",
            "2222:22",
            "-p",
            "127.0.0.1:8080:80/tcp",
            "-p",
            "5353:53/udp",
            "--max-fps",
            "90",
            "-d",
        ])?;
        let Commands::Up(args) = cli.command else {
            panic!("expected Up");
        };
        let dir = env::temp_dir().join(format!("vvv-cli-test-{}", std::process::id()));
        let spec = build_session_spec(&dir, &args)?;
        assert_eq!(spec.profile, Some(ProfileKind::Kde));
        assert_eq!(spec.mem_mib, 20 * 1024);
        assert_eq!(spec.cpus, 6);
        assert_eq!(spec.vnc.listen, "[::]:5990".parse().unwrap());
        assert_eq!(spec.rdp.listen, "[::]:3389".parse().unwrap());
        assert_eq!(
            spec.net.tcp_ports.as_deref(),
            Some("2222:22,127.0.0.1/8080:80")
        );
        assert_eq!(spec.net.udp_ports.as_deref(), Some("5353:53"));
        assert_eq!(spec.net.ssh_endpoint(), Some("127.0.0.1:2222".parse()?));
        Ok(())
    }

    #[test]
    fn logs_stop_rm_and_ssh_parse_positionally() -> Result<()> {
        let l1 = Cli::try_parse_from(["vvv", "logs", "-f", "debian-gnome", "vnc"])?;
        if let Commands::Logs(a) = l1.command {
            assert_eq!(a.session, "debian-gnome");
            assert_eq!(a.component, Some(LogComponent::Vnc));
            assert!(a.follow);
        } else {
            panic!("expected Logs");
        }

        let rm = Cli::try_parse_from(["vvv", "rm", "-f", "s1", "s2"])?;
        if let Commands::Rm {
            sessions, force, ..
        } = rm.command
        {
            assert!(force);
            assert_eq!(sessions, vec!["s1", "s2"]);
        } else {
            panic!("expected Rm");
        }

        let ssh = Cli::try_parse_from(["vvv", "ssh", "root@debian-gnome", "--", "uname", "-a"])?;
        if let Commands::Ssh { target, ssh_args } = ssh.command {
            assert_eq!(target, "root@debian-gnome");
            assert_eq!(ssh_args, vec!["uname", "-a"]);
        } else {
            panic!("expected Ssh");
        }

        let reboot = Cli::try_parse_from(["vvv", "reboot", "demo", "-t", "15"])?;
        if let Commands::Reboot { sessions, timeout } = reboot.command {
            assert_eq!(sessions, vec!["demo"]);
            assert_eq!(timeout, 15);
        } else {
            panic!("expected Reboot");
        }
        Ok(())
    }
}
