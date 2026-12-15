"""Exercise the desktop reader and motion detector without a guest."""

import io
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch

from display import frames

origin = runpy.run_path(str(Path(__file__).with_name("bench")))["origin"]


class DesktopTest(unittest.TestCase):
    def read(self, wire):
        with patch("display.socket.socket") as sock:
            sock.return_value.__enter__.return_value.makefile.return_value = io.BytesIO(wire)
            return [(w, h, seq, ns, bytes(pixels)) for w, h, seq, ns, pixels in frames()]

    def test_mode_switch_and_skipped_frame(self):
        wire = b"BGRA 1 1 42 601\nABCD" + b"BGRA 1 2 44 609\n01234567"
        self.assertEqual(self.read(wire), [(1, 1, 42, 601, b"ABCD"), (1, 2, 44, 609, b"01234567")])

    def test_incomplete_or_invalid_frame(self):
        with self.assertRaises(EOFError):
            self.read(b"BGRA 2 2 1 22\nshort")
        with self.assertRaises(ValueError):
            self.read(b"BGRA 10000 1 1 22\n")

    def test_non_aligned_retina_width(self):
        w, h = 2732, 2048
        data = bytearray(w*h*4)
        stripe = bytes((201, 191, 18, 255)) * 1360
        for row in range(203, 1183):
            at = (row*w + 313) * 4
            data[at:at+len(stripe)] = stripe
        self.assertEqual(origin(data, w, h), (313, 203))

    def test_window_edges(self):
        def scene(x, y, height):
            data = bytearray(3840 * 2160 * 4)
            stripe = bytes((201, 191, 18, 255)) * 1360
            for row in range(y, y + height):
                at = 4 * (row * 3840 + x)
                data[at:at+len(stripe)] = stripe
            return data

        self.assertIsNone(origin(scene(210, 384, 1)))
        for x, y in ((211, 416), (211, 415), (212, 415), (1280, 980)):
            self.assertEqual(origin(scene(x, y, 980)), (x, y))


if __name__ == "__main__":
    unittest.main()
