"""Check copy timing reports using a short synthetic motion window."""
import json
from pathlib import Path
import runpy
import tempfile
import unittest


analyze = runpy.run_path(str(Path(__file__).with_name("pvg") / "copy-times"))["analyze"]
MIB = 1 << 20


class CopyTimes(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        d = Path(tmp.name)
        self.motion = d / "motion-1.json"
        self.worker = d / "worker.log"
        window = dict(round=1, size=[512, 256], start_ns=100_000_000,
                      completed=4, moved=3, motion_fps=0.17)
        self.motion.write_text(json.dumps(dict(rounds=[window])))
        # One presentation just before the window, four inside, one at the
        # excluded endpoint. Inside it the gaps are 10, 30 and 20 ms.
        stamps = [90, 100, 110, 140, 160, 18100]
        (d / "frames.log").write_text("".join(
            f"{ms * 10**6} {n} 512 256 {n}\n" for n, ms in enumerate(stamps, 1)))
        self.lines = []
        for n in range(1, 7):
            # One extra scratch transfer per frame only in the cumulative counters.
            self.lines.append(
                f"copy_frame frame={n} timed={int(n != 4)} missing=0 "
                f"restore_batches=1 restore_copies=2 restore_bytes={2*MIB} restore_ns={n*10**6} "
                f"restore_full_bytes={MIB} restore_repeat_bytes=0 restore_shared_bytes={MIB} "
                f"restore_mixed_ns={n*10**6} restore_full_ns=0 "
                f"write_batches=1 write_copies=1 write_bytes={MIB} write_ns=2000000 "
                f"write_full_bytes={MIB} write_repeat_bytes=0 write_shared_bytes={MIB} "
                f"write_full_ns=2000000 write_mixed_ns=0 "
                f"total_batches={2*n} total_copies={4*n} total_bytes={4*n*MIB} "
                f"total_submits={n} stash_copies={n} stash_bytes={n*MIB}\n")

    def report(self):
        self.worker.write_text("profile frame=100\n" + "".join(self.lines))
        return analyze(self.motion)

    def test_complete_intervals_and_weighted_share(self):
        result = self.report()
        on = result["timed"]
        self.assertEqual(on["frames"], 2)
        self.assertEqual(on["gap_ms"]["mean"], 15)
        self.assertEqual(on["copy_ms"], dict(mean=6, median=6, p95=7))
        self.assertEqual(on["gpu_copy_share_pct"], 40)  # 12 / 30
        self.assertEqual(on["restore_detail"]["mixed_ms"], 4)
        self.assertEqual(on["restore_detail"]["full_copies"]["median"], 1)
        self.assertEqual(on["write_detail"]["full_ms"], 2)
        self.assertEqual(result["control"]["gap_ms"]["mean"], 30)
        self.assertEqual(result["control"]["mib"], 3)
        self.assertEqual(result["visible_fps"], 0.167)

    def with_fetch(self):
        self.lines = [
            line.rstrip() + f" fetch_copies=2 fetch_bytes={2*MIB} fetch_ns=3000000"
            f" total_fetch_copies={2*n} total_fetch_bytes={2*n*MIB}\n"
            for n, line in enumerate(self.lines, 1)
        ]

    def test_attachment_timestamps_are_separate(self):
        self.with_fetch()
        result = self.report()
        timed = result["timed"]
        self.assertEqual(timed["copy_ms"]["mean"], 6)
        self.assertEqual(timed["fetch_ms"]["mean"], 3)
        self.assertEqual(timed["combined_ms"], dict(mean=9, median=9, p95=10))
        self.assertEqual(timed["gpu_combined_share_pct"], 60)
        self.assertEqual(result["control"]["fetch_mib"], 2)
        self.assertNotIn("fetch_ms", result["control"])

    def test_fetch_counter_mismatch(self):
        self.with_fetch()
        self.lines[2] = self.lines[2].replace(" fetch_copies=2", " fetch_copies=1")
        with self.assertRaisesRegex(ValueError, "fetch_copies: measured 1, runtime 2"):
            self.report()

    def test_partial_fetch_counters(self):
        self.with_fetch()
        self.lines[2] = self.lines[2].replace(" fetch_ns=3000000", "")
        with self.assertRaisesRegex(ValueError, "incomplete attachment counters"):
            self.report()

    def test_untimed_window(self):
        self.lines = [line.replace("timed=1", "timed=0") for line in self.lines]
        with self.assertRaisesRegex(ValueError, "no timed frames"):
            self.report()

    def test_missing_timestamp(self):
        self.lines[2] = self.lines[2].replace("missing=0", "missing=1")
        with self.assertRaisesRegex(ValueError, "unavailable timestamps"):
            self.report()

    def test_uninstrumented_transfer(self):
        self.lines[2] = self.lines[2].replace("restore_copies=2", "restore_copies=1")
        with self.assertRaisesRegex(ValueError, "copies: measured 2, runtime 3"):
            self.report()

    def test_missing_control_frame(self):
        del self.lines[3]
        with self.assertRaisesRegex(ValueError, "discontinuous"):
            self.report()

    def test_truncated_log(self):
        del self.lines[4:]
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.report()


if __name__ == "__main__":
    unittest.main()
