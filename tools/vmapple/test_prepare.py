"""Verify private VMApple guest directory preparation without large images."""

import json
import os
from pathlib import Path
import tempfile
import unittest

from prepare import append_disk_images_patches, prepare_guest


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

    def fake_bundle(self, pvg: Path, disk: Path, out_dir: Path, gb10_clock: bool = False):
        bundle = out_dir / "config.cpio"
        bundle.write_bytes(b"CPIO-1GHZ" if gb10_clock else b"CPIO")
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

        def updated_bundle(pvg: Path, disk: Path, out_dir: Path, gb10_clock: bool = False):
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

        def wrong_ecid_bundle(pvg: Path, disk: Path, out_dir: Path, gb10_clock: bool = False):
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
