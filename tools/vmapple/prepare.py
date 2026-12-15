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


def build_bundle(pvg: Path, disk: Path, out_dir: Path, gb10_clock: bool = False):
    target = pvg / "ambrosia/target"
    firmware = target / "ambrosia.bin"
    if not firmware.is_file():
        raise FileNotFoundError(f"Missing Ambrosia firmware at {firmware}")
    metadata = subprocess.check_output([
        target / "debug/examples/pvg-preflight", disk, "--metadata",
    ])
    ecid = int(metadata.split(b"\n", 1)[0].split()[0])
    config = plistlib.loads((pvg / "kvm.plist").read_bytes())
    config["BootArgs"] = "serial=3 -v keepsyms=1"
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
    return ecid, firmware, bundle


def boot_args(pvg: Path, disk: Path, aux: Path, work: Path, gb10_clock: bool = False):
    ecid, firmware, bundle = build_bundle(pvg, disk, work, gb10_clock)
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
    bundle_builder=build_bundle,
) -> Path:
    sources = {"disk": disk, "aux": aux}
    expected = {name: identity(path) for name, path in sources.items()}
    dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    if not dest.exists():
        tmp = Path(tempfile.mkdtemp(prefix=".initializing-", dir=dest.parent))
        try:
            for name, source in sources.items():
                target = tmp / name
                subprocess.run(
                    ["cp", "--reflink=auto", "--sparse=always", "--", source, target],
                    check=True,
                )
                target.chmod(0o600)
                with target.open("rb") as f:
                    os.fsync(f.fileno())
                if identity(source) != expected[name]:
                    raise ValueError(f"Base image changed during import: {source}")
            ecid, firmware, bundle = bundle_builder(pvg, tmp / "disk", tmp, gb10_clock)
            fw_dest = tmp / "ambrosia.bin"
            shutil.copyfile(firmware, fw_dest)
            fw_dest.chmod(0o600)
            bundle.chmod(0o600)
            for item in (fw_dest, bundle):
                with item.open("rb") as f:
                    os.fsync(f.fileno())
            manifest = {
                "ecid": ecid,
                "swift_clock": gb10_clock,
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
        finally:
            if tmp.exists():
                shutil.rmtree(tmp)

    saved = json.loads((dest / "guest.json").read_text())
    if saved.get("sources") != expected or saved.get("swift_clock") != gb10_clock:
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
    return dest
