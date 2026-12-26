"""Exercise the desktop reader and motion detector without a guest."""

import fcntl
import io
import mmap
import os
from pathlib import Path
import runpy
import socket
import struct
import tempfile
import unittest
from unittest.mock import patch

from display import frames, read_bridge

bench = runpy.run_path(str(Path(__file__).with_name("bench")))
video = runpy.run_path(str(Path(__file__).with_name("pvg") / "bench-video"))
origin = bench["origin"]


class DesktopTest(unittest.TestCase):
    def test_video_counts_completions_and_reports_actual_lease_formats(self):
        rows = [
            # sequence, format, present, received, encoded, conversion, encode, bytes
            (1, 0, 0, 0, 8, 1, 2, 3),
            (2, 1, 2, 6, 10, 1, 2, 3),
            (3, 3, 16, 17, 25, 2, 6, 7),
            (4, 3, 25, 26, 30, 1, 3, 5),
        ]
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            (root / "frames.log").write_text("10 1 4 2 1\n16 2 4 2 2\n25 3 4 2 3\n")
            (root / "scan-times.log").write_text("10 Bgra 4\n16 Yuv444 2\n25 Yuv444 3\n")
            with patch.dict(video["summarize"].__globals__, Path=lambda file: root / file):
                result = video["summarize"](rows, 10, 30, None, None)
        self.assertEqual(result["encoded"], 2)
        self.assertEqual(result["formats"], {1: 1, 3: 1})
        self.assertEqual(result["completed"], 3)
        self.assertEqual(result["bytes"], 10)
        self.assertAlmostEqual(result["producer_mean_ms"], 7.5e-6)
        self.assertAlmostEqual(result["output_mean_ms"], 15e-6)
        self.assertAlmostEqual(result["delivery_mean_ms"], 8.5e-6)
        self.assertAlmostEqual(result["delivery_p95_ms"], 9e-6)
        self.assertEqual(result["producer_60hz_miss_percent"], 0)
        self.assertEqual(result["output_60hz_miss_percent"], 0)
        self.assertAlmostEqual(result["output_p95_ms"], 15e-6)
        self.assertAlmostEqual(result["scan_mean_ms"], 3e-6)

    def test_video_counts_an_output_stall_at_the_interval_edge(self):
        rows = [
            (1, 3, 1, 2, 100_000_002, 1, 2, 3),
            (2, 3, 100_000_001, 100_000_002, 110_000_002, 1, 2, 3),
        ]
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            (root / "frames.log").write_text("1 1 4 2 1\n100000001 2 4 2 2\n")
            with patch.dict(video["summarize"].__globals__, Path=lambda file: root / file):
                result = video["summarize"](rows, 1, 120_000_002, None, None)
        self.assertEqual(result["producer_p99_ms"], 100)
        self.assertEqual(result["producer_over_100ms"], 0)
        self.assertEqual(result["output_over_100ms"], 1)
        self.assertEqual(result["output_p99_ms"], 100.000001)
        self.assertEqual(result["output_longest_ms"], 100.000001)

    def test_gap_budget_uses_complete_intervals_and_exact_60hz(self):
        mean, p95, late = bench["gap_stats"](
            [0, 16_666_666, 33_333_333], (0, 25_000_000))
        self.assertAlmostEqual(mean, 16.6666665)
        self.assertEqual(p95, 25)
        self.assertEqual(late, 50)

    def test_scene_checks_window_order_scale_and_geometry(self):
        desktop = [["Finder", {"X": 500}], ["Safari", {"X": 582}]]
        monitor = [["Activity Monitor", {"X": 702}], *desktop]
        check = bench["check_scene"]
        first = check("desktop", dict(scale=2, windows=desktop))
        check("monitor", dict(scale=2, windows=monitor))
        for scale, windows in [(1, desktop), (2, desktop[::-1]), (2, monitor),
                               (2, [["Finder", {"X": 501}], desktop[1]])]:
            with self.assertRaises(SystemExit):
                check("desktop", dict(scale=scale, windows=windows), first)
        with self.assertRaises(SystemExit):
            check("monitor", first)

    def test_motion_checks_scene_before_returning_focus(self):
        script = bench["motion_script"]
        active = script(2, False, True)
        self.assertLess(active.index(b"BEGIN-MOTION-2"), active.index(b"PVG-LAYOUT"))
        self.assertLess(active.index(b"PVG-LAYOUT"), active.index(b"END-MOTION-2"))
        self.assertLess(active.index(b"END-MOTION-2"), active.index(b"previous.activate"))
        self.assertLess(active.index(b"previous.activate"), active.index(b"w.orderOut"))
        self.assertLess(max(map(len, active.splitlines())), 1024)
        background = script(2, True, True)
        self.assertIn(b"PVG-LAYOUT", background)
        self.assertNotIn(b"previous.activate", background)
        self.assertNotIn(b"PVG-LAYOUT", script(2, False, False))

    def test_motion_rejects_missing_or_changed_layout_before_exit(self):
        finish = bench["finish_motion"]
        layout = dict(scale=2, windows=[])
        end = b"END-MOTION-2 623\n"
        expected = b'PVG-LAYOUT {"scale":2,"windows":[]}\r\n'
        self.assertEqual(finish(io.BytesIO(expected + end), 2, layout)[1], b"623")
        for output in [end, expected.replace(b"2", b"1") + end]:
            with self.assertRaises(SystemExit):
                finish(io.BytesIO(output), 2, layout)
        self.assertEqual(finish(io.BytesIO(end), 2, None)[1], b"623")

    def test_tail_uses_nearest_rank_and_strict_stall_limit(self):
        self.assertEqual(bench["gap_tail"]([5]), (None, 0))
        # 98 short gaps, one exactly 100 ms and one just over.
        times = [*range(99), 100_000_098, 200_000_099]
        self.assertEqual(bench["gap_tail"](times), (100, 1))

    def test_desktop_budget_checks_each_limit_before_rounding(self):
        result = dict(moved=1080, p95_ms=16.67, p99_ms=25, over_100ms=0,
                      cpu_seconds={"worker": 10.8, "total": 32.4})
        self.assertEqual(list(bench["budget_failures"](result)), [])
        for key, value in (("p95_ms", 16.670001), ("p99_ms", 25.000001), ("over_100ms", 1)):
            self.assertEqual(len(list(bench["budget_failures"]({**result, key: value}))), 1)
        for component in ("worker", "total"):
            cpu = result["cpu_seconds"].copy()
            cpu[component] += .0001
            self.assertEqual(len(list(bench["budget_failures"]({**result, "cpu_seconds": cpu}))), 1)
        del result["cpu_seconds"]
        self.assertEqual(list(bench["budget_failures"](result)), ["missing CPU measurements"])

    def test_single_frame_has_only_boundary_gaps(self):
        self.assertEqual(bench["gap_stats"]([123]), (None, None, None))
        self.assertEqual(bench["gap_stats"]([123], (123, 25_000_000)), (None, 25, None))

    def test_trace_motion_keeps_missing_and_repeated_positions(self):
        start = 1_000_000_000
        times = [start - 10, start, start + 10, start + 20, start + 30, start + 18_000_000_000]
        positions = [(1, 2), (1, 2), None, (1, 2), (3, 4), None]
        trace = []
        measure = bench["measure"]
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            (root / "frames.log").write_text("".join(
                f"{t} {i} 8 8 {i}\n" for i, t in enumerate(times)))
            with (patch.dict(measure.__globals__,
                             Path=lambda file: root / file,
                             guest_command=lambda *_: io.BytesIO(),
                             wait=lambda *_: ((None, b"5"), None),
                             cpu_roots=lambda: {}, cpu_snapshot=lambda _: None,
                             frames=lambda: ((8, 8, i, t, positions[i]) for i, t in enumerate(times)),
                             origin=lambda p, *_: p),
                  patch.object(bench["time"], "monotonic_ns", side_effect=[0, *(t + 1 for t in times)])):
                result = measure(1, False, (8, 8), trace=trace)
        self.assertEqual(result["received"], 4)
        self.assertEqual(result["moved"], 1)
        self.assertEqual(result["over_100ms"], 1)
        self.assertEqual(result["producer_over_100ms"], 0)
        self.assertEqual(result["producer_p99_ms"], 10 / 1e6)
        self.assertEqual(trace, [
            (1, start, start + 1, 1, 2, 0),
            (2, start + 10, start + 11, None, None, 0),
            (3, start + 20, start + 21, 1, 2, 0),
            (4, start + 30, start + 31, 3, 4, 1),
        ])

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

    def test_bridge_rejects_old_protocol_inline_frames_and_missing_fds(self):
        for flags, version, length in [(1, 1, 20), (0, 2, 24), (1, 2, 20)]:
            client, server = socket.socketpair()
            with client, server, client.makefile("rb", buffering=0) as stream:
                server.sendall(struct.pack("<BBHI", 8, flags, version, length))
                server.shutdown(socket.SHUT_WR)
                with self.assertRaises(ValueError):
                    next(read_bridge(stream, client))

    def test_bridge_lease_held_until_reader_closes(self):
        client, server = socket.socketpair()
        with client, server, client.makefile("rb", buffering=0) as stream, \
                os.fdopen(os.memfd_create("test-frame", os.MFD_ALLOW_SEALING), "wb") as owner:
            server.settimeout(1)
            client.settimeout(1)
            owner.write(b"abcd")
            owner.flush()
            fcntl.fcntl(owner, fcntl.F_ADD_SEALS, fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_WRITE)
            server.sendall(struct.pack("<BBHI", 9, 0, 2, 16) + bytes(16))
            frame = struct.pack("<BBHIIIIQ", 8, 1, 2, 20, 0, 1, 1, 11)
            with open(f"/proc/self/fd/{owner.fileno()}", "rb") as loan:
                fcntl.flock(loan, fcntl.LOCK_SH)
                # An HDR replay can arrive before this reader's BGRA request.
                replay = struct.pack("<BBHIIIIQ", 8, 9, 2, 20, 0, 1, 1, 10)
                socket.send_fds(server, [replay], [loan.fileno()])
                socket.send_fds(server, [frame], [loan.fileno()])
            reader = read_bridge(stream, client)
            w, h, seq, stamp, pixels = next(reader)
            self.assertEqual(server.recv(8), struct.pack("<BBHI", 26, 0, 2, 0))
            self.assertEqual((w, h, seq, stamp), (1, 1, 1, 11))
            self.assertIsInstance(pixels, mmap.mmap)
            self.assertEqual(pixels[:], b"abcd")
            with self.assertRaises(BlockingIOError):
                fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
            reader.close()
            self.assertTrue(pixels.closed)
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_non_aligned_retina_width(self):
        w, h = 2732, 2048
        data = bytearray(w*h*4)
        stripe = bytes((201, 191, 18, 255)) * 1360
        for row in range(203, 1183):
            at = (row*w + 313) * 4
            data[at:at+len(stripe)] = stripe
        self.assertEqual(origin(data, w, h), (313, 203))

    def test_benchmark_host_memory(self):
        with tempfile.TemporaryDirectory() as directory:
            proc = Path(directory)
            snapshot = bench["host_memory"]
            delta = bench["host_memory_delta"]
            self.assertEqual(snapshot(proc), {})
            (proc / "pressure").mkdir()
            (proc / "pressure/memory").write_text("some total=100\nfull avg10=0.00 total=12\n")
            (proc / "vmstat").write_text(
                "compact_stall 4\ncompact_fail 2\npgfree 77\n"
                "compact_migrate_scanned 10000000000\noom_kill 0\n")
            (proc / "buddyinfo").write_text(
                "Node 0, zone DMA 0 0 0 0 0 99\n"
                "Node 0, zone Normal 1 0 0 0 0 1\n"
                "Node 1, zone Normal 0 0 0 0 0 0 1\n")
            first = snapshot(proc, 65536)
            self.assertEqual(first["normal_free_bytes"], (6 << 20) + 65536)
            self.assertEqual(first["normal_free_ge_2m_bytes"], 6 << 20)
            (proc / "pressure/memory").write_text("full avg10=0.00 total=123\n")
            (proc / "vmstat").write_text(
                "compact_stall 9\ncompact_fail 1\n"
                "compact_migrate_scanned 10000123456\noom_kill 0\n")
            (proc / "buddyinfo").write_text("Node 0, zone Normal 1 0 0 0 0 0 0 0 12 0\n")
            last = snapshot(proc, 4096)
            self.assertEqual(delta(first, last), dict(
                compact_stall=5, compact_migrate_scanned=123456, oom_kill=0, memory_full_us=111,
                normal_free_bytes=dict(before=(6 << 20) + 65536, after=(12 << 20) + 4096),
                normal_free_ge_2m_bytes=dict(before=6 << 20, after=0)))
            self.assertEqual(delta(first, {}), {})
            self.assertEqual(delta(first, {"oom_kill": 1}), {"oom_kill": 1})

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
