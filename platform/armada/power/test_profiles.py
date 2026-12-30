"""Check the profile contract shared with Armada's configuration reader."""
import runpy
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


profiles = runpy.run_path(str(Path(__file__).with_name("profiles.py")))
for_board = profiles["for_board"]
cpu = runpy.run_path(str(Path(__file__).with_name("cpu.py")))
OFF, AUTO, SUSTAINED = cpu["OFF"], cpu["AUTO"], cpu["SUSTAINED"]


def interpolate(points, temperature):
    for (start, low), (end, high) in zip(points, points[1:]):
        if temperature <= end:
            return low + (temperature - start) * (high - low) / (end - start)
    return points[-1][1]


class ProfileTest(unittest.TestCase):
    def test_policy_shape_and_limits(self):
        for board, policies in (("ayn,odin3", (0, 6)), ("ayaneo,pocketds", (0, 3, 7))):
            sections = for_board(board)
            self.assertEqual(set(sections), {"fan", "profile.eco", "profile.balanced", "profile.performance"})
            previous = None
            for name in ("eco", "balanced", "performance"):
                with self.subTest(board=board, profile=name):
                    values = sections["profile." + name]
                    self.assertTrue(all(isinstance(v, str) for v in values.values()))
                    self.assertEqual(values["cpu_underclock"], "custom")
                    self.assertEqual(values["gpu_min"], "0.0")
                    caps = {k for k in values if k.startswith("cpu_max_")}
                    self.assertEqual(caps, {f"cpu_max_policy{p}" for p in policies})
                    limits = [int(values[k]) for k in sorted(caps)] + [int(values["gpu_max_mhz"])]
                    if previous:
                        self.assertTrue(all(a <= b for a, b in zip(previous, limits)))
                        self.assertLess(previous[-1], limits[-1])
                    previous = limits

    def test_fan_floor_hot_points_and_order_before_and_after_quantization(self):
        for board, floor, joins in (
                ("ayn,odin3", 40, ["80:104", "77:96,80:112", "78:112"]),
                ("ayaneo,pocketds", 32, ["75:80,78:104", "75:80,78:104", "74:80,78:104"])):
            settings = for_board(board)
            self.assertEqual(settings["fan"], {"min_pwm": str(floor)})
            previous = None
            for name, join in zip(("eco", "balanced", "performance"), joins):
                with self.subTest(board=board, profile=name):
                    curve = settings["profile." + name]["fan_curve"]
                    hot = "82:153,86:204,90:255" if name == "performance" else "84:153,90:204,96:255"
                    self.assertTrue(curve.endswith(f",{join},{hot}"), curve)
                    points = [tuple(map(int, pair.split(":"))) for pair in curve.split(",")]
                    self.assertEqual(points[0], (0, floor))
                    for (a, low), (b, high) in zip(points, points[1:]):
                        self.assertLess(a, b)
                        self.assertLessEqual(low, high)
                    # Check every integer degree used by Armada, including all
                    # breakpoints. Rounding to 8 can hide a crossing at 75°C.
                    raw = [interpolate(points, t) for t in range(101)]
                    targets = [max(floor, min(255, round(pwm / 8) * 8)) for pwm in raw]
                    self.assertEqual(targets[36], floor)
                    self.assertEqual(targets, sorted(targets))
                    if previous:
                        old_raw, old_targets = previous
                        for t in range(len(raw)):
                            self.assertLessEqual(old_raw[t], raw[t], f"raw at {t}°C")
                            self.assertLessEqual(old_targets[t], targets[t], f"quantized at {t}°C")
                    previous = raw, targets

    def test_negotiated_endpoint_keeps_board_specific_prefix_and_fallback(self):
        for board in ("ayn,odin3", "ayaneo,pocketds"):
            caps = profiles["fan_capabilities"](board, hot=True)
            stock = for_board(board)
            self.assertTrue(caps["hot"] and caps["linked"])
            self.assertEqual(caps["boost"], caps["stop"])
            for name, curve in caps["defaults"].items():
                self.assertEqual(curve["hot"], 100)
                self.assertEqual(caps["guards"][name][-1][1], 255)
                end = 86 if name == "performance" else 90
                if board == "ayn,odin3":
                    self.assertEqual(curve["points"][-1], [end, 80])
                    self.assertTrue(caps["stop"])
                else:
                    self.assertNotIn("points", curve)
                    self.assertFalse(caps["stop"])
                    prefix = caps["fixed"][name]
                    self.assertEqual(prefix[-1], [end, 204])
                    raw = stock["profile." + name]["fan_curve"]
                    fallback = [list(map(int, pair.split(":"))) for pair in raw.split(",")]
                    self.assertEqual(prefix, fallback[1:-1])
                    self.assertEqual(caps["guards"][name], fallback[-4:])
                    for t in range(end + 1):
                        self.assertEqual(interpolate([[0, 32]] + prefix, t), interpolate(fallback, t))

    def test_fan_tuning_preserves_cpu_and_gpu_ceilings(self):
        for board, expected in (
                ("ayn,odin3", [(1785600, 1958400, 734), (2227200, 2246400, 900),
                               (2400000, 2649600, 967)]),
                ("ayaneo,pocketds", [(1344000, 1785600, 1843200, 615),
                                      (1555200, 1920000, 1977600, 719),
                                      (1555200, 1920000, 2092800, 794)])):
            settings = for_board(board)
            for name, limits in zip(("eco", "balanced", "performance"), expected):
                with self.subTest(board=board, profile=name):
                    section = settings["profile." + name]
                    keys = sorted(key for key in section if key.startswith("cpu_max_policy"))
                    self.assertEqual(tuple(int(section[k]) for k in [*keys, "gpu_max_mhz"]), limits)
                    self.assertEqual(section["cpu_governor"], "schedutil")

    def test_unsupported_board_never_uses_another_boards_limits(self):
        with self.assertRaises(KeyError):
            for_board("unknown")


class AccelerationTest(unittest.TestCase):
    def setUp(self):
        self.gate = cpu["Acceleration"]()
        self.temperatures = Mock(return_value=(53000, 45000))

    def test_burst_requires_demand_and_quiet_after_cooldown(self):
        allow = self.gate.allow
        self.assertFalse(allow(AUTO, 0, 64, self.temperatures))
        self.temperatures.assert_not_called()
        self.assertTrue(allow(AUTO, 1, 65, self.temperatures))
        self.assertTrue(allow(AUTO, 2.9, 35, self.temperatures))
        self.assertFalse(allow(AUTO, 3, 100, self.temperatures))
        self.assertFalse(allow(AUTO, 4, 0, self.temperatures))
        self.assertFalse(allow(AUTO, 5, 90, self.temperatures))
        self.assertFalse(allow(AUTO, 19, None, self.temperatures))
        self.assertFalse(allow(AUTO, 20, 90, self.temperatures))
        self.assertEqual(self.temperatures.call_count, 2)
        self.assertFalse(allow(AUTO, 21, 20, self.temperatures))
        self.assertTrue(allow(AUTO, 22, 90, self.temperatures))
        self.assertFalse(allow(AUTO, 22.5, 34, self.temperatures))

    def test_missing_or_warm_readings_never_start_or_extend_a_burst(self):
        for warm, cutoff in (((60000, 40000), (70000, 40000)),
                             ((42000, 55000), (42000, 60000))):
            gate = cpu["Acceleration"]()
            self.assertFalse(gate.allow(AUTO, 0, 95, lambda: warm))
            self.assertFalse(gate.allow(AUTO, 1, 0, self.temperatures))
            self.assertTrue(gate.allow(AUTO, 2, 95, self.temperatures))
            self.assertFalse(gate.allow(AUTO, 2.5, 95, lambda: cutoff))
        self.assertTrue(self.gate.allow(AUTO, 0, 90, self.temperatures))
        self.temperatures.side_effect = OSError()
        self.assertFalse(self.gate.allow(AUTO, .5, 90, self.temperatures))
        self.assertFalse(self.gate.allow(SUSTAINED, 16, 0, self.temperatures))

    def test_only_real_cool_readings_can_release_thermal_hold_across_modes(self):
        for hot in ((79000, 61000), (56000, 65000)):
            gate = cpu["Acceleration"]()
            self.assertFalse(gate.allow(SUSTAINED, 0, 0, lambda: hot))
            self.assertFalse(gate.allow(SUSTAINED, 8, 0, self.temperatures))
            self.assertFalse(gate.allow(AUTO, 13, 0, self.temperatures))
            self.assertFalse(gate.allow(OFF, 14, 0, self.temperatures))
            self.temperatures.assert_not_called()
            self.assertFalse(gate.allow(SUSTAINED, 15, 0, lambda: (73000, 61000)))
            self.assertTrue(gate.allow(SUSTAINED, 16, 0, lambda: (64000, 54000)))


class CpuTest(unittest.TestCase):
    def device(self, board="ayaneo,pocketds", profile="balanced"):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.limits = profiles["cpu_limits"](board)
        self.name = profile
        self.big = max(self.limits["eco"])
        self.counters = self.root / "stat"
        self.stat(10, 10)
        for p in self.limits[profile]:
            (self.root / f"policy{p}").mkdir()
        self.apply(profile)
        policy = self.root / f"policy{self.big}"
        (policy / "related_cpus").write_text("6 7\n" if self.big == 6 else "7\n")
        (policy / "scaling_available_frequencies").write_text(
            " ".join(str(caps[self.big]) for caps in self.limits.values()))
        for i, name in enumerate(("cpu0-thermal", "cpuss-1-usr", "gpuss-0", "other")):
            zone = self.root / f"thermal_zone{i}"
            zone.mkdir()
            (zone / "type").write_text(name)
            (zone / "temp").write_text("40000" if i < 3 else "90000")
        self.enterContext(patch("time.CLOCK_BOOTTIME", 7, create=True))
        self.clock = self.enterContext(patch("time.clock_gettime", return_value=1, create=True))
        self.read_profile = Mock(side_effect=lambda: self.name)
        return cpu["Cpu"](self.limits, self.read_profile, self.root, self.root, self.counters)

    def apply(self, name):
        self.name = name
        for p, cap in self.limits[name].items():
            (self.root / f"policy{p}" / "scaling_max_freq").write_text(str(cap))

    def stat(self, work, idle):
        self.counters.write_text(f"cpu6 0 0 0 {work + idle} 0 0 0 0 0 0\n"
                                 f"cpu7 {work} 0 0 {idle} 0 0 0 0 0 0\n")

    def delay_writes(self, device, stale_reads):
        path = device.paths[-1]
        delayed = Mock()
        pending = None
        remaining = 0

        def write(data):
            nonlocal pending, remaining
            pending, remaining = data, stale_reads
            return len(data)

        def read():
            nonlocal pending, remaining
            if pending is not None:
                if remaining == 0:
                    path.write_bytes(pending)
                    pending = None
                else:
                    remaining -= 1
            return path.read_bytes()

        delayed.write_bytes.side_effect = write
        delayed.read_bytes.side_effect = read
        device.paths[-1] = delayed
        return delayed

    def test_async_readback_for_mode_changes_disconnect_and_automatic_bursts(self):
        for board in ("ayn,odin3", "ayaneo,pocketds"):
            with self.subTest(board=board):
                device = self.device(board)
                maximum = self.delay_writes(device, 2)
                for mode, target in ((AUTO, device.normal), (OFF, device.low),
                                     (SUSTAINED, device.high), (None, device.normal)):
                    self.assertTrue(device.tick(mode))
                    self.assertEqual(device.limits()[-1], target)
                self.assertTrue(device.tick(AUTO))
                self.stat(35, 11)
                self.assertTrue(device.tick(AUTO))
                self.assertEqual(device.limits()[-1], device.high)
                self.clock.return_value += 2
                self.assertTrue(device.tick(AUTO))
                self.assertEqual(device.limits()[-1], device.normal)
                self.assertEqual(maximum.write_bytes.call_count, 5)
                self.assertIsNone(device.written)

    def test_timeout_never_commits_a_mode_or_clears_previous_ownership(self):
        for mode in (OFF, AUTO, None):
            with self.subTest(mode=mode):
                device = self.device()
                self.assertTrue(device.tick(AUTO if mode == OFF else SUSTAINED))
                owned = device.written
                maximum = self.delay_writes(device, 1000)
                with patch("time.monotonic", side_effect=[1, 1.01, 1.05]), patch(
                        "time.sleep") as sleep, self.assertRaises(cpu["UnconfirmedCpuWrite"]):
                    device.tick(mode)
                self.assertEqual(device.written, owned)
                self.assertEqual(maximum.write_bytes.call_count, 1)
                sleep.assert_called_once()

    def test_read_error_after_return_to_native_preserves_recovery_obligation(self):
        device = self.device()
        self.assertTrue(device.tick(OFF))
        owned = device.written
        before = device.limits()
        with patch.object(device, "limits", side_effect=[before, before, OSError()]):
            with self.assertRaises(cpu["UnconfirmedCpuWrite"]):
                device.tick(None)
        self.assertEqual(device.written, owned)

    def test_post_write_external_limit_is_never_overwritten(self):
        device = self.device()
        self.assertTrue(device.tick(AUTO))
        maximum = self.delay_writes(device, 2)
        before = device.limits()
        with patch.object(device, "limits", side_effect=[before, before, (*before[:-1], 300000)]):
            with patch("time.sleep") as sleep, self.assertRaises(cpu["UnconfirmedCpuWrite"]):
                device.tick(OFF)
        sleep.assert_not_called()
        maximum.write_bytes.assert_called_once()

    def test_each_board_and_preset_preserves_other_clusters_and_sustained_limits(self):
        for board in ("ayn,odin3", "ayaneo,pocketds"):
            for name in ("eco", "balanced", "performance"):
                with self.subTest(board=board, profile=name):
                    device = self.device(board, name)
                    native = device.limits()
                    self.assertTrue(device.tick(AUTO))
                    self.assertEqual(device.limits(), native)
                    self.stat(30, 12)
                    self.assertTrue(device.tick(AUTO))
                    raised = device.normal if name == "eco" else device.high
                    self.assertEqual(device.limits(), (*native[:-1], raised))
                    self.clock.return_value += 2
                    self.stat(60, 12)
                    self.assertTrue(device.tick(AUTO))
                    self.assertEqual(device.limits(), native)
                    self.assertTrue(device.tick(OFF))
                    self.assertEqual(device.limits(), (*native[:-1], device.low))
                    self.assertTrue(device.tick(SUSTAINED))
                    self.assertEqual(device.limits(), (*native[:-1], raised))
                    self.assertTrue(device.tick(None))
                    self.assertEqual(device.limits(), native)

    def test_suspended_mixed_and_foreign_limits_are_untouched_then_resume(self):
        device = self.device()
        device.tick(OFF)
        for values in ((300000, 300000, 300000), (1344000, 1920000, device.low),
                       (1555200, 1920000, 1200000)):
            for path, value in zip(device.paths, values):
                path.write_text(str(value))
            self.assertFalse(device.tick(OFF))
            self.assertTrue(device.tick(None))
            self.assertEqual(device.limits(), values)
        self.apply("performance")
        self.assertTrue(device.tick(OFF))
        self.assertEqual(device.limits()[-1], device.low)
        self.assertTrue(device.tick(None))
        self.assertEqual(device.limits()[-1], device.high)

    def test_no_old_load_after_mode_switch_and_no_raise_after_sensor_failure(self):
        device = self.device()
        device.tick(AUTO)
        device.tick(OFF)
        self.stat(300, 10)
        device.tick(AUTO)
        self.assertEqual(device.limits()[-1], device.normal)
        self.stat(325, 10)
        device.tick(AUTO)
        self.assertEqual(device.limits()[-1], device.high)
        (self.root / "thermal_zone1/temp").unlink()
        device.tick(AUTO)
        self.assertEqual(device.limits()[-1], device.normal)
        with self.assertRaises(OSError):
            cpu["Cpu"](self.limits, self.read_profile, self.root, self.root, self.counters)

    def test_ds_same_limits_after_profile_change_are_disambiguated_on_drop(self):
        device = self.device()
        self.assertTrue(device.tick(SUSTAINED))
        self.read_profile.assert_called_once_with()
        self.read_profile.reset_mock()
        self.apply("performance")
        self.assertTrue(device.tick(AUTO))
        self.read_profile.assert_called_once_with()
        self.assertEqual(device.limits()[-1], device.high)
        self.assertIsNone(device.written)
        self.apply("eco")
        self.assertTrue(device.tick(None))
        self.assertEqual(device.limits()[-1], device.low)

    def test_command_queued_during_ds_profile_check_does_not_reuse_old_profile(self):
        device = self.device(profile="performance")
        self.assertTrue(device.tick(SUSTAINED))
        self.apply("balanced")
        self.assertTrue(device.tick(SUSTAINED))
        self.clock.return_value += .005
        self.apply("performance")
        self.assertTrue(device.tick(AUTO))
        self.assertEqual(self.read_profile.call_count, 2)
        self.assertEqual(device.limits()[-1], device.high)

    def test_ds_external_big_clamp_is_not_a_switch_to_balanced(self):
        device = self.device(profile="performance")
        self.assertTrue(device.tick(SUSTAINED))
        self.read_profile.assert_not_called()
        self.assertIsNone(device.written)
        device.temperatures = Mock(return_value=(58000, 48000))
        device.paths[-1].write_text("1977600")
        for n in range(80):
            self.clock.return_value = 1 + n / 4
            self.assertFalse(device.tick(SUSTAINED))
            self.assertEqual(device.limits()[-1], 1977600)
        self.read_profile.assert_called_once_with()
        self.apply("performance")
        self.assertTrue(device.tick(SUSTAINED))
        self.apply("balanced")
        self.assertTrue(device.tick(SUSTAINED))
        self.assertEqual(device.limits()[-1], device.high)
        self.assertEqual(self.read_profile.call_count, 2)

    def test_lost_raise_is_not_reasserted_against_a_known_lower_limit(self):
        device = self.device()
        self.assertTrue(device.tick(SUSTAINED))
        self.apply("balanced")
        for now in (1.25, 1.5, 10):
            self.clock.return_value = now
            self.assertTrue(device.tick(SUSTAINED))
            self.assertEqual(device.limits()[-1], device.normal)
        self.clock.return_value = 16
        self.assertTrue(device.tick(SUSTAINED))
        self.assertEqual(device.limits()[-1], device.high)


if __name__ == "__main__":
    unittest.main()
