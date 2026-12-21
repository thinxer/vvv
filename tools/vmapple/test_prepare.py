"""Verify private VMApple guest directory preparation without large images."""

import json
import os
import plistlib
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from prepare import append_disk_images_patches, build_bundle, prepare_guest


class PrepareGuestTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        self.pvg = root / "pvg"
        self.pvg.mkdir()
        self.fw = self.pvg / "ambrosia.bin"
        self.fw.write_bytes(b"FW")
        self.disk = root / "disk.img"
        self.aux = root / "aux.bin"
        self.guest = root / "guests/macos"
        self.disk.write_bytes(b"root-image")
        self.aux.write_bytes(b"aux-image")

    def tearDown(self):
        self.temp.cleanup()

    def fake_bundle(self, pvg, disk, out_dir, gb10_clock=False, mach24=False, restore_bundle=None):
        bundle = out_dir / "config.cpio"
        suffix = b"-1GHZ" if gb10_clock else b"-24" if mach24 else b""
        bundle.write_bytes(b"CPIO" + suffix)
        return 123456789, self.fw, bundle

    def test_disk_images_patches_shape(self):
        config = {}
        append_disk_images_patches(config)
        patches = config["Kernel"]["Patch"]
        self.assertEqual(len(patches), 4)
        identifiers = [p["Identifier"] for p in patches]
        self.assertEqual(identifiers.count("com.apple.kernel"), 2)
        self.assertEqual(identifiers.count("com.apple.driver.AppleDiskImages2"), 2)
        for patch in patches:
            self.assertGreater(len(patch["Find"]), 0)
            self.assertEqual(len(patch["Find"]), len(patch["Replace"]))
            self.assertNotEqual(patch["Find"], patch["Replace"])
            self.assertEqual(patch["Count"], 1)
            self.assertEqual(patch["Expect"], 1)

    def test_mach24_preflight_and_bundle(self):
        target = self.pvg / "ambrosia/target"
        target.mkdir(parents=True)
        fw = target / "ambrosia.bin"
        # A previous build advertised Mach 24 MHz for a different kernel.
        fw.write_bytes(b"VMApple Mach timebase 24 MHz over 1 GHz")
        with self.assertRaisesRegex(ValueError, "Rebuild Ambrosia"):
            build_bundle(self.pvg, self.disk, self.pvg, mach24=True)
        fw.write_bytes(b"Mach 24 MHz requires the 26C62 VMApple boot collection")
        base = {"Kernel": {"Patch": []}}
        (self.pvg / "kvm.plist").write_bytes(plistlib.dumps(base))
        saved = []
        restored = {"Kernel": {"Patch": [{"Identifier": "from restore"}]}}

        def output(command):
            if command[1] == "--read-config":
                self.assertEqual(command[2], self.disk.with_name("config.cpio"))
                return plistlib.dumps(restored)
            return b"1234 24000000\n" if "--mach-24mhz" in command else b"1234\n"

        def pack(command, check):
            saved.append(plistlib.loads(command[command.index("--config") + 1].read_bytes()))

        with patch("prepare.subprocess.run", side_effect=pack), patch(
            "prepare.subprocess.check_output", side_effect=output
        ) as preflight:
            ecid, _, bundle = build_bundle(self.pvg, self.disk, self.pvg, mach24=True)
            self.assertEqual(ecid, 1234)
            self.assertEqual(preflight.call_args.args[0][-3:], ["--metadata", "--mach-24mhz", bundle])
            build_bundle(self.pvg, self.disk, self.pvg)
            self.assertEqual(preflight.call_args.args[0][-1], "--metadata")
            restored["BootArgs"] = "already prepared"
            with self.assertRaisesRegex(ValueError, "original 26C62"):
                build_bundle(self.pvg, self.disk, self.pvg, mach24=True)
            restored.pop("BootArgs")
            preflight.side_effect = [plistlib.dumps(restored), b"1234\n"]
            with self.assertRaisesRegex(ValueError, "Rebuild pvg-preflight"):
                build_bundle(self.pvg, self.disk, self.pvg, mach24=True)
        self.assertEqual(saved[0]["BootArgs"], saved[1]["BootArgs"] + " vvv_mach24=1 wfe_events_sec=24000")
        scaled, unscaled = (entry["Kernel"]["Patch"] for entry in saved[:2])
        self.assertEqual(scaled[0], restored["Kernel"]["Patch"][0])
        scaled = scaled[1:]
        self.assertEqual(len(scaled), 4)
        self.assertEqual(scaled[0], unscaled[0])
        self.assertEqual(scaled[2], unscaled[2])
        self.assertEqual(scaled[1]["Find"], unscaled[1]["Find"])
        self.assertEqual(scaled[3]["Replace"], unscaled[3]["Replace"])
        # The 27.3 call site must still reach the beginning of the helper.
        call = int.from_bytes(scaled[1]["Replace"][16:20], "little")
        self.assertEqual(call >> 26, 0b100101)
        self.assertEqual(0x30DA378 + 16 + (call & 0x3FFFFFF) * 4, 0x389610C + 36)
        self.assertEqual(scaled[3]["Find"][32:40], bytes.fromhex("c9b8ff9029dd44f9"))

    def test_mach24_is_exclusive_and_persistent(self):
        def prepare(**options):
            return prepare_guest(
                self.guest, self.pvg, self.disk, self.aux, bundle_builder=self.fake_bundle, **options
            )

        with self.assertRaisesRegex(ValueError, "single guest clock"):
            prepare(gb10_clock=True, mach24=True)
        self.assertFalse(self.guest.exists())
        restore = self.disk.with_name("config.cpio")
        with self.assertRaises(FileNotFoundError):
            prepare(mach24=True)
        restore.write_bytes(b"restore")
        prepare(mach24=True)
        self.assertEqual((self.guest / "config.cpio").read_bytes(), b"CPIO-24")
        manifest = json.loads((self.guest / "guest.json").read_text())
        self.assertTrue(manifest["mach24"])
        self.assertFalse(manifest["swift_clock"])
        with self.assertRaisesRegex(ValueError, "clock option"):
            prepare(refresh_bundle=True)
        prepare(mach24=True, refresh_bundle=True)
        restore.write_bytes(b"changed restore")
        with self.assertRaisesRegex(ValueError, "Different base images"):
            prepare(mach24=True, refresh_bundle=True)

    def test_refresh_bundle_updates_firmware_and_cpio(self):
        prepare_guest(
            self.guest,
            self.pvg,
            self.disk,
            self.aux,
            gb10_clock=True,
            bundle_builder=self.fake_bundle,
        )
        (self.guest / "disk").write_bytes(b"private-ok")
        (self.guest / "aux").write_bytes(b"aux-priv0")

        def updated_bundle(pvg, disk, out_dir, gb10_clock=False, mach24=False):
            self.assertEqual(disk, self.guest / "disk")
            bundle = out_dir / "config.cpio"
            bundle.write_bytes(b"CPIO-UPDATED")
            self.fw.write_bytes(b"FW-UPDATED")
            return 123456789, self.fw, bundle

        prepare_guest(
            self.guest,
            self.pvg,
            self.disk,
            self.aux,
            gb10_clock=True,
            refresh_bundle=True,
            bundle_builder=updated_bundle,
        )
        self.assertEqual((self.guest / "ambrosia.bin").read_bytes(), b"FW-UPDATED")
        self.assertEqual((self.guest / "config.cpio").read_bytes(), b"CPIO-UPDATED")
        self.assertEqual((self.guest / "disk").read_bytes(), b"private-ok")
        self.assertEqual((self.guest / "aux").read_bytes(), b"aux-priv0")

        def wrong_ecid_bundle(pvg, disk, out_dir, gb10_clock=False, mach24=False):
            bundle = out_dir / "config.cpio"
            bundle.write_bytes(b"CPIO-BAD-ECID")
            return 999999999, self.fw, bundle

        with self.assertRaises(ValueError):
            prepare_guest(
                self.guest,
                self.pvg,
                self.disk,
                self.aux,
                gb10_clock=True,
                refresh_bundle=True,
                bundle_builder=wrong_ecid_bundle,
            )
        self.assertEqual((self.guest / "config.cpio").read_bytes(), b"CPIO-UPDATED")

    def test_rejects_non_regular_source(self):
        fifo = Path(self.temp.name) / "fifo"
        os.mkfifo(fifo)
        with self.assertRaises(ValueError):
            prepare_guest(self.guest, self.pvg, fifo, self.aux, bundle_builder=self.fake_bundle)

    def test_private_copy_manifest_and_tamper_checks(self):
        prepare_guest(
            self.guest,
            self.pvg,
            self.disk,
            self.aux,
            gb10_clock=True,
            bundle_builder=self.fake_bundle,
        )
        self.assertFalse(self.disk.samefile(self.guest / "disk"))
        self.assertFalse(self.aux.samefile(self.guest / "aux"))
        manifest = json.loads((self.guest / "guest.json").read_text())
        self.assertEqual(manifest["ecid"], 123456789)
        self.assertTrue(manifest["swift_clock"])
        self.assertEqual((self.guest / "config.cpio").read_bytes(), b"CPIO-1GHZ")

        (self.guest / "disk").write_bytes(b"session-write!")
        self.assertEqual(self.disk.read_bytes(), b"root-image")
        with self.assertRaises(ValueError):
            prepare_guest(self.guest, self.pvg, self.disk, self.aux, bundle_builder=self.fake_bundle)

        (self.guest / "disk").write_bytes(b"session-ok")
        prepare_guest(
            self.guest,
            self.pvg,
            self.disk,
            self.aux,
            gb10_clock=True,
            bundle_builder=self.fake_bundle,
        )
        with self.assertRaises(ValueError):
            prepare_guest(
                self.guest,
                self.pvg,
                self.disk,
                self.aux,
                gb10_clock=False,
                bundle_builder=self.fake_bundle,
            )

        extra = Path(self.temp.name) / "shared"
        os.link(self.guest / "aux", extra)
        with self.assertRaises(ValueError):
            prepare_guest(
                self.guest,
                self.pvg,
                self.disk,
                self.aux,
                gb10_clock=True,
                bundle_builder=self.fake_bundle,
            )
        extra.unlink()

        (self.guest / "aux").unlink()
        (self.guest / "aux").symlink_to(self.aux)
        with self.assertRaises(ValueError):
            prepare_guest(
                self.guest,
                self.pvg,
                self.disk,
                self.aux,
                gb10_clock=True,
                bundle_builder=self.fake_bundle,
            )


if __name__ == "__main__":
    unittest.main()
