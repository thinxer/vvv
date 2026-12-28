"""Exercise the shared display helper without a desktop session."""
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import Mock, patch


helper = runpy.run_path(str(Path(__file__).with_name("vvv-output-scale")))


def pq_output(nits):
    return f"""output: 3
        primaries_named: bt2020
        tf_named: st2084_pq
        luminances (cd/m²): min 0.0050 max 10000 reference {nits}
        target_luminances (cd/m²): min 0.0050 max 10000
    """


class WhiteTest(unittest.TestCase):
    def test_brightness_is_relative_to_nominal_white(self):
        white = helper["nominal_white"]
        self.assertEqual(white(pq_output(186), 100), 186)
        self.assertEqual(white(pq_output(99), 50), 198)
        self.assertEqual(white(pq_output(406), 200), 203)

    def test_unknown_or_ambiguous_outputs_preserve_pq(self):
        white = helper["nominal_white"]
        info = pq_output(203)
        for invalid in ["", info + info, info.replace("st2084_pq", "unknown"),
                        pq_output("unknown"), pq_output(10001)]:
            self.assertEqual(white(invalid, 100), 0)
        self.assertEqual(white(info, 0), 0)

    def test_sdr_and_idle_keep_white_for_the_first_hdr_frame(self):
        calibration = helper["Calibration"]("Virtual-1")
        desktop = Mock()
        sdr = pq_output(80).replace("st2084_pq", "srgb")
        desktop.white.side_effect = [203, 203, helper["nominal_white"](sdr, 100), None, 0, 0]
        self.assertEqual(calibration.update(desktop, "2"), 1)
        self.assertEqual(calibration.update(desktop, "2"), 3)
        for request in ("1", "1", "0", "2"):
            calibration.update(desktop, request)
            self.assertEqual(calibration.white, 203)
        self.assertEqual(desktop.white.call_count, 4)
        for _ in range(2):
            calibration.update(desktop, "2")
        self.assertEqual(calibration.white, 0)

    def test_idle_and_wake_do_not_cancel_dimming(self):
        samples = [186, 186, None, None, 142, 186, 186, 198, None, 198, 203, 203, 0, 0]
        calibration = helper["Calibration"]()
        changes = []
        for nits in samples:
            before = calibration.white
            calibration.sample(nits)
            if before != calibration.white:
                changes.append(calibration.white)
        self.assertEqual(changes, [186, 203, 0])

    def test_rounding_the_slider_does_not_move_nominal_white(self):
        white = helper["nominal_white"]
        self.assertEqual(white(pq_output(99), 49, 203), 203)
        self.assertEqual(white(pq_output(98), 49, 203), 200)

    def test_idle_skips_the_probe_and_multiple_outputs_disable_calibration(self):
        gnome = object.__new__(helper["Gnome"])
        gnome.bus = Mock()
        gnome.bus.get_object.return_value.GetIdletime.side_effect = [8000, 20, 40]
        gnome.props = Mock()
        output = {"active": True, "connector": "Virtual-1", "value": 100}
        gnome.props.Get.side_effect = [(1, [output, output]), (2, [output])]
        with patch("subprocess.check_output", return_value=pq_output(198)) as probe:
            self.assertIsNone(gnome.white("Virtual-1"))
            gnome.props.Get.assert_not_called()
            self.assertEqual(gnome.white("Virtual-1"), 0)
            probe.assert_not_called()
            self.assertEqual(gnome.white("Virtual-1"), 198)
            probe.assert_called_once()

    def test_legacy_luminance_is_a_per_mode_percentage(self):
        gnome = object.__new__(helper["Gnome"])
        gnome.dbus = Mock(DBusException=RuntimeError)
        gnome.props = Mock()
        gnome.props.Get.side_effect = [(7, []), [
            {"connector": "Virtual-1", "color-mode": 0, "luminance": 100},
            {"connector": "Virtual-1", "color-mode": 1, "luminance": 50},
        ]]
        self.assertEqual(gnome.brightness("Virtual-1"), 50)


class DisplayTest(unittest.TestCase):
    def test_one_edid_for_both_desktops(self):
        with tempfile.TemporaryDirectory() as root:
            connector = Path(root) / "card0-Virtual-1"
            connector.mkdir()
            (connector / "status").write_text("connected")
            edid = bytearray(384)
            edid[128] = 0x70
            edid[140:142] = (1920 - 1).to_bytes(2, "little")
            edid[148:150] = (1080 - 1).to_bytes(2, "little")
            edid[66] = 254
            (connector / "edid").write_bytes(edid)
            other = Path(root) / "card1-HDMI-A-1"
            other.mkdir()
            (other / "status").write_text("disconnected")
            with patch.dict(helper["virtual_output"].__globals__, Path=lambda _: Path(root)):
                self.assertEqual(helper["virtual_output"](), ("Virtual-1", (1920, 1080, 2)))
                (other / "status").write_text("connected")
                self.assertIsNone(helper["virtual_output"]())
                (connector / "status").write_text("disconnected")
                self.assertIsNone(helper["virtual_output"]())

    def test_plasma_preserves_custom_white(self):
        kde = helper["Plasma"]()
        output = {"scale": 2, "hdr": False, "wcg": False, "sdr-brightness": 220}
        kde.output = Mock(return_value=output)
        target = ("Virtual-1", (1920, 1080, 2))
        with patch("subprocess.run") as apply:
            self.assertFalse(kde.reconcile(*target, "2"))
            apply.assert_called_once_with(
                ["kscreen-doctor", "output.Virtual-1.hdr.enable", "output.Virtual-1.wcg.enable"],
                check=True, timeout=4)
            self.assertIsNone(kde.white(target[0]))
            output.update(hdr=True, wcg=True)
            for request in ("2", "0", None):
                self.assertTrue(kde.reconcile(*target, request))
                self.assertEqual(kde.white(target[0]), 220)
            apply.assert_called_once()
            kde.output.return_value = {"scale": 2}
            self.assertTrue(kde.reconcile(*target, "2"))

    def test_mutter_resize_keeps_manual_hdr(self):
        gnome = object.__new__(helper["Gnome"])
        gnome.dbus = Mock()
        gnome.dbus.Dictionary.side_effect = lambda data, signature: data
        gnome.dbus.Array.side_effect = lambda data, signature: data
        gnome.dbus.UInt32.side_effect = int
        gnome.iface = Mock()
        props = {"color-mode": 1, "supported-color-modes": [0, 1]}
        modes = [("1080p", 1920, 1080, 60, 1, [1, 2], {"is-current": True})]
        monitor = (("Virtual-1",), modes, props)
        logical = (0, 0, 1, 0, True, [("Virtual-1",)])
        gnome.iface.GetCurrentState.return_value = (7, [monitor], [logical], {})
        for request, expected in [(None, 1), ("0", 1), ("1", 0), ("2", 1)]:
            self.assertFalse(gnome.reconcile("Virtual-1", (1920, 1080, 2), request))
            args = gnome.iface.ApplyMonitorsConfig.call_args.args
            self.assertEqual(args[:2], (7, 1))
            self.assertEqual(args[2][0][2], 2)
            self.assertEqual(args[2][0][5][0][2], {"color-mode": expected})

    def test_port_coalesces_requests_even_when_white_probe_fails(self):
        run = helper["run"]
        desktop, monitor = Mock(), Mock()
        desktop.return_value.white.side_effect = FileNotFoundError()
        monitor.poll.side_effect = [None, None, 0]
        with (patch.dict(run.__globals__, virtual_output=lambda: ("Virtual-1", (1920, 1080, 1))),
              patch("os.open", return_value=42),
              patch("os.read", return_value=b"012"),
              patch("os.write", return_value=2) as send,
              patch("select.select", side_effect=[([42], [], []), ([], [], [])])):
            run(desktop, monitor)
            self.assertEqual(desktop.return_value.reconcile.call_args.args[-1], "2")
            self.assertEqual([c.args for c in send.call_args_list], [(42, b"0\n")] * 2)

    def test_hotplug_drops_the_previous_outputs_white(self):
        run = helper["run"]
        desktop, monitor = Mock(), Mock()
        desktop.return_value.white.return_value = 203
        monitor.poll.side_effect = [None] * 5 + [0]
        first = ("Virtual-1", (1920, 1080, 1))
        second = ("Virtual-2", first[1])
        outputs = Mock(side_effect=[first, first, None, second])
        events = [([42], [], []), ([], [], []), ([monitor.stdout], [], []),
                  ([monitor.stdout], [], []), ([], [], [])]
        times = iter(range(0, 200, 4))
        with (patch.dict(run.__globals__, virtual_output=outputs),
              patch("time.monotonic", side_effect=lambda: next(times)),
              patch("os.open", return_value=42),
              patch("os.read", return_value=b"2"),
              patch("os.write", side_effect=lambda fd, data: len(data)) as send,
              patch("select.select", side_effect=events)):
            run(desktop, monitor)
        self.assertEqual([c.args[1] for c in send.call_args_list],
                         [b"0\n", b"0\n", b"203\n", b"0\n", b"0\n"])

    def test_reopening_the_port_requires_a_fresh_measurement(self):
        run = helper["run"]
        desktop, monitor = Mock(), Mock()
        desktop.return_value.white.side_effect = [203, 203, None]
        monitor.poll.side_effect = [None] * 5 + [0]
        events = [([42], [], []), ([], [], []), ([42], [], []),
                  ([43], [], []), ([], [], [])]
        times = iter(range(0, 200, 4))
        with (patch.dict(run.__globals__, virtual_output=lambda: ("Virtual-1", (1920, 1080, 1))),
              patch("time.monotonic", side_effect=lambda: next(times)),
              patch("os.open", side_effect=[42, 43]),
              patch("os.close") as close,
              patch("os.read", side_effect=[b"2", b"", b"2"]),
              patch("os.write", side_effect=lambda fd, data: len(data)) as send,
              patch("select.select", side_effect=events)):
            run(desktop, monitor)
        close.assert_called_once_with(42)
        self.assertEqual([c.args for c in send.call_args_list[-3:]],
                         [(42, b"203\n"), (43, b"0\n"), (43, b"0\n")])

    def test_missing_port_still_applies_edid(self):
        run = helper["run"]
        desktop, monitor = Mock(), Mock()
        monitor.poll.side_effect = [None, 0]
        output = ("Virtual-1", (1920, 1080, 2))
        with (patch.dict(run.__globals__, virtual_output=lambda: output),
              patch("os.open", side_effect=FileNotFoundError()),
              patch("select.select", return_value=([], [], []))):
            run(desktop, monitor)
            desktop.return_value.reconcile.assert_called_once_with(*output, None)
            desktop.return_value.white.assert_not_called()


if __name__ == "__main__":
    unittest.main()
