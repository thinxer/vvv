"""Offline preparation of a self-contained VMApple guest directory."""

from pathlib import Path
import json
import os
import plistlib
import shutil
import stat
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
CACHE = ROOT / ".cache/vmapple"


def identity(path: Path):
    info = path.stat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Expected a raw file at {path}")
    return [str(path.resolve()), info.st_size, info.st_mtime_ns]


def sync_dir(path: Path):
    fd = os.open(path, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _pack_u32s(words) -> bytes:
    return struct.pack(f"<{len(words)}I", *words)


def _sync_and_chmod(path: Path):
    path.chmod(0o600)
    with path.open("rb") as f:
        os.fsync(f.fileno())


def append_disk_images_patches(config: dict, *, build_26c62: bool = False):
    """Patch XNU copypv and AppleDiskImages2 pageable shared-buffer faults.

    DISharedBuffer maps user memory into kernel_map without wiring kernel_pmap
    L3 PTEs. When diskimagesiod faults pages in TTBR0, vm_object page counts look
    resident while TTBR1 PTEs remain absent, causing pager-thread cache hits and
    preemption-disabled copypv calls to panic on L3 translation faults.
    """
    patches = config.setdefault("Kernel", {}).setdefault("Patch", [])

    # 1. com.apple.kernel: copypv_prefault helper in __TEXT_EXEC trailing zero cave.
    cave_prefix = [
        0x885f7c09, 0x34000069, 0xd503205f, 0x17fffffd,
        0xd5033f5f, 0x910003bf, 0xa8c17bfd, 0xd65f0fff,
        0x00000000,
    ]
    cave_body = [
        0xd503245f, 0x36300633, 0xd53b422e, 0xf27a05df,
        0x540005c1, 0xd538d088, 0xb941a109, 0x35000589,
        0x394f2109, 0x37000549, 0xa94523e9, 0xeb09011f,
        0x9a89310a, 0xeb14015f, 0x9a94314b, 0xb400048b,
        0x37080233, 0xd100056d, 0x8b0d02cd, 0xaa1603ec,
        0xd53b422e, 0xd50347df, 0xd508780c, 0xd5033fdf,
        0xd538740f, 0xd51b422e, 0x3600004f, 0x3940019f,
        0x9272c58e, 0x9272c5af, 0xeb0f01df, 0xaa0d03ec,
        0x54fffe81, 0x37000233, 0xd100056d, 0x8b0d02ad,
        0xaa1503ec, 0xd53b422e, 0xd50347df, 0xd508782c,
        0xd5033fdf, 0xd538740f, 0xd51b422e, 0x3600004f,
        0x383f019f, 0x9272c58e, 0x9272c5af, 0xeb0f01df,
        0xaa0d03ec, 0x54fffe81, 0xd538d088, 0xd65f03c0,
    ]
    patches.append(dict(
        Identifier="com.apple.kernel",
        Find=_pack_u32s(cave_prefix + [0] * len(cave_body)),
        Replace=_pack_u32s(cave_prefix + cave_body),
        Count=1,
        Expect=1,
    ))

    # 2. com.apple.kernel: call copypv_prefault before preemption_count++.
    copypv_find = [
        0x52880008, 0xcb1c0108, 0xf9002be8, 0x52800037,
        0xd538d088, 0xb941a109, 0x11000529, 0xb901a109,
    ]
    copypv_replace = list(copypv_find)
    # The 26C62 boot collection moves the helper and the call site.
    copypv_replace[4] = 0x941eef6a if build_26c62 else 0x941ecfc5  # bl copypv_prefault
    patches.append(dict(
        Identifier="com.apple.kernel",
        Find=_pack_u32s(copypv_find),
        Replace=_pack_u32s(copypv_replace),
        Count=1,
        Expect=1,
    ))

    # 3. AppleDiskImages2: tag Node::isResident with w2 = 0x7264 ('rd') for S1E1R check.
    node_find = [
        0xd503245f, 0xaa0003e8, 0xf9401800, 0xb4000080,
        0xa941a508, 0xcb080121, 0x1400364f, 0xd65f03c0,
    ]
    node_replace = [
        0xd503245f, 0xa941a408, 0xf9401800, 0xb4000080,
        0xcb080121, 0x528e4c82, 0x1400364f, 0xd65f03c0,
    ]
    patches.append(dict(
        Identifier="com.apple.driver.AppleDiskImages2",
        Find=_pack_u32s(node_find),
        Replace=_pack_u32s(node_replace),
        Count=1,
        Expect=1,
    ))

    # 4. AppleDiskImages2: verify kernel_pmap Stage-1 PTE residency in DISharedBuffer::isResident.
    isres_find = [
        0xd503245f, 0xd503237f, 0xd100c3ff, 0xa9014ff4,
        0xa9027bfd, 0x910083fd, 0xaa0103f3, 0xb201f3e8,
        0x90ffb949, 0xf9427529, 0xb9400134, 0xf90007e8,
        0xf9403800, 0x910023e1, 0xd2800002, 0x94001413,
        0x34000060, 0x52800000, 0x1400000c, 0x52800028,
        0x1ad42108, 0x51000509, 0x8b09026a, 0x8a290149,
        0x93407d08, 0x9ac80928, 0xf94007e9, 0xeb09011f,
        0xfa409924, 0x1a9f07e0, 0xa9427bfd, 0xa9414ff4,
        0x9100c3ff, 0xd65f0fff,
    ]
    if build_26c62:
        isres_find[8:10] = [0x90ffb8c9, 0xf944dd29]
    isres_replace = [
        0xd503245f, 0xf9403408, 0xb4000308, 0xf9401508,
        0xb40002c8, 0xb40002a1, 0xab010109, 0x54000262,
        0x9272c508, 0x528e4c8c, 0xd53b422a, 0xd50347df,
        0x6b0c005f, 0x54000061, 0xd5087808, 0x14000002,
        0xd5087828, 0xd5033fdf, 0xd538740b, 0xd51b422a,
        0x370000cb, 0x91401108, 0xeb09011f, 0x54fffe63,
        0x52800020, 0xd65f03c0, 0x52800000, 0xd65f03c0,
        0xd503201f, 0xd503201f, 0xd503201f, 0xd503201f,
        0xd503201f, 0xd503201f,
    ]
    patches.append(dict(
        Identifier="com.apple.driver.AppleDiskImages2",
        Find=_pack_u32s(isres_find),
        Replace=_pack_u32s(isres_replace),
        Count=1,
        Expect=1,
    ))


def restore_input(disk: Path, mach24: bool, bundle: Path | None):
    if mach24:
        return bundle or disk.with_name("config.cpio")
    if bundle is not None:
        raise ValueError("The 26C62 restore bundle requires --mach-24mhz")
    return None


def build_bundle(
    pvg: Path, disk: Path, out_dir: Path, gb10_clock: bool = False, *, mach24: bool = False,
    restore_bundle: Path | None = None,
):
    if gb10_clock and mach24:
        raise ValueError("Choose a single guest clock mode")
    target = pvg / "ambrosia/target"
    firmware = target / "ambrosia.bin"
    if not firmware.is_file():
        raise FileNotFoundError(f"Missing Ambrosia firmware at {firmware}")
    if mach24 and b"26C62 VMApple boot collection" not in firmware.read_bytes():
        raise ValueError("Rebuild Ambrosia with 26C62 Mach 24 MHz support")
    config = plistlib.loads((pvg / "kvm.plist").read_bytes())
    restore = restore_input(disk, mach24, restore_bundle)
    if restore is not None:
        # The restore supplies the guest's boot configuration. Append the
        # host settings once and keep the restore entries in their original order.
        data = subprocess.check_output([target / "debug/examples/pvg-preflight", "--read-config", restore])
        original = plistlib.loads(data)
        patches = original.get("Kernel", {}).get("Patch")
        if not isinstance(patches, list) or not patches or original.get("BootArgs"):
            raise ValueError("Expected an original 26C62 restore config.cpio")
        patches.extend(config["Kernel"]["Patch"])
        config = original
    config["BootArgs"] = "serial=3 -v keepsyms=1"
    # Mach preflight verifies the exact 26C62 collection before accepting
    # these build-specific patches. Keep the unscaled configuration separate.
    append_disk_images_patches(config, build_26c62=mach24)
    if mach24:
        # XNU selects the hardware WFE event bit from Mach ticks per event.
        # Keep the same bit as 1 GHz / 1,000,000 events per second.
        config["BootArgs"] += " vvv_mach24=1 wfe_events_sec=24000"
    if gb10_clock:
        # Darwin 27.2 sched_realtime_timebase_init. CoreAudio requests
        # budgets in 24 MHz ticks. Keep its minimum at 50 * 24 ticks when
        # the host's timebase is 1 GHz (one tick per nanosecond).
        words = [0x5282eb29, 0x72ba36e9, 0x9ba97d09, 0xd36efd29,
                 0xb000628a, 0xb90b7549, 0x529999a9, 0x72b99989]
        original = struct.pack("<8I", *words)
        words[3] = 0x52809609  # mov w9, #1200
        config["Kernel"]["Patch"].append(dict(
            Identifier="com.apple.kernel",
            Find=original,
            Replace=struct.pack("<8I", *words),
            Count=1,
        ))
    plist = out_dir / "config.plist"
    bundle = out_dir / "config.cpio"
    plist.write_bytes(plistlib.dumps(config))
    try:
        subprocess.run(
            [target / "debug/ambrosia-bundle", "create", "--config", plist, "--output", bundle],
            check=True,
        )
    finally:
        plist.unlink(missing_ok=True)

    check = [target / "debug/examples/pvg-preflight", disk, "--metadata"]
    if mach24:
        check.extend(["--mach-24mhz", bundle])
    metadata = subprocess.check_output(check).split()
    if mach24 and metadata[1:] != [b"24000000"]:
        raise ValueError("Rebuild pvg-preflight to verify the 24 MHz kernel handoff")
    ecid = int(metadata[0])
    return ecid, firmware, bundle


def boot_args(
    pvg: Path, disk: Path, aux: Path, work: Path, gb10_clock: bool = False, *, mach24: bool = False,
    restore_bundle: Path | None = None,
):
    ecid, firmware, bundle = build_bundle(
        pvg, disk, work, gb10_clock, mach24=mach24, restore_bundle=restore_bundle
    )
    return [
        "--firmware", firmware,
        "--bundle", bundle,
        "--ecid", str(ecid),
        "--disk", disk,
        "--aux", aux,
    ]


def prepare_guest(
    dest: Path,
    pvg: Path,
    disk: Path,
    aux: Path,
    gb10_clock: bool = False,
    refresh_bundle: bool = False,
    bundle_builder=build_bundle,
    *,
    mach24: bool = False,
    restore_bundle: Path | None = None,
) -> Path:
    if gb10_clock and mach24:
        raise ValueError("Choose a single guest clock mode")
    sources = {"disk": disk, "aux": aux}
    expected = {name: identity(path) for name, path in sources.items()}
    restore = restore_input(disk, mach24, restore_bundle)
    options = {"mach24": mach24}
    if restore is not None:
        expected["restore_bundle"] = identity(restore)
        options["restore_bundle"] = restore
    dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    created = False
    if not dest.exists():
        tmp = Path(tempfile.mkdtemp(prefix=".initializing-", dir=dest.parent))
        try:
            for name, source in sources.items():
                target = tmp / name
                subprocess.run(
                    ["cp", "--reflink=auto", "--sparse=always", "--", source, target],
                    check=True,
                )
                _sync_and_chmod(target)
                if identity(source) != expected[name]:
                    raise ValueError(f"Base image changed during import: {source}")
            ecid, firmware, bundle = bundle_builder(pvg, tmp / "disk", tmp, gb10_clock, **options)
            fw_dest = tmp / "ambrosia.bin"
            shutil.copyfile(firmware, fw_dest)
            _sync_and_chmod(fw_dest)
            _sync_and_chmod(bundle)
            manifest = {
                "ecid": ecid,
                "swift_clock": gb10_clock,
                "mach24": mach24,
                "sources": expected,
            }
            with (tmp / "guest.json").open("x") as f:
                json.dump(manifest, f, indent=2)
                f.write("\n")
                f.flush()
                os.fsync(f.fileno())
            sync_dir(tmp)
            tmp.rename(dest)
            sync_dir(dest.parent)
            created = True
        finally:
            if tmp.exists():
                shutil.rmtree(tmp)

    saved = json.loads((dest / "guest.json").read_text())
    if (
        saved.get("sources") != expected
        or saved.get("swift_clock") != gb10_clock
        or saved.get("mach24", False) != mach24
    ):
        raise ValueError(f"Different base images or clock option for {dest}. Use a new directory.")
    for required in ("ambrosia.bin", "config.cpio"):
        if not (dest / required).is_file():
            raise ValueError(f"Missing {required} in {dest}")
    for name, source in sources.items():
        target = dest / name
        info = target.lstat()
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_nlink != 1
            or info.st_size != expected[name][1]
            or source.samefile(target)
        ):
            raise ValueError(f"Invalid private image at {target}")

    if refresh_bundle and not created:
        tmp = Path(tempfile.mkdtemp(prefix=".bundle-", dir=dest.parent))
        try:
            ecid, firmware, bundle = bundle_builder(pvg, dest / "disk", tmp, gb10_clock, **options)
            if ecid != saved.get("ecid"):
                raise ValueError(f"Different ECID for {dest}: expected {saved.get('ecid')}, got {ecid}")
            fw_dest = tmp / "ambrosia.bin"
            shutil.copyfile(firmware, fw_dest)
            bundle_dest = tmp / "config.cpio"
            if bundle.resolve() != bundle_dest.resolve():
                shutil.copyfile(bundle, bundle_dest)
            for src_item, dst_name in ((fw_dest, "ambrosia.bin"), (bundle_dest, "config.cpio")):
                _sync_and_chmod(src_item)
                os.replace(src_item, dest / dst_name)
            sync_dir(dest)
        finally:
            if tmp.exists():
                shutil.rmtree(tmp)
    return dest
