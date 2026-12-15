"""Verify private VMApple guest directory preparation without large images."""

import json
import os
from pathlib import Path
import tempfile
import unittest

from prepare import prepare_guest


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
