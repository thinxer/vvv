"""Prepare the local firmware configuration for an installed VMApple disk."""

from pathlib import Path
import plistlib
import struct
import subprocess

ROOT = Path(__file__).resolve().parents[2]
CACHE = ROOT / ".cache/vmapple"


def boot_args(args, work):
    target = args.pvg / "ambrosia/target"
    metadata = subprocess.check_output([
        target / "debug/examples/pvg-preflight", args.disk, "--metadata"
    ])
    ecid = int(metadata.split(b"\n", 1)[0].split()[0])
    config = plistlib.loads((args.pvg / "kvm.plist").read_bytes())
    config["BootArgs"] = "serial=3 -v keepsyms=1"
    if getattr(args, "gb10_clock", False) and getattr(args, "audio", False):
        # Darwin 27.2 sched_realtime_timebase_init. CoreAudio requests
        # budgets in 24 MHz ticks. Keep its minimum at 50 * 24 ticks when
        # the host's timebase is 1 GHz (one tick per nanosecond).
        words = [0x5282eb29, 0x72ba36e9, 0x9ba97d09, 0xd36efd29,
                 0xb000628a, 0xb90b7549, 0x529999a9, 0x72b99989]
        original = struct.pack("<8I", *words)
        words[3] = 0x52809609  # mov w9, #1200
        config["Kernel"]["Patch"].append(dict(
            Identifier="com.apple.kernel", Find=original,
            Replace=struct.pack("<8I", *words), Count=1))
    plist = work / "config.plist"
    bundle = work / "config.cpio"
    plist.write_bytes(plistlib.dumps(config))
    subprocess.run([target / "debug/ambrosia-bundle", "create", "--config", plist,
                    "--output", bundle], check=True)
    return ["--firmware", target / "ambrosia.bin", "--bundle", bundle,
            "--ecid", str(ecid), "--disk", args.disk, "--aux", args.aux]
