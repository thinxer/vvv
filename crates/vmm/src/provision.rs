//! Pure-Rust VM provisioning, CoW disk staging, initramfs overlays, and host capability probes.
use crate::{
    cpio::{CpioEntry, append_newc_overlay},
    spec::{AutoBool, DiskSpec, ProfileKind, SessionSpec},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

const FICLONE: libc::c_ulong = 0x4004_9409;
const VIRTIO_TABLET_JSON: &str = include_str!("../../../guest/virtio-tablet.json");
const VIRTIO_GAMEPAD_JSON: &str = include_str!("../../../guest/virtio-gamepad.json");

pub fn validate_session_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "session names accept letters, digits, hyphens, and underscores"
    );
    Ok(())
}

pub fn find_workspace() -> Result<PathBuf> {
    if let Some(path) = env::var_os("VVV_ROOT") {
        return fs::canonicalize(path).context("canonicalizing VVV_ROOT");
    }
    for start in [env::current_exe().ok(), env::current_dir().ok()]
        .into_iter()
        .flatten()
    {
        for dir in start.ancestors() {
            if dir.join("crates/vmm/Cargo.toml").is_file()
                && dir.join("crates/bridge/Cargo.toml").is_file()
            {
                return Ok(dir.to_owned());
            }
        }
    }
    bail!("cannot locate vvv workspace; set VVV_ROOT")
}

pub fn sessions_root(workspace: &Path) -> PathBuf {
    workspace.join(".local/sessions")
}

pub fn session_dir_for(workspace: &Path, name: &str) -> Result<PathBuf> {
    validate_session_name(name)?;
    Ok(sessions_root(workspace).join(name))
}

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Clone `src` to `dst` using `FICLONE` CoW reflink when supported, falling back to a sparse copy.
pub fn clone_or_sparse_copy(src: &Path, dst: &Path) -> Result<()> {
    let parent = dst.parent().context("destination has no parent")?;
    ensure_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".{}.staging.{}",
        dst.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        let mut src_file =
            File::open(src).with_context(|| format!("opening {}", src.display()))?;
        let mut dst_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;

        let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
        if rc != 0 {
            let mut buf = vec![0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                let n = src_file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                if slice.iter().all(|&b| b == 0) {
                    dst_file.seek(SeekFrom::Current(n as i64))?;
                } else {
                    dst_file.write_all(slice)?;
                }
                total += n as u64;
            }
            dst_file.set_len(total)?;
        }
        dst_file.flush()?;
        drop(dst_file);
        fs::rename(&tmp, dst)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), dst.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub struct PreparedBoot {
    pub kernel: PathBuf,
    pub disk: PathBuf,
    pub initrd: Option<PathBuf>,
    pub extra_disks: Vec<DiskSpec>,
    pub cmdline: String,
    pub tablet_cfg: PathBuf,
    pub gamepad_cfg: PathBuf,
    pub cpu_affinity: Option<Vec<usize>>,
}

pub fn prepare_session(
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
) -> Result<PreparedBoot> {
    ensure_private_dir(session_dir)?;
    let runtime_dir = session_dir.join("runtime");
    ensure_private_dir(&runtime_dir)?;
    let tablet_cfg = runtime_dir.join("virtio-tablet.json");
    let gamepad_cfg = runtime_dir.join("virtio-gamepad.json");
    fs::write(&tablet_cfg, VIRTIO_TABLET_JSON)?;
    fs::write(&gamepad_cfg, VIRTIO_GAMEPAD_JSON)?;

    let (kernel, disk, initrd, mut extra_disks) = match spec.profile {
        Some(ProfileKind::Kde) => prepare_kde(workspace, session_dir, spec)?,
        Some(ProfileKind::Debian) => prepare_debian(workspace, session_dir, spec)?,
        Some(ProfileKind::Macos) => prepare_macos(workspace, session_dir, spec)?,
        None => {
            let kernel = spec
                .kernel
                .as_ref()
                .context("custom session requires --kernel")?
                .canonicalize()
                .context("resolving guest kernel")?;
            let disk = spec
                .disk
                .as_ref()
                .context("custom session requires --disk")?
                .canonicalize()
                .context("resolving guest disk")?;
            let initrd = spec
                .initrd
                .as_ref()
                .map(|p| p.canonicalize().context("resolving guest initrd"))
                .transpose()?;
            (kernel, disk, initrd, Vec::new())
        }
    };
    extra_disks.extend(spec.extra_disks.iter().cloned());

    let mut cmdline = spec.cmdline.clone();
    if spec.zink_env {
        if !cmdline.contains("MESA_LOADER_DRIVER_OVERRIDE=") {
            cmdline.push_str(" systemd.setenv=MESA_LOADER_DRIVER_OVERRIDE=zink");
        }
        if !cmdline.contains("LIBGL_KOPPER_DISABLE=") {
            cmdline.push_str(" systemd.setenv=LIBGL_KOPPER_DISABLE=1");
        }
    }

    let cpu_affinity = match &spec.cpu_affinity {
        Some(explicit) => Some(explicit.clone()),
        None => detect_x925_affinity(spec.cpus, spec.homogeneous_cpus),
    };

    Ok(PreparedBoot {
        kernel,
        disk,
        initrd,
        extra_disks,
        cmdline,
        tablet_cfg,
        gamepad_cfg,
        cpu_affinity,
    })
}

fn prepare_kde(
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>, Vec<DiskSpec>)> {
    let kernel = spec
        .kernel
        .clone()
        .unwrap_or_else(|| workspace.join("guest/vmlinux-virt.elf"));
    ensure!(
        kernel.is_file(),
        "missing KDE guest kernel: {}",
        kernel.display()
    );

    let disk = session_dir.join("kde.img");
    if !disk.exists() {
        let src = workspace.join("guest/arch-kde-arm64.img");
        ensure!(src.is_file(), "missing KDE disk template: {}", src.display());
        clone_or_sparse_copy(&src, &disk)?;
    }

    let base_initrd = spec
        .initrd
        .clone()
        .unwrap_or_else(|| workspace.join("guest/initramfs-arm64.img"));
    ensure!(
        base_initrd.is_file(),
        "missing KDE base initramfs: {}",
        base_initrd.display()
    );
    let target_initrd = session_dir.join("kde-initramfs.img");
    clone_or_sparse_copy(&base_initrd, &target_initrd)?;

    let ex = workspace.join("examples/kde");
    let entries = vec![
        CpioEntry::file_from_disk("init", &ex.join("initramfs-init"), 0o755)?,
        CpioEntry::file_from_disk("vvv-output-scale", &ex.join("vvv-output-scale"), 0o755)?,
        CpioEntry::file_from_disk(
            "vvv-output-scale.desktop",
            &ex.join("vvv-output-scale.desktop"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-powerkey.conf", &ex.join("vvv-powerkey.conf"), 0o644)?,
        CpioEntry::file_from_disk(
            "50-vvv-powerkey.rules",
            &ex.join("50-vvv-powerkey.rules"),
            0o644,
        )?,
    ];
    append_newc_overlay(&target_initrd, &entries)?;
    Ok((kernel, disk, Some(target_initrd), Vec::new()))
}

fn prepare_debian(
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>, Vec<DiskSpec>)> {
    let kernel = spec
        .kernel
        .clone()
        .unwrap_or_else(|| workspace.join("guest/vmlinux-virt.elf"));
    ensure!(
        kernel.is_file(),
        "missing Debian guest kernel: {}",
        kernel.display()
    );

    let disk = session_dir.join("debian.img");
    if !disk.exists() {
        let src = workspace.join("guest/debian-gnome-arm64.img");
        ensure!(
            src.is_file(),
            "missing Debian disk template: {}",
            src.display()
        );
        clone_or_sparse_copy(&src, &disk)?;
    }

    let base_initrd = spec
        .initrd
        .clone()
        .unwrap_or_else(|| workspace.join("guest/initramfs-arm64.img"));
    ensure!(
        base_initrd.is_file(),
        "missing Debian base initramfs: {}",
        base_initrd.display()
    );
    let target_initrd = session_dir.join("debian-initramfs.img");
    clone_or_sparse_copy(&base_initrd, &target_initrd)?;

    let ex = workspace.join("examples/debian");
    let entries = vec![
        CpioEntry::file_from_disk("init", &ex.join("initramfs-init"), 0o755)?,
        CpioEntry::file_from_disk("vvv-output-scale", &ex.join("vvv-output-scale"), 0o755)?,
        CpioEntry::file_from_disk(
            "vvv-output-scale.desktop",
            &ex.join("vvv-output-scale.desktop"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-powerkey.conf", &ex.join("vvv-powerkey.conf"), 0o644)?,
        CpioEntry::file_from_disk(
            "50-vvv-powerkey.rules",
            &ex.join("50-vvv-powerkey.rules"),
            0o644,
        )?,
        CpioEntry::file_from_disk(
            "99-vvv-virtio-rtc.rules",
            &ex.join("99-vvv-virtio-rtc.rules"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-virtio-rtc.conf", &ex.join("vvv-virtio-rtc.conf"), 0o644)?,
    ];
    append_newc_overlay(&target_initrd, &entries)?;
    Ok((kernel, disk, Some(target_initrd), Vec::new()))
}

fn prepare_macos(
    workspace: &Path,
    session_dir: &Path,
    spec: &SessionSpec,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>, Vec<DiskSpec>)> {
    let host_img = env::var_os("VVV_MACOS_HOST_IMG")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.join(".local/guest/macos-host-arm64.img"));
    let kernel = spec
        .kernel
        .clone()
        .or_else(|| env::var_os("VVV_MACOS_KERNEL").map(PathBuf::from))
        .unwrap_or_else(|| workspace.join(".local/guest/vmlinuz-ubuntu-arm64.Image"));
    let base_initrd = spec
        .initrd
        .clone()
        .or_else(|| env::var_os("VVV_MACOS_INITRD").map(PathBuf::from))
        .unwrap_or_else(|| workspace.join(".local/guest/initrd-ubuntu-arm64.img"));
    let presenter_bin = find_binary(
        "VVV_XNU_PRESENTER_BIN",
        &[
            workspace.join("target/release/vvv-xnu-presenter"),
            workspace.join("target/debug/vvv-xnu-presenter"),
        ],
        None,
    )
    .context("missing vvv-xnu-presenter; run ./build.sh first")?;

    for req in [&host_img, &kernel, &base_initrd] {
        ensure!(
            req.is_file(),
            "missing macOS host artifact: {} (run ./examples/macos/build-guest.sh first)",
            req.display()
        );
    }

    let disk = session_dir.join("macos-host.img");
    if !disk.exists() {
        clone_or_sparse_copy(&host_img, &disk)?;
    }

    let mut extra_disks = Vec::new();
    let macos_disk = env::var_os("MACOS_DISK")
        .map(PathBuf::from)
        .or_else(|| {
            [
                session_dir.join("mac.img"),
                workspace.join(".local/macos/mac.img"),
            ]
            .into_iter()
            .find(|p| p.exists())
        });
    if let Some(mac_disk) = macos_disk {
        ensure!(
            mac_disk.exists(),
            "MACOS_DISK does not exist: {}",
            mac_disk.display()
        );
        extra_disks.push(DiskSpec {
            path: mac_disk,
            read_only: false,
        });
    }

    let target_initrd = session_dir.join("macos-initramfs.img");
    clone_or_sparse_copy(&base_initrd, &target_initrd)?;

    let mut entries = vec![
        CpioEntry::dir("vvv-overlay", 0o755),
        CpioEntry::dir("vvv-overlay/usr", 0o755),
        CpioEntry::dir("vvv-overlay/usr/local", 0o755),
        CpioEntry::dir("vvv-overlay/usr/local/bin", 0o755),
        CpioEntry::dir("vvv-overlay/etc", 0o755),
        CpioEntry::dir("vvv-overlay/etc/systemd", 0o755),
        CpioEntry::dir("vvv-overlay/etc/systemd/logind.conf.d", 0o755),
        CpioEntry::dir("vvv-overlay/etc/polkit-1", 0o755),
        CpioEntry::dir("vvv-overlay/etc/polkit-1/rules.d", 0o755),
        CpioEntry::dir("vvv-overlay/opt", 0o755),
        CpioEntry::dir("vvv-overlay/opt/xnulinux", 0o755),
        CpioEntry::dir("vvv-overlay/lib", 0o755),
        CpioEntry::dir("vvv-overlay/lib/firmware", 0o755),
        CpioEntry::dir("vvv-overlay/lib/firmware/xnu", 0o755),
        CpioEntry::dir("vvv-overlay/var", 0o755),
        CpioEntry::dir("vvv-overlay/var/lib", 0o755),
        CpioEntry::dir("vvv-overlay/var/lib/xnulinux", 0o755),
        CpioEntry::file_from_disk(
            "vvv-overlay/usr/local/bin/vvv-xnu-presenter",
            &presenter_bin,
            0o755,
        )?,
        CpioEntry::file_from_disk(
            "vvv-overlay/etc/systemd/logind.conf.d/vvv-powerkey.conf",
            &workspace.join("examples/kde/vvv-powerkey.conf"),
            0o644,
        )?,
        CpioEntry::file_from_disk(
            "vvv-overlay/etc/polkit-1/rules.d/50-vvv-powerkey.rules",
            &workspace.join("examples/kde/50-vvv-powerkey.rules"),
            0o644,
        )?,
    ];

    let mut mac_conf = None;
    let mut trustcache = None;
    let mut kc_apple = None;
    let mut pd_conf = None;
    let mut pd_img = None;
    for dir in [workspace.join(".local/macos"), session_dir.to_path_buf()] {
        if dir.join("mac.conf").is_file() {
            mac_conf = Some(dir.join("mac.conf"));
        }
        if dir.join("trustcache-mac.bin").is_file() {
            trustcache = Some(dir.join("trustcache-mac.bin"));
        } else if dir.join("trustcache.bin").is_file() {
            trustcache = Some(dir.join("trustcache.bin"));
        }
        if dir.join("kc-apple.bin").is_file() {
            kc_apple = Some(dir.join("kc-apple.bin"));
        }
        if dir.join("pd.conf").is_file() {
            pd_conf = Some(dir.join("pd.conf"));
        }
        if dir.join("pd.img").is_file() {
            pd_img = Some(dir.join("pd.img"));
        }
    }
    if let Some(p) = mac_conf {
        entries.push(CpioEntry::file_from_disk(
            "vvv-overlay/opt/xnulinux/mac.conf",
            &p,
            0o644,
        )?);
    }
    if let Some(p) = trustcache {
        entries.push(CpioEntry::file_from_disk(
            "vvv-overlay/lib/firmware/xnu/trustcache-mac.bin",
            &p,
            0o644,
        )?);
    }
    if let Some(p) = kc_apple {
        entries.push(CpioEntry::file_from_disk(
            "vvv-overlay/lib/firmware/xnu/kc-apple.bin",
            &p,
            0o644,
        )?);
    }
    if let Some(p) = pd_conf {
        entries.push(CpioEntry::file_from_disk(
            "vvv-overlay/var/lib/xnulinux/user-pd.conf",
            &p,
            0o644,
        )?);
    }
    if let Some(p) = pd_img {
        entries.push(CpioEntry::file_from_disk(
            "vvv-overlay/var/lib/xnulinux/user-pd.img",
            &p,
            0o644,
        )?);
    }

    append_newc_overlay(&target_initrd, &entries)?;
    Ok((kernel, disk, Some(target_initrd), extra_disks))
}

/// Detect homogeneous Cortex-X925 (`0xd85`) cores on heterogeneous ARM64 hosts like NVIDIA GB10.
pub fn detect_x925_affinity(cpus: u32, force_homogeneous: bool) -> Option<Vec<usize>> {
    let sys_cpus = fs::read_dir("/sys/devices/system/cpu").ok()?;
    let mut x925 = Vec::new();
    let mut other = 0usize;
    for entry in sys_cpus.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Some(rest) = s.strip_prefix("cpu") else {
            continue;
        };
        let Ok(idx) = rest.parse::<usize>() else {
            continue;
        };
        let midr_path = entry.path().join("regs/identification/midr_el1");
        let Ok(raw) = fs::read_to_string(&midr_path) else {
            continue;
        };
        let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        let Ok(midr) = u64::from_str_radix(trimmed, 16) else {
            continue;
        };
        let part_num = (midr >> 4) & 0xfff;
        if part_num == 0xd85 {
            x925.push(idx);
        } else {
            other += 1;
        }
    }
    if !x925.is_empty() && other > 0 && (force_homogeneous || (cpus as usize) <= x925.len()) {
        x925.sort_unstable();
        Some(x925)
    } else {
        None
    }
}

pub fn apply_cpu_affinity_current(cores: &[usize]) -> io::Result<()> {
    if cores.is_empty() {
        return Ok(());
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &cpu in cores {
            if cpu < libc::CPU_SETSIZE as usize {
                libc::CPU_SET(cpu, &mut set);
            }
        }
        let rc = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn find_binary(
    env_var: &str,
    candidates: &[PathBuf],
    path_lookup: Option<&str>,
) -> Option<PathBuf> {
    if let Some(val) = env::var_os(env_var) {
        let p = PathBuf::from(val);
        if is_executable(&p) {
            return Some(p);
        }
    }
    for cand in candidates {
        if is_executable(cand) {
            return Some(cand.clone());
        }
    }
    if let Some(bin_name) = path_lookup
        && let Some(path_env) = env::var_os("PATH")
    {
        for dir in env::split_paths(&path_env) {
            let full = dir.join(bin_name);
            if is_executable(&full) {
                return Some(full);
            }
        }
    }
    None
}

pub fn find_crosvm(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "CROSVM_BIN",
        &[
            workspace.join("crosvm/target/release/crosvm"),
            workspace.join("crosvm/target/debug/crosvm"),
        ],
        Some("crosvm"),
    )
    .context("missing crosvm binary (set CROSVM_BIN or build crosvm)")
}

pub fn find_bridge(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_BRIDGE_BIN",
        &[
            workspace.join("target/release/vvv-bridge"),
            workspace.join("target/debug/vvv-bridge"),
        ],
        None,
    )
    .context("missing vvv-bridge binary; run ./build.sh")
}

pub fn find_vnc(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_VNC_BIN",
        &[
            workspace.join("target/release/vvv-vnc"),
            workspace.join("target/debug/vvv-vnc"),
        ],
        None,
    )
    .context("missing vvv-vnc binary; run ./build.sh")
}

pub fn find_rdp(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_RDP_BIN",
        &[
            workspace.join("target/release/vvv-rdp"),
            workspace.join("target/debug/vvv-rdp"),
        ],
        None,
    )
    .context("missing vvv-rdp binary; run ./build.sh")
}

pub fn resolve_passt(workspace: &Path, mode: AutoBool) -> Result<Option<PathBuf>> {
    if mode == AutoBool::Off {
        return Ok(None);
    }
    let mut cands = Vec::new();
    if let Some(val) = env::var_os("VVV_PASST_BIN") {
        cands.push(PathBuf::from(val));
    }
    cands.push(workspace.join(".local/bin/passt"));
    if let Some(path_env) = env::var_os("PATH") {
        for dir in env::split_paths(&path_env) {
            cands.push(dir.join("passt"));
        }
    }
    for cand in cands {
        if !is_executable(&cand) {
            continue;
        }
        if let Ok(out) = Command::new(&cand).arg("--help").output() {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if combined.contains("--vhost-user") {
                return Ok(Some(cand));
            }
        }
    }
    match mode {
        AutoBool::On => bail!(
            "guest networking requested, but no passt with --vhost-user was found (check .local/bin/passt or VVV_PASST_BIN)"
        ),
        AutoBool::Auto => {
            tracing::warn!("no passt with --vhost-user found; booting guest without networking");
            Ok(None)
        }
        AutoBool::Off => Ok(None),
    }
}

pub fn resolve_rtc_enabled(crosvm_bin: &Path, mode: AutoBool) -> bool {
    match mode {
        AutoBool::Off => false,
        AutoBool::On => true,
        AutoBool::Auto => {
            let supported = Command::new(crosvm_bin)
                .args(["run", "--vhost-user", "type=rtc,socket=/dev/null"])
                .output()
                .map(|o| {
                    let s = format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    );
                    !s.contains("unknown variant")
                })
                .unwrap_or(false);
            if !supported {
                tracing::info!("crosvm lacks vhost-user rtc support; booting without virtio-rtc");
            }
            supported
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_or_sparse_copy_preserves_contents_and_length() -> Result<()> {
        let dir = env::temp_dir().join(format!("vvv-vmm-copy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let src = dir.join("src.img");
        let dst = dir.join("dst.img");
        let mut data = vec![0u8; 128 * 1024];
        data[0..5].copy_from_slice(b"hello");
        data[100_000..100_005].copy_from_slice(b"world");
        fs::write(&src, &data)?;

        clone_or_sparse_copy(&src, &dst)?;
        let got = fs::read(&dst)?;
        assert_eq!(got, data);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn rejects_invalid_session_names() {
        assert!(validate_session_name("demo_1-ok").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("../escape").is_err());
        assert!(validate_session_name("a/b").is_err());
    }
}
