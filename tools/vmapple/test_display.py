"""Exercise the desktop reader and motion detector without a guest."""

import io
from pathlib import Path
import runpy
import struct
import tempfile
import unittest
from unittest.mock import patch

from display import frames, read_bridge

bench = runpy.run_path(str(Path(__file__).with_name("bench")))
origin = bench["origin"]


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

    def test_bridge_control_and_primary_scanout(self):
        def frame(ns):
            return struct.pack("<BBHIIIIQ", 8, 0, 1, 24, 0, 1, 1, ns) + b"abcd"

        config = struct.pack("<BBHI", 9, 0, 1, 16) + bytes(16)
        wire = config + frame(11) + config + frame(15)
        self.assertEqual(list(read_bridge(io.BytesIO(wire))),
                         [(1, 1, 1, 11, b"abcd"), (1, 1, 2, 15, b"abcd")])
        with self.assertRaises(ValueError):
            list(read_bridge(io.BytesIO(wire + frame(15))))
        with self.assertRaises(EOFError):
            list(read_bridge(io.BytesIO(wire[:-1])))
        with self.assertRaises(ValueError):
            list(read_bridge(io.BytesIO(struct.pack("<BBHI", 8, 0, 1, 20) + bytes(20))))

    def test_non_aligned_retina_width(self):
        w, h = 2732, 2048
        data = bytearray(w*h*4)
        stripe = bytes((201, 191, 18, 255)) * 1360
        for row in range(203, 1183):
            at = (row*w + 313) * 4
            data[at:at+len(stripe)] = stripe
        self.assertEqual(origin(data, w, h), (313, 203))

    def test_gap_percentile_keeps_submillisecond_precision(self):
        samples = [90.0, 16.670001] + [12.0] * 18
        self.assertEqual(bench["p95"](samples), 16.670001)
        self.assertEqual(bench["p95"]([17.0]), 17.0)

    def test_guest_shell_output_and_early_exit(self):
        with bench["guest_command"](b"BEGIN-MOTION-1", "/bin/echo") as log:
            bench["wait"](log, rb"BEGIN-MOTION-1[\r\n]", timeout=2)
        with self.assertRaisesRegex(SystemExit, "Guest shell exited"):
            with bench["guest_command"](b"missing", "/bin/true") as log:
                bench["wait"](log, b"never", timeout=2)

    def test_serial_starts_after_previous_output(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "vm.log"
            path.write_bytes(b"old output\n")

            def serial_send(command):
                with path.open("ab") as stream:
                    stream.write(command)

            with patch.dict(bench["main"].__globals__, serial_log_path=lambda: path, send=serial_send):
                with bench["guest_command"](b"new output\n", None) as log:
                    self.assertEqual(log.read(), b"new output\n")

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
