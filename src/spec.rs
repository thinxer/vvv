//! Typed VM & streamer session configuration persisted in `session.conf`.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fmt::Write as _,
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    str::FromStr,
};

pub const DEFAULT_VNC_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5990));
pub const DEFAULT_VNC_MEDIA_PORT: u16 = 5992;
pub const DEFAULT_RDP_LISTEN: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 3389));
pub const DEFAULT_CMDLINE: &str = "console=ttyS0 root=/dev/vda rw";
const DEFAULT_VMAPPLE_MAX_FPS: u32 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    Kde,
    Debian,
}

impl ProfileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kde => "kde",
            Self::Debian => "debian",
        }
    }
}

impl FromStr for ProfileKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "kde" => Ok(Self::Kde),
            "debian" => Ok(Self::Debian),
            other => bail!("unsupported profile {other:?} (expected kde or debian)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoBool {
    Auto,
    On,
    Off,
}

impl AutoBool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

impl FromStr for AutoBool {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Auto),
            "1" | "true" | "on" | "yes" => Ok(Self::On),
            "0" | "false" | "off" | "no" => Ok(Self::Off),
            other => bail!("invalid mode {other:?} (expected auto, on, or off)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamerSelection {
    Both,
    Vnc,
    Rdp,
    None,
}

impl FromStr for StreamerSelection {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "both" | "vnc,rdp" | "rdp,vnc" | "apple,rdp" | "rdp,apple" => Ok(Self::Both),
            "vnc" | "apple" => Ok(Self::Vnc),
            "rdp" => Ok(Self::Rdp),
            "none" | "off" => Ok(Self::None),
            other => bail!("invalid streamers {other:?} (expected both, vnc, rdp, or none)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSpec {
    pub path: PathBuf,
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetSpec {
    pub enabled: bool,
    pub proxy: Option<SocketAddr>,
    pub auth_file: Option<PathBuf>,
    pub mtu: Option<u16>,
    pub dns4: Option<Ipv4Addr>,
    pub dns6: Option<Ipv6Addr>,
    pub host_loopback: bool,
    pub tcp_ports: Option<String>,
    pub udp_ports: Option<String>,
}

impl NetSpec {
    /// Local endpoint of the first TCP forward to the guest's SSH port.
    pub fn ssh_endpoint(&self) -> Option<SocketAddr> {
        if !self.enabled {
            return None;
        }
        let (addr, _) = vvv_net_config::forwards(self.tcp_ports.as_deref()?)
            .ok()?
            .into_iter()
            .find(|&(_, guest)| guest == 22)?;
        let host = match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
            ip => ip,
        };
        Some(SocketAddr::new(host, addr.port()))
    }

    // Validate after CLI overrides so a user can repair old rules on startup.
    pub(crate) fn validate_forwards(&self) -> Result<()> {
        for (flag, rules) in [("--tcp-ports", &self.tcp_ports), ("--udp-ports", &self.udp_ports)] {
            if let Some(list) = rules {
                vvv_net_config::forwards(list).with_context(|| {
                    format!("invalid {flag} {list:?}, use [IP/]HOST[:GUEST] or {flag} none")
                })?;
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.proxy.is_some() || self.auth_file.is_none(), "SOCKS credentials require --net-proxy");
        ensure!(self.mtu.is_none_or(|n| (1280..=1500).contains(&n)), "invalid guest MTU");
        Ok(())
    }
}

impl Default for NetSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            proxy: None,
            auth_file: None,
            mtu: None,
            dns4: None,
            dns6: None,
            host_loopback: false,
            tcp_ports: None,
            udp_ports: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VncSpec {
    pub enabled: bool,
    pub listen: SocketAddr,
    pub media_port: u16,
    pub dev_login: bool,
    pub apple_420: bool,
}

impl Default for VncSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: DEFAULT_VNC_LISTEN,
            media_port: DEFAULT_VNC_MEDIA_PORT,
            dev_login: false,
            apple_420: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RdpSpec {
    pub enabled: bool,
    pub listen: SocketAddr,
    pub rdp_444: bool,
    pub software: bool,
}

impl Default for RdpSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: DEFAULT_RDP_LISTEN,
            rdp_444: false,
            software: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSpec {
    pub name: String,
    pub profile: Option<ProfileKind>,
    pub cpus: u32,
    pub mem_mib: u32,
    pub hugepages: bool,
    pub vram_mib: Option<u32>,
    pub balloon: AutoBool,
    pub direct_block: AutoBool,
    pub homogeneous_cpus: bool,
    pub cpu_affinity: Option<Vec<usize>>,
    pub vmapple: Option<PathBuf>,
    pub kernel: Option<PathBuf>,
    pub disk: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub extra_disks: Vec<DiskSpec>,
    pub cmdline: String,
    pub zink_env: bool,
    pub shm: bool,
    pub audio: bool,
    pub rtc: AutoBool,
    pub gamepad: bool,
    pub max_fps: u32,
    pub net: NetSpec,
    pub vnc: VncSpec,
    pub rdp: RdpSpec,
}

impl SessionSpec {
    pub fn for_profile(name: impl Into<String>, profile: ProfileKind) -> Self {
        Self {
            name: name.into(),
            profile: Some(profile),
            cpus: 8,
            mem_mib: 16_384,
            hugepages: false,
            vram_mib: None,
            balloon: AutoBool::Auto,
            direct_block: AutoBool::Auto,
            homogeneous_cpus: false,
            cpu_affinity: None,
            vmapple: None,
            kernel: None,
            disk: None,
            initrd: None,
            extra_disks: Vec::new(),
            cmdline: DEFAULT_CMDLINE.to_owned(),
            zink_env: true,
            shm: false,
            audio: true,
            rtc: AutoBool::Auto,
            gamepad: true,
            max_fps: 120,
            net: NetSpec::default(),
            vnc: VncSpec::default(),
            rdp: RdpSpec::default(),
        }
    }

    pub fn for_custom(
        name: impl Into<String>,
        kernel: PathBuf,
        disk: PathBuf,
        initrd: Option<PathBuf>,
    ) -> Self {
        Self {
            name: name.into(),
            profile: None,
            cpus: 8,
            mem_mib: 16_384,
            hugepages: false,
            vram_mib: None,
            balloon: AutoBool::Auto,
            direct_block: AutoBool::Auto,
            homogeneous_cpus: false,
            cpu_affinity: None,
            vmapple: None,
            kernel: Some(kernel),
            disk: Some(disk),
            initrd,
            extra_disks: Vec::new(),
            cmdline: DEFAULT_CMDLINE.to_owned(),
            zink_env: true,
            shm: false,
            audio: true,
            rtc: AutoBool::Auto,
            gamepad: true,
            max_fps: 120,
            net: NetSpec::default(),
            vnc: VncSpec::default(),
            rdp: RdpSpec::default(),
        }
    }

    pub fn for_vmapple(name: impl Into<String>, guest_dir: PathBuf) -> Self {
        let mut spec = Self::for_profile(name, ProfileKind::Kde);
        spec.profile = None;
        spec.vmapple = Some(guest_dir);
        // On shared hosts, oversubscribed macOS vCPUs can spend seconds
        // spinning while the desktop and SSH stop responding.
        spec.cpus = 8;
        spec.mem_mib = 8192;
        spec.max_fps = DEFAULT_VMAPPLE_MAX_FPS;
        spec.cmdline.clear();
        spec.zink_env = false;
        spec.gamepad = false;
        spec
    }

    pub fn validate_guest(&self) -> Result<()> {
        if self.vmapple.is_some() {
            ensure!(
                self.cpus > 0 && self.cpus <= 16,
                "VMApple supports 1 to 16 CPUs"
            );
            ensure!(
                (3072..=65536).contains(&self.mem_mib) && self.mem_mib.is_multiple_of(1024),
                "VMApple requires 3 to 64 whole GiB of RAM"
            );
            ensure!(
                self.profile.is_none()
                    && self.kernel.is_none()
                    && self.disk.is_none()
                    && self.initrd.is_none()
                    && self.extra_disks.is_empty()
                    && self.cmdline.is_empty(),
                "VMApple cannot use Linux boot options or extra disks"
            );
        }
        Ok(())
    }

    pub fn apply_streamers(&mut self, selection: StreamerSelection) {
        match selection {
            StreamerSelection::Both => {
                self.vnc.enabled = true;
                self.rdp.enabled = true;
            }
            StreamerSelection::Vnc => {
                self.vnc.enabled = true;
                self.rdp.enabled = false;
            }
            StreamerSelection::Rdp => {
                self.vnc.enabled = false;
                self.rdp.enabled = true;
            }
            StreamerSelection::None => {
                self.vnc.enabled = false;
                self.rdp.enabled = false;
            }
        }
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# vvv session configuration");
        write_kv(&mut out, "name", &self.name);
        if let Some(p) = self.profile {
            write_kv(&mut out, "profile", p.as_str());
        }
        let _ = writeln!(out, "cpus = {}", self.cpus);
        let _ = writeln!(out, "mem_mib = {}", self.mem_mib);
        if self.hugepages {
            out.push_str("hugepages = true\n");
        }
        if let Some(vram) = self.vram_mib {
            let _ = writeln!(out, "vram_mib = {vram}");
        }
        write_kv(&mut out, "balloon", self.balloon.as_str());
        write_kv(&mut out, "direct_block", self.direct_block.as_str());
        let _ = writeln!(out, "homogeneous_cpus = {}", self.homogeneous_cpus);
        if let Some(aff) = &self.cpu_affinity {
            let csv: Vec<String> = aff.iter().map(ToString::to_string).collect();
            write_kv(&mut out, "cpu_affinity", &csv.join(","));
        }
        if let Some(p) = &self.vmapple {
            write_kv(&mut out, "vmapple", &p.to_string_lossy());
        }
        if let Some(p) = &self.kernel {
            write_kv(&mut out, "kernel", &p.to_string_lossy());
        }
        if let Some(p) = &self.disk {
            write_kv(&mut out, "disk", &p.to_string_lossy());
        }
        if let Some(p) = &self.initrd {
            write_kv(&mut out, "initrd", &p.to_string_lossy());
        }
        for disk in &self.extra_disks {
            let tag = if disk.read_only { "ro:" } else { "rw:" };
            write_kv(
                &mut out,
                "extra_disk",
                &format!("{tag}{}", disk.path.to_string_lossy()),
            );
        }
        write_kv(&mut out, "cmdline", &self.cmdline);
        let _ = writeln!(out, "zink_env = {}", self.zink_env);
        let _ = writeln!(out, "shm = {}", self.shm);
        let _ = writeln!(out, "audio = {}", self.audio);
        write_kv(&mut out, "rtc", self.rtc.as_str());
        let _ = writeln!(out, "gamepad = {}", self.gamepad);
        let _ = writeln!(out, "max_fps = {}", self.max_fps);
        write_kv(&mut out, "net.mode", if self.net.enabled { "on" } else { "off" });
        writeln!(out, "net.host_loopback = {}", self.net.host_loopback).unwrap();
        if let Some(proxy) = self.net.proxy {
            write_kv(&mut out, "net.proxy", &proxy.to_string());
        }
        if let Some(path) = &self.net.auth_file {
            write_kv(&mut out, "net.auth_file", &path.to_string_lossy());
        }
        if let Some(mtu) = self.net.mtu {
            writeln!(out, "net.mtu = {mtu}").unwrap();
        }
        if let Some(ip) = self.net.dns4 {
            writeln!(out, "net.dns4 = {ip}").unwrap();
        }
        if let Some(ip) = self.net.dns6 {
            writeln!(out, "net.dns6 = {ip}").unwrap();
        }
        if let Some(tcp) = &self.net.tcp_ports {
            write_kv(&mut out, "net.tcp_ports", tcp);
        }
        if let Some(udp) = &self.net.udp_ports {
            write_kv(&mut out, "net.udp_ports", udp);
        }
        let _ = writeln!(out, "vnc.enabled = {}", self.vnc.enabled);
        write_kv(&mut out, "vnc.listen", &self.vnc.listen.to_string());
        let _ = writeln!(out, "vnc.media_port = {}", self.vnc.media_port);
        let _ = writeln!(out, "vnc.dev_login = {}", self.vnc.dev_login);
        let _ = writeln!(out, "vnc.apple_420 = {}", self.vnc.apple_420);
        let _ = writeln!(out, "rdp.enabled = {}", self.rdp.enabled);
        write_kv(&mut out, "rdp.listen", &self.rdp.listen.to_string());
        let _ = writeln!(out, "rdp.rdp_444 = {}", self.rdp.rdp_444);
        let _ = writeln!(out, "rdp.software = {}", self.rdp.software);
        out
    }

    pub fn parse(input: &str) -> Result<Self> {
        let mut spec = Self::for_profile("default", ProfileKind::Kde);
        spec.profile = None;
        let mut saw_name = false;
        let mut saw_max_fps = false;
        let mut legacy_passt = false;
        for (lineno, raw_line) in input.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                bail!("line {}: expected key = value", lineno + 1);
            };
            let key = k.trim();
            let val = unescape_val(v.trim())?;
            match key {
                "name" => {
                    spec.name = val;
                    saw_name = true;
                }
                "profile" => spec.profile = Some(val.parse()?),
                "cpus" => spec.cpus = val.parse().context("invalid cpus")?,
                "mem_mib" => spec.mem_mib = val.parse().context("invalid mem_mib")?,
                "hugepages" => spec.hugepages = val.parse().context("invalid hugepages")?,
                "vram_mib" => {
                    if val.is_empty() || val == "0" {
                        spec.vram_mib = None;
                    } else {
                        spec.vram_mib = Some(val.parse().context("invalid vram_mib")?);
                    }
                }
                "balloon" => spec.balloon = val.parse()?,
                "direct_block" => spec.direct_block = val.parse()?,
                "homogeneous_cpus" => spec.homogeneous_cpus = val.parse()?,
                "cpu_affinity" => {
                    if val.is_empty() {
                        spec.cpu_affinity = None;
                    } else {
                        let parsed: Result<Vec<usize>, _> =
                            val.split(',').map(|s| s.trim().parse::<usize>()).collect();
                        spec.cpu_affinity = Some(parsed.context("invalid cpu_affinity")?);
                    }
                }
                "vmapple" => spec.vmapple = Some(val.into()),
                "kernel" => spec.kernel = Some(PathBuf::from(val)),
                "disk" => spec.disk = Some(PathBuf::from(val)),
                "initrd" => spec.initrd = Some(PathBuf::from(val)),
                "extra_disk" => {
                    if let Some(rest) = val.strip_prefix("ro:") {
                        spec.extra_disks.push(DiskSpec {
                            path: PathBuf::from(rest),
                            read_only: true,
                        });
                    } else if let Some(rest) = val.strip_prefix("rw:") {
                        spec.extra_disks.push(DiskSpec {
                            path: PathBuf::from(rest),
                            read_only: false,
                        });
                    } else {
                        spec.extra_disks.push(DiskSpec {
                            path: PathBuf::from(val),
                            read_only: false,
                        });
                    }
                }
                "cmdline" => spec.cmdline = val,
                "zink_env" => spec.zink_env = val.parse()?,
                "shm" => spec.shm = val.parse()?,
                "audio" => spec.audio = val.parse()?,
                "rtc" => spec.rtc = val.parse()?,
                "gamepad" => spec.gamepad = val.parse()?,
                "max_fps" => {
                    spec.max_fps = val.parse()?;
                    saw_max_fps = true;
                }
                // Older sessions used "auto" and stored a backend selector.
                "net.mode" => spec.net.enabled = val.parse::<AutoBool>()? != AutoBool::Off,
                "net.backend" => match val.as_str() {
                    "rust" => legacy_passt = false,
                    "passt" => legacy_passt = true,
                    _ => bail!("invalid network backend {val:?}"),
                },
                "net.proxy" => spec.net.proxy = Some(val.parse()?),
                "net.auth_file" => spec.net.auth_file = Some(val.into()),
                "net.mtu" => spec.net.mtu = Some(val.parse()?),
                "net.dns4" => spec.net.dns4 = Some(val.parse()?),
                "net.dns6" => spec.net.dns6 = Some(val.parse()?),
                "net.host_loopback" => spec.net.host_loopback = val.parse()?,
                "net.tcp_ports" => spec.net.tcp_ports = Some(val),
                "net.udp_ports" => spec.net.udp_ports = Some(val),
                "vnc.enabled" => spec.vnc.enabled = val.parse()?,
                "vnc.listen" => spec.vnc.listen = val.parse().context("invalid vnc.listen")?,
                "vnc.media_port" => spec.vnc.media_port = val.parse()?,
                "vnc.dev_login" => spec.vnc.dev_login = val.parse()?,
                "vnc.apple_420" => spec.vnc.apple_420 = val.parse()?,
                // Older launchers saved this for every session. HDR is now negotiated.
                "vnc.apple_hdr" => {
                    val.parse::<bool>()?;
                }
                "rdp.enabled" => spec.rdp.enabled = val.parse()?,
                "rdp.listen" => spec.rdp.listen = val.parse().context("invalid rdp.listen")?,
                "rdp.rdp_444" => spec.rdp.rdp_444 = val.parse()?,
                "rdp.software" => spec.rdp.software = val.parse()?,
                other => bail!("line {}: unknown session key {other:?}", lineno + 1),
            }
        }
        ensure!(saw_name, "missing 'name' in session.conf");
        if spec.vmapple.is_some() && !saw_max_fps {
            spec.max_fps = DEFAULT_VMAPPLE_MAX_FPS;
        }
        ensure!(spec.cpus > 0, "cpus must be >= 1");
        ensure!(spec.mem_mib >= 128, "mem_mib must be >= 128");
        if let Some(vram) = spec.vram_mib {
            ensure!(vram >= 64, "vram_mib must be >= 64");
        }
        ensure!(
            (24..=120).contains(&spec.max_fps),
            "max_fps must be between 24 and 120"
        );
        spec.validate_guest()?;
        spec.net.validate()?;
        if legacy_passt {
            tracing::warn!(session = %spec.name, "passt support was removed. The next save will migrate this session to vvv-net");
        }
        Ok(spec)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("conf.tmp");
        fs::write(&tmp, self.serialize())
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("renaming {}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text)
    }
}

fn write_kv(out: &mut String, key: &str, val: &str) {
    let mut escaped = String::with_capacity(val.len() + 2);
    escaped.push('"');
    for ch in val.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            c => escaped.push(c),
        }
    }
    escaped.push('"');
    let _ = writeln!(out, "{key} = {escaped}");
}

pub(crate) fn unescape_val(raw: &str) -> Result<String> {
    if !(raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2) {
        return Ok(raw.to_owned());
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => bail!("unsupported escape \\{other}"),
                None => bail!("dangling backslash in quoted string"),
            }
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_network_settings_migrate_on_save() {
        for backend in ["rust", "passt"] {
            for (mode, enabled) in [("auto", true), ("on", true), ("off", false)] {
                let old = format!("name = demo\nnet.backend = {backend}\nnet.mode = {mode}\nnet.tcp_ports = 2222:22");
                let spec = SessionSpec::parse(&old).unwrap();
                assert_eq!(spec.net.enabled, enabled);
                assert_eq!(spec.net.tcp_ports.as_deref(), Some("2222:22"));
                let updated = spec.serialize();
                assert!(!updated.contains("net.backend"));
                assert!(!updated.contains("net.mode = \"auto\""));
                assert_eq!(SessionSpec::parse(&updated).unwrap(), spec);
            }
        }
        assert!(SessionSpec::parse("name = demo\nnet.backend = other").is_err());
    }

    #[test]
    fn legacy_apple_hdr_settings_are_dropped_on_save() {
        for enabled in [false, true] {
            let old = format!("name = demo\nvnc.apple_hdr = {enabled}\nvnc.apple_420 = true");
            let spec = SessionSpec::parse(&old).unwrap();
            assert!(spec.vnc.apple_420);
            assert!(!spec.serialize().contains("vnc.apple_hdr"));
            assert_eq!(SessionSpec::parse(&spec.serialize()).unwrap(), spec);
        }
    }

    #[test]
    fn refresh_defaults_follow_the_guest_and_preserve_explicit_rates() -> Result<()> {
        let apple = "name = mac\nvmapple = /guests/macos\ncmdline = \"\"\n";
        assert_eq!(SessionSpec::parse(apple)?.max_fps, 60);
        let linux = SessionSpec::parse("name = linux\nprofile = kde")?;
        assert_eq!(linux.max_fps, 120);
        let saved = SessionSpec::parse(&format!("max_fps = 120\n{apple}"))?;
        assert_eq!(saved.max_fps, 120);
        assert_eq!(SessionSpec::parse(&saved.serialize())?, saved);
        Ok(())
    }

    #[test]
    fn vmapple_session_roundtrips_and_validates() {
        let mut spec = SessionSpec::for_vmapple("macos", "/guests/macos".into());
        assert!(spec.net.enabled && spec.audio);
        assert_eq!(SessionSpec::parse(&spec.serialize()).unwrap(), spec);
        spec.net.enabled = false;
        assert_eq!(SessionSpec::parse(&spec.serialize()).unwrap(), spec);
        spec.cpus = 17;
        assert!(spec.validate_guest().is_err());
        spec.cpus = 16;
        spec.disk = Some("/linux.img".into());
        assert!(SessionSpec::parse(&spec.serialize()).is_err());
    }

    #[test]
    fn session_spec_roundtrips_all_fields() {
        let mut spec = SessionSpec::for_custom(
            "demo_1",
            "/boot/vmlinux".into(),
            "/disks/root.img".into(),
            Some("/boot/initrd.img".into()),
        );
        spec.cpus = 6;
        spec.mem_mib = 8192;
        spec.hugepages = true;
        spec.vram_mib = Some(4096);
        spec.balloon = AutoBool::On;
        spec.direct_block = AutoBool::Off;
        spec.homogeneous_cpus = true;
        spec.cpu_affinity = Some(vec![4, 5, 6, 7]);
        spec.extra_disks.push(DiskSpec {
            path: "/disks/data:with:colons.img".into(),
            read_only: true,
        });
        spec.cmdline = "console=ttyS0 root=/dev/vda rw quiet".into();
        spec.shm = true;
        spec.net.enabled = false;
        spec.net.proxy = Some("[::1]:1080".parse().unwrap());
        spec.net.auth_file = Some("/private/socks-file".into());
        spec.net.mtu = Some(1400);
        spec.net.dns4 = Some("192.0.2.1".parse().unwrap());
        spec.net.dns6 = Some("2001:db8::1".parse().unwrap());
        spec.net.host_loopback = true;
        spec.net.tcp_ports = Some("127.0.0.1/2222:22".into());
        spec.vnc.dev_login = true;
        spec.vnc.apple_420 = true;
        spec.rdp.rdp_444 = true;

        let encoded = spec.serialize();
        let decoded = SessionSpec::parse(&encoded).unwrap();
        assert_eq!(decoded, spec);
    }
}
