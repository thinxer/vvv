//! Pure-Rust VM provisioning, CoW disk staging, initramfs overlays, and host capability probes.
use crate::{
    cpio::{CpioEntry, append_newc_overlay},
    spec::{AutoBool, DiskSpec, NetSpec, ProfileKind, SessionSpec},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

const FICLONE: libc::c_ulong = 0x4004_9409;
const VIRTIO_KEYBOARD_JSON: &str = include_str!("../guest/virtio-keyboard.json");
const VIRTIO_TABLET_JSON: &str = include_str!("../guest/virtio-tablet.json");
const VIRTIO_MOUSE_JSON: &str = include_str!("../guest/virtio-mouse.json");
const VIRTIO_GAMEPAD_JSON: &str = include_str!("../guest/virtio-gamepad.json");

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
            if dir.join("Cargo.toml").is_file()
                && dir.join("crates/bridge/Cargo.toml").is_file()
            {
                return Ok(dir.to_owned());
            }
        }
    }
    bail!("cannot locate vvv workspace; set VVV_ROOT")
}

pub fn sessions_root(workspace: &Path) -> PathBuf {
    let abs = workspace.join(".local/sessions");
    if abs.as_os_str().len() > 60
        && env::current_dir()
            .ok()
            .and_then(|cwd| fs::canonicalize(cwd).ok())
            .zip(fs::canonicalize(workspace).ok())
            .is_some_and(|(cwd, ws)| cwd == ws)
    {
        return PathBuf::from(".local/sessions");
    }
    abs
}

pub fn session_dir_for(workspace: &Path, name: &str) -> Result<PathBuf> {
    validate_session_name(name)?;
    Ok(sessions_root(workspace).join(name))
}

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Clone `src` to `dst` using `FICLONE` CoW reflink when supported, falling back to a kernel
/// `SEEK_DATA`/`SEEK_HOLE` + `copy_file_range` sparse extent copy.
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
            copy_sparse_extents(&mut src_file, &mut dst_file)?;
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

fn copy_sparse_extents(src_file: &mut File, dst_file: &mut File) -> io::Result<()> {
    let file_len = src_file.metadata()?.len();
    dst_file.set_len(file_len)?;
    if file_len == 0 {
        return Ok(());
    }
    let src_fd = src_file.as_raw_fd();
    let dst_fd = dst_file.as_raw_fd();
    let end_limit = file_len as libc::off_t;
    let mut pos: libc::off_t = 0;

    while pos < end_limit {
        let data_off = unsafe { libc::lseek(src_fd, pos, libc::SEEK_DATA) };
        if data_off < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return copy_range_chunk(src_file, dst_file, pos, end_limit - pos);
        }
        let hole_off = unsafe { libc::lseek(src_fd, data_off, libc::SEEK_HOLE) };
        let extent_end = if hole_off < 0 || hole_off > end_limit {
            end_limit
        } else {
            hole_off
        };
        if extent_end > data_off {
            let mut in_off = data_off;
            let mut out_off = data_off;
            let mut rem = (extent_end - data_off) as usize;
            while rem > 0 {
                let step = rem.min(64 * 1024 * 1024);
                let n = unsafe {
                    libc::copy_file_range(src_fd, &mut in_off, dst_fd, &mut out_off, step, 0)
                };
                if n > 0 {
                    rem -= n as usize;
                } else if n == 0 {
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
                    ) {
                        copy_range_chunk(src_file, dst_file, in_off, rem as libc::off_t)?;
                        break;
                    }
                    return Err(err);
                }
            }
        }
        pos = extent_end;
    }
    Ok(())
}

fn copy_range_chunk(
    src_file: &mut File,
    dst_file: &mut File,
    start: libc::off_t,
    len: libc::off_t,
) -> io::Result<()> {
    src_file.seek(SeekFrom::Start(start as u64))?;
    dst_file.seek(SeekFrom::Start(start as u64))?;
    let mut rem = len as u64;
    let mut buf = vec![0u8; 256 * 1024];
    while rem > 0 {
        let step = (rem as usize).min(buf.len());
        let n = src_file.read(&mut buf[..step])?;
        if n == 0 {
            break;
        }
        dst_file.write_all(&buf[..n])?;
        rem -= n as u64;
    }
    Ok(())
}

pub struct PreparedBoot {
    pub kernel: PathBuf,
    pub disk: PathBuf,
    pub initrd: Option<PathBuf>,
    pub extra_disks: Vec<DiskSpec>,
    pub cmdline: String,
    pub keyboard_cfg: PathBuf,
    pub tablet_cfg: PathBuf,
    pub mouse_cfg: PathBuf,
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
    let keyboard_cfg = runtime_dir.join("virtio-keyboard.json");
    let tablet_cfg = runtime_dir.join("virtio-tablet.json");
    let mouse_cfg = runtime_dir.join("virtio-mouse.json");
    let gamepad_cfg = runtime_dir.join("virtio-gamepad.json");
    fs::write(&keyboard_cfg, VIRTIO_KEYBOARD_JSON)?;
    fs::write(&tablet_cfg, VIRTIO_TABLET_JSON)?;
    fs::write(&mouse_cfg, VIRTIO_MOUSE_JSON)?;
    fs::write(&gamepad_cfg, VIRTIO_GAMEPAD_JSON)?;

    let (kernel, disk, initrd, mut extra_disks) = if let Some(guest_dir) = &spec.vmapple {
        let dir = guest_dir
            .canonicalize()
            .with_context(|| format!("resolving VMApple guest directory {}", guest_dir.display()))?;
        ensure!(
            dir.join("guest.json").is_file(),
            "unprepared VMApple guest directory {} (prepare it with tools/vmapple/prepare)",
            dir.display()
        );
        (dir.join("ambrosia.bin"), dir.join("disk"), None, Vec::new())
    } else {
        match spec.profile {
            Some(ProfileKind::Kde) => prepare_kde(workspace, session_dir, spec)?,
            Some(ProfileKind::Debian) => prepare_debian(workspace, session_dir, spec)?,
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

    Ok(PreparedBoot {
        kernel,
        disk,
        initrd,
        extra_disks,
        cmdline,
        keyboard_cfg,
        tablet_cfg,
        mouse_cfg,
        gamepad_cfg,
        cpu_affinity: guest_cpu_affinity(spec),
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

    let common = workspace.join("examples/common");
    let ex = workspace.join("examples/kde");
    let entries = vec![
        CpioEntry::file_from_disk("init", &common.join("initramfs-init"), 0o755)?,
        CpioEntry::file_from_disk("drirc", &common.join("drirc"), 0o644)?,
        CpioEntry::file_from_disk("vvv-output-scale", &ex.join("vvv-output-scale"), 0o755)?,
        CpioEntry::file_from_disk(
            "vvv-output-scale.desktop",
            &common.join("vvv-output-scale.desktop"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-powerkey.conf", &common.join("vvv-powerkey.conf"), 0o644)?,
        CpioEntry::file_from_disk(
            "50-vvv-powerkey.rules",
            &common.join("50-vvv-powerkey.rules"),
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

    let common = workspace.join("examples/common");
    let ex = workspace.join("examples/debian");
    let mut entries = vec![
        CpioEntry::file_from_disk("init", &common.join("initramfs-init"), 0o755)?,
        CpioEntry::file_from_disk("drirc", &common.join("drirc"), 0o644)?,
        CpioEntry::file_from_disk("vvv-output-scale", &ex.join("vvv-output-scale"), 0o755)?,
        CpioEntry::file_from_disk(
            "vvv-output-scale.desktop",
            &common.join("vvv-output-scale.desktop"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-powerkey.conf", &common.join("vvv-powerkey.conf"), 0o644)?,
        CpioEntry::file_from_disk(
            "50-vvv-powerkey.rules",
            &common.join("50-vvv-powerkey.rules"),
            0o644,
        )?,
        CpioEntry::file_from_disk(
            "99-vvv-virtio-rtc.rules",
            &ex.join("99-vvv-virtio-rtc.rules"),
            0o644,
        )?,
        CpioEntry::file_from_disk("vvv-virtio-rtc.conf", &ex.join("vvv-virtio-rtc.conf"), 0o644)?,
        CpioEntry::file_from_disk(
            "70-vvv-vdagent.rules",
            &common.join("70-vvv-vdagent.rules"),
            0o644,
        )?,
        CpioEntry::file_from_disk(
            "io.vvv.Vdagent.desktop",
            &common.join("io.vvv.Vdagent.desktop"),
            0o644,
        )?,
    ];
    if let Ok(vdagent_bin) = find_vdagent(workspace) {
        entries.push(CpioEntry::file_from_disk("vvv-vdagent", &vdagent_bin, 0o755)?);
    }
    append_newc_overlay(&target_initrd, &entries)?;
    Ok((kernel, disk, Some(target_initrd), Vec::new()))
}

fn guest_cpu_affinity(spec: &SessionSpec) -> Option<Vec<usize>> {
    match &spec.cpu_affinity {
        Some(explicit) => Some(explicit.clone()),
        // Two eight-vCPU macOS guests fit on GB10, but automatically
        // confining both to the same ten X925s oversubscribes that pool.
        None if spec.vmapple.is_some() && !spec.homogeneous_cpus => None,
        None => detect_x925_affinity(spec.cpus, spec.homogeneous_cpus),
    }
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

pub fn find_crosvm_vmapple(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "CROSVM_VMAPPLE_BIN",
        &[workspace.join(".cache/vmapple/crosvm-vmapple")],
        None,
    )
    .context("missing crosvm-vmapple binary; build it with tools/vmapple/build-pvg")
}

pub fn find_pvg(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_PVG_BIN",
        &[workspace.join(".cache/vmapple/vvv-pvg")],
        None,
    )
    .context("missing vvv-pvg binary; build it with tools/vmapple/build-pvg")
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

pub fn find_gpu(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_GPU_BIN",
        &[
            workspace.join("target/release/vvv-gpu"),
            workspace.join("target/debug/vvv-gpu"),
        ],
        None,
    )
    .context("missing vvv-gpu binary; run ./build.sh")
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

pub fn find_vdagent(workspace: &Path) -> Result<PathBuf> {
    find_binary(
        "VVV_VDAGENT_BIN",
        &[
            workspace.join("target/release/vvv-vdagent"),
            workspace.join("target/debug/vvv-vdagent"),
        ],
        None,
    )
    .context("missing vvv-vdagent binary; run ./build.sh")
}

pub(crate) fn resolve_net(workspace: &Path, net: &NetSpec) -> Result<Option<PathBuf>> {
    if !net.enabled {
        return Ok(None);
    }
    net.validate_forwards()?;
    find_binary(
        "VVV_NET_BIN",
        &[
            workspace.join("target/release/vvv-net"),
            workspace.join("target/debug/vvv-net"),
        ],
        Some("vvv-net"),
    )
    .map(Some)
    .context("missing vvv-net binary, run ./build.sh, set VVV_NET_BIN or use --no-net")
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

pub fn resolve_balloon_enabled(crosvm_bin: &Path, mode: AutoBool) -> bool {
    match mode {
        AutoBool::Off => false,
        AutoBool::On => true,
        AutoBool::Auto => {
            let supported = Command::new(crosvm_bin)
                .args(["run", "--help"])
                .output()
                .map(|o| {
                    let s = format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    );
                    s.contains("--balloon-page-reporting")
                })
                .unwrap_or(false);
            if !supported {
                tracing::info!(
                    "crosvm lacks balloon page-reporting support; booting without virtio-balloon"
                );
            }
            supported
        }
    }
}

pub fn resolve_direct_block_enabled(disk: &Path, mode: AutoBool) -> bool {
    match mode {
        AutoBool::Off => false,
        AutoBool::On => true,
        AutoBool::Auto => {
            let supported = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECT)
                .open(disk)
                .is_ok();
            if !supported {
                tracing::info!(
                    "O_DIRECT not supported on {}; using buffered block I/O",
                    disk.display()
                );
            }
            supported
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmapple_inherits_the_host_cpu_mask_unless_configured() {
        let mut spec = SessionSpec::for_vmapple("macos", "/guests/macos".into());
        assert_eq!(guest_cpu_affinity(&spec), None);
        spec.homogeneous_cpus = true;
        assert_eq!(
            guest_cpu_affinity(&spec),
            detect_x925_affinity(spec.cpus, true)
        );
        spec.cpu_affinity = Some(vec![0, 2, 4, 6]);
        assert_eq!(guest_cpu_affinity(&spec), spec.cpu_affinity);
    }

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
