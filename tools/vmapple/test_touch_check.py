"""Exercise the complete login policy with simulated osascript calls."""
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest


AGENT = plistlib.loads(Path(__file__).with_name("org.vvv.touch.plist").read_bytes())


class TouchCheckTests(unittest.TestCase):
    def check_agent(self, readings, *, status=0, bind_error=False):
        program, *flags, script = AGENT["ProgramArguments"]
        # Command substitutions run in subshells. Keep their counters on disk.
        stubs = r"""
        sleep() { :; }
        osascript() {
            case "$5" in
                bind)
                    echo bind >> calls
                    [ ! -f bind_error ] ;;
                probe)
                    read -r value < readings || exit 99
                    tail -n +2 readings > next && mv next readings
                    echo "probe $value" >> calls
                    [ "$value" != error ] || exit 1
                    echo "$value" ;;
                *) exit 98 ;;
            esac
        }
        """
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            if bind_error:
                (root / "bind_error").touch()
            (root / "readings").write_text("".join(f"{value}\n" for value in readings))
            calls = root / "calls"
            calls.touch()
            result = subprocess.run([program, *flags, stubs + script], cwd=root,
                                    capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, status, result.stderr)
            return calls.read_text().splitlines()

    def test_single_self_contained_graphical_login_job(self):
        self.assertEqual(AGENT["Label"], "org.vvv.touch")
        self.assertEqual(AGENT["LimitLoadToSessionType"], "Aqua")
        self.assertTrue(AGENT["RunAtLoad"])
        self.assertFalse(AGENT.get("KeepAlive", False))
        script = AGENT["ProgramArguments"][-1]
        self.assertNotIn("LaunchDaemons", script)
        self.assertNotIn("launchctl", script)
        self.assertIn("function resetTouchscreen()", script)
        self.assertIn("screen.touchCapabilities", script)

    def test_healthy_or_disabled_touchscreen_is_left_alone(self):
        self.assertEqual(self.check_agent([1]), ["probe 1"])
        self.assertEqual(self.check_agent([0, 1]), ["probe 0", "probe 1"])
        self.assertEqual(self.check_agent(["absent"]), ["probe absent"])

    def test_missing_screen_or_probe_error_is_not_a_negative_reading(self):
        self.assertEqual(self.check_agent([0, "error", 0, "unavailable", 1]),
                         ["probe 0", "probe error", "probe 0", "probe unavailable", "probe 1"])
        self.assertEqual(self.check_agent(["error"] * 5, status=1), ["probe error"] * 5)

    def test_verifies_initial_binding(self):
        self.assertEqual(self.check_agent([0, 0, 1]), ["probe 0", "probe 0", "bind", "probe 1"])

    def test_retries_when_windowserver_missed_the_binding(self):
        self.assertEqual(self.check_agent([0] * 6 + [1]),
                         ["probe 0", "probe 0", "bind"] * 3 + ["probe 1"])

    def test_rechecks_after_failed_bind_and_reports_lost_device(self):
        self.assertEqual(self.check_agent([0, 0, 1], bind_error=True),
                         ["probe 0", "probe 0", "bind", "probe 1"])
        self.assertEqual(self.check_agent([0, 0, "absent"], status=1),
                         ["probe 0", "probe 0", "bind", "probe absent"])

    def test_stops_after_initial_bind_and_two_retries(self):
        self.assertEqual(self.check_agent([0] * 8, status=1),
                         ["probe 0", "probe 0", "bind"] * 3 + ["probe 0", "probe 0"])


if __name__ == "__main__":
    unittest.main()
