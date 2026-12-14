from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from storage import provision


class Storage(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory(dir=Path(__file__).parent)
        self.addCleanup(tmp.cleanup)
        self.disk, self.aux, self.state = [Path(tmp.name) / name
                                          for name in ("base", "nvram", "state")]
        self.disk.write_bytes(b"a" * 2048)
        self.aux.write_bytes(b"b" * 1024)

    def test_reopen_preserves_private_copies_only(self):
        for _ in range(2):
            provision(self.state, self.disk, self.aux)
            for name, original in (("disk", self.disk), ("aux", self.aux)):
                image = self.state / name
                self.assertEqual(image.stat().st_mode & 0o777, 0o600)
                self.assertFalse(original.samefile(image))
                if _ == 0:
                    self.assertEqual(image.read_bytes(), original.read_bytes())
                    with image.open("r+b") as out:
                        out.write(b"guest")
                else:
                    self.assertTrue(image.read_bytes().startswith(b"guest"))
                    self.assertFalse(original.read_bytes().startswith(b"guest"))

    def test_reject_replacement_or_truncation(self):
        provision(self.state, self.disk, self.aux)
        with self.assertRaises(ValueError):
            provision(self.state, self.aux, self.disk)
        (self.state / "aux").write_bytes(b"")
        with self.assertRaises(ValueError):
            provision(self.state, self.disk, self.aux)

    def test_reject_alias_to_base(self):
        provision(self.state, self.disk, self.aux)
        image = self.state / "disk"
        image.unlink()
        image.symlink_to(self.disk)
        with self.assertRaises(ValueError):
            provision(self.state, self.disk, self.aux)


if __name__ == "__main__":
    unittest.main()
