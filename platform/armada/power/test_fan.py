"""No host PWM, system service or administrator installation is touched."""
from copy import deepcopy
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import shlex
import socket
import sys
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import fan_adapter as adapter
import fan_hardware as hw
from fan_policy import Invalid, Policy, floor_at, target, validate


def load(name):
    loader = SourceFileLoader(name, str(HERE / name))
    module = module_from_spec(spec_from_loader(name, loader))
    loader.exec_module(module)
    return module


lease = load("lease")
service = load("fan-service")


def applied(stop=False):
    policy = Policy("balanced")
    policy.caps["boost"] = True
    profiles = deepcopy(policy.caps["defaults"])
    for curve in profiles.values():
        curve["stop"] = stop
    policy.command(dict(op="apply", rev=1, profiles=profiles), 0)
    return policy


def preview(p, now, step=17, profile="balanced"):
    return dict(op="preview", at_ms=now, step=step, epoch=p.epoch, profile=profile,
                rev=p.accepted, curve=deepcopy(p.profiles[profile]))


def step(p, now, current, temp=36, peak=None, regular=True, online=False, charge=0):
    p.expire(now)
    p.pwm, boost = p.plan(now, regular, current, (temp, peak or temp or 0), online, charge, .5)
    if not current and p.pwm:
        p.motion.start(now, boost)
    return p.pwm


class HotPointTest(unittest.TestCase):
    boards = ("ayn,odin3", "ayaneo,pocketds")

    def active(self, board, name="balanced", hot=100):
        p = Policy(name, board=board, ramp=(36, 6) if board == self.boards[1] else None)
        p.enable_hot()
        profiles = deepcopy(p.caps["defaults"])
        profiles[name]["hot"] = hot
        p.command(dict(op="apply", rev=1, profiles=profiles), 0)
        return p

    def test_real_peak_and_filtered_threshold_override_ramp_on_all_profiles(self):
        for board in self.boards:
            for name in ("eco", "balanced", "performance"):
                for percent, pwm in ((80, 204), (87, 222), (100, 255)):
                    for temp in (94.9, 95, 95.1):
                        with self.subTest(board=board, name=name, percent=percent, temperature=temp):
                            p = self.active(board, name, percent)
                            floor = p.caps["min_pwm"]
                            # Mean remains low and no normal ramp tick is due.
                            step(p, 0, floor, 50)
                            output = step(p, 1, p.pwm, 50, temp, regular=False)
                            if temp < 95:
                                self.assertLess(output, 100)
                            else:
                                self.assertEqual(output, pwm)
                                self.assertEqual(p.reason, "hot")
                            p = self.active(board, name, percent)
                            p.filtered = temp
                            output = step(p, 1, floor, 50, 50, regular=False)
                            if temp < 95:
                                self.assertLess(output, 100)
                            else:
                                self.assertEqual((p.target, output), (pwm, pwm))
                                self.assertEqual(step(p, 3001, pwm, 100), pwm)

    def test_filtered_readout_stays_below_threshold_until_protection_applies(self):
        for board in self.boards:
            p = self.active(board)
            p.filtered = 94.9999
            step(p, 1, 40, 92, 94, regular=False)
            self.assertEqual(p.status()["temp_mc"], 94999)
            self.assertNotEqual(p.reason, "hot")
            p.filtered = 95
            self.assertEqual(step(p, 2, p.pwm, 90, 90, regular=False), 255)
            self.assertEqual((p.status()["temp_mc"], p.reason), (95000, "hot"))

    def test_static_prefix_and_odin_points_cannot_be_forged(self):
        for board in self.boards:
            p = self.active(board)
            for bad in (-1, 79, 101, True, 90.5, None):
                curve = dict(p.profiles["balanced"], hot=bad)
                with self.assertRaises(Invalid):
                    validate(p.caps, "balanced", curve)
            invalid = deepcopy(p.profiles["eco"])
            del invalid["hot"]
            with self.assertRaises(Invalid):
                validate(p.caps, "eco", invalid)
        for change in (dict(points=[]), dict(stop=True), dict(up=2), dict(h=1),
                       dict(boost=dict(enabled=True, strength=50))):
            curve = dict(p.profiles["balanced"], **change)
            with self.assertRaises(Invalid):
                validate(p.caps, "balanced", curve)
        self.assertEqual(step(p, 0, 0, 35), 32)
        self.assertEqual(p.motion.until, 0)
        p = self.active(self.boards[0], hot=80)
        for point in ([95, 80], [94, 81], [100, 100]):
            curve = deepcopy(p.profiles["balanced"])
            curve["points"][3] = point
            with self.assertRaises(Invalid):
                validate(p.caps, "balanced", curve)

    def test_hot_floor_survives_preview_expiry_switch_and_fault(self):
        for board in self.boards:
            for profile in ("balanced", "eco"):
                p = self.active(board, hot=90)
                step(p, 0, 40, 50)
                draft = preview(p, 1, 1, profile)
                draft["curve"]["hot"] = 80
                p.command(draft, 1)
                self.assertEqual(step(p, 1, p.pwm, 50, 95, regular=False), 230)
                self.assertEqual(step(p, 1801, p.pwm, 50, 95, regular=False), 230)
                self.assertIsNone(p.preview)
                p.switch("performance")
                self.assertEqual(step(p, 1900, p.pwm, 50, 95, regular=False), 255)
                p = self.active(board, hot=80)
                step(p, 0, 40, 50)
                p.command(preview(p, 10, 16), 10)
                step(p, 10, 40, 50)
                self.assertEqual(p.target, 204)
                p.command(dict(op="cancel"), 11)
                self.assertEqual(step(p, 12, 40, 50, 95, online=True, charge=245), 245)
                self.assertEqual(p.reason, "charging")
                self.assertEqual(step(p, 14, 40, None, 96), 255)
                self.assertEqual(p.reason, "sensor")
                p = self.active(board)
                self.assertEqual(step(p, 1, 40, 50, 95, online=None), 255)
                self.assertEqual(p.reason, "power")

    def test_low_simulation_cannot_skip_real_ramp_tick_or_cancelled_return(self):
        for board in self.boards:
            for profile in ("eco", "balanced"):
                for mode in ("active", "cancel", "expired"):
                    with self.subTest(board=board, profile=profile, mode=mode):
                        real, audition = self.active(board), self.active(board)
                        for p in (real, audition):
                            step(p, 0, 64, 70)
                        audition.command(preview(audition, 2999, 1, profile), 2999)
                        step(audition, 2999, audition.pwm, 94, regular=False)
                        if mode == "cancel":
                            audition.command(dict(op="cancel"), 3000)
                        now = 4799 if mode == "expired" else 3000
                        expected = step(real, now, real.pwm, 94)
                        self.assertEqual(expected, 116 if board == self.boards[0] else 100)
                        self.assertGreaterEqual(step(audition, now, audition.pwm, 94), expected)
                        self.assertEqual(audition.normal, real.normal)
                        if mode != "active":
                            self.assertIsNone(audition.preview)
                            self.assertIsNone(audition.next_step)

    def test_low_simulation_never_drains_real_history_after_a_peak(self):
        for board in self.boards:
            for profile in ("eco", "balanced"):
                with self.subTest(board=board, profile=profile):
                    p = self.active(board)
                    self.assertEqual(step(p, 0, 64, 55, 95), 255)
                    p.command(preview(p, 1, 1, profile), 1)
                    for now in (1, 301, 601, 901, 1201, 1801):
                        self.assertEqual(step(p, now, p.pwm, 55, 94.9, regular=False), 255)
                        self.assertIsNone(p.next_step)
                    self.assertIsNone(p.preview)
                    self.assertEqual(step(p, 3000, p.pwm, 55, 94.9), 249)

    def test_real_current_profile_edit_can_lower_demand_until_cancelled(self):
        p = self.active(self.boards[0])
        self.assertEqual(step(p, 0, 64, 65), 64)
        q = preview(p, 1, 1)
        q["curve"]["points"][1][1] = 16
        p.command(q, 1)
        self.assertEqual(step(p, 1, 64, 65, regular=False), 40)
        self.assertEqual((p.normal, p.target), (64, 0))
        p.command(dict(op="cancel"), 2)
        self.assertEqual(step(p, 2, 40, 65, regular=False), 64)
        self.assertIsNone(p.next_step)

    def test_real_start_uses_current_profile_boost_and_simulated_start_uses_draft(self):
        for actual in (True, False):
            with self.subTest(actual=actual):
                p = self.active(self.boards[0])
                p.profiles["balanced"]["boost"] = dict(enabled=True, strength=100, duration_ms=3000)
                self.assertEqual(step(p, 0, 0, 30), 0)
                q = preview(p, 2800, 1, "eco")
                q["curve"]["boost"] = dict(enabled=False, strength=65)
                p.command(q, 2800)
                self.assertEqual(step(p, 2800, 0, 30, regular=False), 0)
                if not actual:
                    q.update(at_ms=3000, step=7)
                    p.command(q, 3000)
                temp = 50 if actual else 30
                pwm, boost = p.plan(3000, True, 0, (temp, temp), False, 0, .5)
                self.assertEqual((pwm, boost), (255, (255, 3000)) if actual else (48, (0, 1000)))

    def test_switch_preserves_live_filtered_temperature_until_a_real_tick(self):
        for board in self.boards:
            with self.subTest(board=board):
                p = self.active(board, hot=80)
                self.assertEqual(step(p, 0, 40, 97, 97), 204)
                p.switch("performance")
                self.assertEqual(step(p, 1000, p.pwm, 94, 94, regular=False), 255)
                self.assertEqual(p.filtered, 97)
                self.assertEqual(step(p, 3000, p.pwm, 94, 94), 255)
                self.assertEqual(p.filtered, 95.5)
                p.reset(p.profile, "sleep")
                self.assertIsNone(p.filtered)

    def test_higher_draft_never_seeds_the_normal_ramp(self):
        for board in self.boards:
            p = self.active(board, hot=80)
            step(p, 0, 40, 50)
            draft = preview(p, 1, 1)
            draft["curve"]["hot"] = 100
            p.command(draft, 1)
            self.assertEqual(step(p, 1, p.pwm, 50, 95, regular=False), 255)
            self.assertEqual(p.normal, 204)
            p.command(dict(op="cancel"), 2)
            for now in (301, 601, 901):
                step(p, now, p.pwm, 50, 95, regular=False)
            self.assertEqual(p.pwm, 204)

    def test_legacy_guards_still_protect_faults_but_not_negotiated_normal_output(self):
        for board in self.boards:
            p = self.active(board, "performance", 80)
            self.assertLess(step(p, 0, 40, 50, 94.9), 100)
            self.assertEqual(step(p, 1, 40, None, 90), 255)
            p = self.active(board, "performance", 80)
            for t in range(86, 101):
                self.assertEqual(target(p.caps, "performance", p.profiles["performance"], t, False), 204)
            p = self.active(board, "performance")
            values = [target(p.caps, "performance", p.profiles["performance"], t, False)
                      for t in range(86, 101)]
            self.assertEqual(values, sorted(values))
            self.assertLess(values[4], 255)
            self.assertEqual(values[-1], 255)

class PolicyTest(unittest.TestCase):
    def test_only_the_highest_floor_that_raises_the_target_is_reported(self):
        for requested, mean, peak, charging, boost, expected in (
                (100, 36, 36, 51, 0, (255, "normal")),
                (100, 77, 96, 188, 100, (255, "normal")),
                (0, 77, 77, 188, 0, (188, "charging")),
                (0, 36, 77, 188, 0, (188, "charging")),
                (0, 36, 90, 188, 0, (204, "hot")),
                (0, 36, 90, 188, 100, (255, "boost")),
                (0, 36, 77, 188, 50, (188, "charging")),
                (0, 36, 36, 32, 0, (40, "minimum")),
                (0, 36, 36, 0, 0, (40, "minimum"))):
            with self.subTest(requested=requested, mean=mean, peak=peak,
                              charging=charging, boost=boost):
                p = applied()
                p.caps["linked"] = True
                c = p.profiles["balanced"]
                c["points"] = [[x, requested] for x in (20, 40, 60, 100)]
                c["boost"] = dict(enabled=bool(boost), strength=boost or 50)
                for now in (0, 100):
                    output = step(p, now, p.pwm or 0, mean, peak, regular=False,
                                  online=True, charge=charging)
                    self.assertEqual((output, p.reason), expected)

    def test_preview_distinguishes_real_demand_hotspot_and_charging_from_high_request(self):
        p = applied()
        p.caps["linked"] = True
        step(p, 0, 40, 60)
        for now, tick, peak, charge, expected in (
                (100, 17, 90, 188, "preview"),
                (200, 1, 60, 51, "demand"),
                (300, 1, 77, 188, "charging"),
                (400, 1, 90, 188, "hot")):
            p.command(preview(p, now, tick), now)
            step(p, now, p.pwm, 60, peak, regular=False, online=True, charge=charge)
            self.assertEqual(p.reason, expected)
            self.assertGreaterEqual(p.pwm, charge)

    def test_linked_requests_do_not_replace_the_nonzero_floor_or_hot_guards(self):
        p = applied()
        p.caps["linked"] = True
        for name in p.profiles:
            for points in ([[20, 0], [21, 0], [22, 0], [23, 0]],
                           [[97, 0], [98, 0], [99, 0], [100, 0]]):
                curve = dict(p.profiles[name], points=points)
                validate(p.caps, name, curve)
                for t in range(20, 101):
                    for off in (True, False):
                        value = target(p.caps, name, curve, t, off)
                        self.assertGreaterEqual(value, 40)
                        self.assertGreaterEqual(value, floor_at(p.caps["guards"][name], t))
                self.assertEqual(target(p.caps, name, curve, 100, True), 255)
            for points in ([[19, 0], [21, 1], [22, 1], [23, 2]],
                           [[20, 1], [21, 2], [22, 1], [23, 2]],
                           [[20, 0], [21, 1], [21, 1], [23, 2]],
                           [[20, 0], [21, 1], [22, 1], [101, 2]]):
                with self.assertRaises(Invalid):
                    validate(p.caps, name, dict(curve, points=points))
            with self.assertRaises(Invalid):
                validate(p.caps, name, dict(curve, stop=True))
            curve.update(stop=True, points=[[48, 0], [49, 0], [99, 0], [100, 0]])
            validate(p.caps, name, curve)
            self.assertEqual(target(p.caps, name, curve, 50, True), 0)
            self.assertEqual(target(p.caps, name, curve, 51, True), 40)
            with self.assertRaises(Invalid):
                validate(p.caps, name, dict(curve, h=4))

    def test_linked_low_request_reports_limiter_and_protects_live_heat(self):
        p = applied()
        p.caps["linked"] = True
        profiles = deepcopy(p.profiles)
        profiles["balanced"]["points"] = [[20, 0], [21, 0], [22, 0], [100, 0]]
        p.command(dict(op="apply", rev=2, profiles=profiles), 0)
        self.assertEqual(step(p, 0, 40), 40)
        self.assertEqual(p.reason, "minimum")
        p.command(preview(p, 100, step=1), 100)
        self.assertEqual(step(p, 100, 40, regular=False), 40)
        self.assertEqual(p.reason, "minimum")
        self.assertEqual(step(p, 200, 40, 35, 100, regular=False), 255)
        self.assertEqual(p.reason, "hot")
        self.assertGreaterEqual(step(p, 300, 255, 35, 35, online=True, charge=188), 188)
        self.assertEqual(p.reason, "charging")

    def test_short_preview_expires_without_advancing_normal_clock_or_restarting(self):
        p = applied(True)
        self.assertEqual(step(p, 0, 40), 0)
        draft = preview(p, 100, step=7, profile="eco")
        draft["curve"]["boost"] = dict(enabled=True, strength=100, duration_ms=200)
        p.command(draft, 100)
        self.assertEqual(step(p, 100, 0, regular=False), 255)
        self.assertEqual(p.motion.until, 300)
        for now in (150, 250, 299):
            self.assertEqual(step(p, now, p.pwm, regular=False), 255)
        self.assertEqual(step(p, 300, p.pwm, regular=False), p.target)
        self.assertEqual((p.motion.until, p.last_tick), (0, 0))
        self.assertEqual(step(p, 700, p.pwm, regular=False), p.target)
        self.assertEqual(p.motion.until, 0)

    def test_late_deadline_and_switched_profile_use_original_confirmed_duration(self):
        for ms in (200, 300, 1000, 1700, 3000):
            p = applied()
            c = p.profiles["balanced"]
            c["boost"] = dict(enabled=True, strength=100, duration_ms=ms)
            self.assertEqual(step(p, 100, 0), 255)
            p.switch("eco")
            self.assertEqual(step(p, 99 + ms, p.pwm, regular=False), 255)
            self.assertEqual(step(p, 190 + ms, p.pwm, regular=False), 40)
            self.assertEqual((p.motion.until, p.last_tick), (0, 100))

    def test_boost_is_only_a_starting_floor_never_a_ceiling_or_a_normal_step(self):
        for enabled, strength, floor in ((False, 100, 0), (True, 20, 51),
                                         (True, 50, 128), (True, 75, 191), (True, 100, 255)):
            with self.subTest(enabled=enabled, strength=strength):
                p = applied(True)
                curve = p.profiles["balanced"]
                curve["boost"] = dict(enabled=enabled, strength=strength)
                self.assertEqual(step(p, 0, 40, 35), 0)
                self.assertEqual(step(p, 100, 0, 45, regular=False), 0)
                self.assertEqual(step(p, 200, 0, 46, regular=False), max(40, floor))
                self.assertEqual(p.motion.floor(1199), floor)
                self.assertEqual(p.normal, 40)
                curve["boost"] = dict(enabled=True, strength=100)
                self.assertEqual(step(p, 300, p.pwm, 45, regular=False), max(40, floor))
                self.assertEqual(p.motion.floor(1200), 0)
                self.assertEqual(step(p, 1200, p.pwm, 45, regular=False), 40)
                self.assertEqual(step(p, 3300, p.pwm, 34, regular=False), 0)
                self.assertEqual(step(p, 3400, 0, 46, regular=False), 255)
                self.assertEqual(step(p, 3500, p.pwm, None), 255)
                self.assertEqual(p.motion.until, 4400)

        for enabled in (False, True):
            p = applied()
            c = p.profiles["balanced"]
            c["boost"] = dict(enabled=enabled, strength=20)
            c["points"] = [[30, 80], [45, 80], [60, 80], [90, 100]]
            self.assertEqual(step(p, 0, 0), 208)
            self.assertEqual(step(p, 100, p.pwm, 36, 100), 255)

    def test_preview_start_uses_draft_then_returns_to_real_output(self):
        p = applied(True)
        self.assertEqual(step(p, 0, 40), 0)
        q = preview(p, 100, step=7, profile="eco")
        q["curve"]["boost"] = dict(enabled=True, strength=75)
        p.command(q, 100)
        self.assertEqual(step(p, 100, 0, regular=False), 191)
        p.command({"op": "cancel"}, 150)
        self.assertEqual(step(p, 150, p.pwm, regular=False), 191)
        self.assertEqual(step(p, 3100, p.pwm, regular=False), 0)
        q = preview(p, 3200)
        q["curve"]["boost"] = dict(enabled=True, strength=20)
        p.command(q, 3200)
        self.assertEqual(step(p, 3200, 0, regular=False), 255)
        self.assertEqual(p.motion.floor(3210), 51)
        self.assertEqual(step(p, 6200, p.pwm, regular=False), 0)
        self.assertIsNone(p.preview)

    def test_apply_after_cold_preview_starts_at_new_curve_even_with_live_shadow(self):
        p = applied()
        self.assertEqual(step(p, 0, 40), 40)
        q = preview(p, 100, step=1)
        q["curve"]["stop"] = True
        p.command(q, 100)
        self.assertEqual(step(p, 100, 40, regular=False), 0)
        self.assertEqual(p.normal, 40)
        profiles = deepcopy(p.profiles)
        profiles["balanced"].update(points=[[30, 80], [45, 80], [60, 80], [90, 100]],
                                    boost=dict(enabled=True, strength=20))
        p.command(dict(op="apply", rev=2, profiles=profiles), 200)
        self.assertEqual(step(p, 200, 0, regular=False), 208)
        self.assertEqual(step(p, 3200, p.pwm, regular=False), 208)

    def test_defaults_quantization_order_hot_floor_and_tail(self):
        for stop in (False, True):
            p = applied(stop)
            for t in range(0, 151):
                values = []
                for name, curve in p.profiles.items():
                    v = target(p.caps, name, curve, t, False)
                    self.assertGreaterEqual(v, floor_at(p.caps["guards"][name], t))
                    self.assertTrue((not v and stop) or 40 <= v <= 255)
                    values.append(v)
                self.assertEqual(values, sorted(values), (t, values))
            for name, guards in p.caps["guards"].items():
                for t, pwm in guards:
                    self.assertEqual(floor_at(guards, t), pwm)
                minimum = deepcopy(p.profiles[name])
                minimum["points"] = [[31, 16], [34, 16], [37, 16], [40, 16]]
                validate(p.caps, name, minimum)
                for t in range(20, 101):
                    self.assertGreaterEqual(target(p.caps, name, minimum, t, False),
                                            floor_at(guards, t))

    def test_start_hold_survives_cancel_apply_switch_and_rapid_preview(self):
        p = applied(True)
        p.profiles["balanced"]["boost"] = dict(enabled=True, strength=50, duration_ms=3000)
        self.assertEqual(step(p, 0, 40, 35), 0)
        p.command(preview(p, 100, 7), 100)
        self.assertEqual(step(p, 100, 0, 35, regular=False), 128)
        p.command(dict(op="cancel"), 200)
        self.assertEqual(step(p, 200, p.pwm, 35, regular=False), 128)
        p.switch("eco")
        p.command(dict(op="apply", rev=2, profiles=p.profiles), 210)
        for t in (220, 300, 399, 400):
            p.command(preview(p, t), t)
            self.assertEqual(step(p, t, p.pwm, 35, regular=False), 128 if t < 400 else 152)
        p.switch("performance")
        self.assertEqual(step(p, 410, p.pwm, 35, regular=False), 152)
        self.assertEqual(step(p, 700, p.pwm, 35, regular=False), 128)
        self.assertEqual(step(p, 3099, p.pwm, 35, regular=False), 128)
        self.assertEqual(step(p, 3100, p.pwm, 35, regular=False), 0)

    def test_start_hold_protects_hot_and_fault_starts_without_limiting_heat(self):
        for mean in (35, None):
            p = applied(True)
            p.profiles["balanced"]["boost"] = dict(enabled=True, strength=50, duration_ms=3000)
            self.assertEqual(step(p, 0, 40, 35), 0)
            self.assertEqual(step(p, 100, 0, mean, 90), 204)
            step(p, 150, p.pwm, 35, regular=False)
            p.command(preview(p, 200, 1), 200)
            self.assertGreaterEqual(step(p, 200, p.pwm, 35, regular=False), 128)
            self.assertEqual(step(p, 250, p.pwm, 35, 99, regular=False), 255)
            self.assertEqual(step(p, 300, p.pwm, None, 35), 255)
            self.assertGreaterEqual(step(p, 3099, p.pwm, 35), 128)
            self.assertEqual(step(p, 3100, p.pwm, 35), 0)

    def test_hysteresis_and_reliable_first_step(self):
        for name in ("eco", "balanced", "performance"):
            for h in (0, 1, 3, 5):
                p = applied(True)
                curve = p.profiles[name]
                curve["h"] = h
                threshold = curve["points"][0][0]
                for t in range(threshold - 2, threshold + 7):
                    for off in (True, False):
                        self.assertEqual(target(p.caps, name, curve, t, off) == 0,
                                         t < threshold + (h if off else 0))
        p = applied(True)
        self.assertEqual(step(p, 0, 40), 0)
        self.assertEqual(step(p, 3000, 0, 56), 128)
        self.assertEqual(step(p, 3250, 128, 55, regular=False), 128)
        p = applied(True)
        self.assertEqual(step(p, 0, 40), 0)
        p.profiles["balanced"]["stop"] = False
        self.assertEqual(step(p, 50, 0, regular=False), 128)

    def test_clocks_smoothing_faults_and_protections(self):
        p = applied(True)
        self.assertEqual(step(p, 0, 40, 33, 90), 204)
        self.assertEqual(step(p, 3000, 204, 33, 99), 255)
        self.assertEqual(step(p, 6000, 255, None, 78), 255)
        self.assertIsNone(p.filtered)
        self.assertEqual(step(p, 9000, 40, None, 98), 255)
        self.assertEqual(step(p, 12000, 40, None, 60, online=None, charge=177), 177)
        self.assertEqual(step(p, 15000, 40, online=None), 128)
        self.assertEqual(p.reason, "power")
        self.assertEqual(step(p, 18000, 40, online=True, charge=88), 88)
        self.assertEqual(step(p, 21000, 88, online=False, charge=88), 0)
        self.assertEqual(step(p, 24000, 0, 100, 100), 255)
        self.assertEqual(p.filtered, 68)
        self.assertEqual(step(p, 27000, 255, None, 85), 255)
        self.assertIsNone(p.filtered)

    def test_ramp_rates_do_not_compound_on_extra_calls_or_delayed_ticks(self):
        for level, up, down in ((0, 18, 3), (1, 36, 6), (2, 60, 12)):
            p = applied()
            curve = p.profiles["balanced"]
            curve.update(up=level, down=level)
            curve["points"] = [[30, 100], [40, 100], [50, 100], [60, 100]]
            self.assertEqual(step(p, 0, 40), 40 + up)
            for t in range(1, 3000, 100):
                self.assertEqual(step(p, t, 40 + up, 55, regular=False), 40 + up)
            self.assertEqual(p.filtered, 36)
            self.assertEqual(step(p, 9000, 40 + up), 40 + 2 * up)
            curve["points"] = [[30, 16], [40, 16], [50, 16], [60, 16]]
            self.assertEqual(step(p, 12000, 40 + 2 * up), 40 + 2 * up - down)

    def test_preview_independent_history_floor_fast_return_and_expiry(self):
        p = applied()
        current = step(p, 0, 40)
        p.command(preview(p, 100, profile="performance"), 100)
        current = step(p, 100, current, regular=False)
        self.assertEqual((current, p.target, p.normal, p.profile), (64, 255, 40, "balanced"))
        for t in range(200, 3000, 100):
            p.command(preview(p, t, profile="performance"), t)
            current = step(p, t, current, regular=False)
        self.assertEqual(current, 255)
        self.assertIsNone(p.next_step)
        self.assertEqual(p.normal, 40)
        p.command({"op": "cancel"}, 3000)
        for t in range(3000, 6200, 300):
            current = step(p, t, current, regular=False)
        self.assertEqual(current, 40)
        self.assertIsNone(p.next_step)
        p.command(preview(p, 6500, 1, "eco"), 6500)
        current = step(p, 6500, 40, 100, 100, regular=False)
        self.assertEqual((current, p.reason), (255, "hot"))
        self.assertTrue(p.expire(8300))
        self.assertIsNone(p.preview)

    def test_switch_keeps_shadow_and_never_replays_high_preview(self):
        p = applied()
        step(p, 0, 40)
        for t in range(100, 3000, 300):
            p.command(preview(p, t), t)
            step(p, t, p.pwm, regular=False)
        self.assertEqual((p.pwm, p.normal), (255, 40))
        p.switch("eco")
        for t in range(3000, 6500, 300):
            step(p, t, p.pwm, regular=False)
        self.assertEqual((p.normal, p.pwm, p.preview, p.next_step), (40, 40, None, None))

    def test_real_demand_and_renewal_without_user_activity(self):
        p = applied(True)
        current = step(p, 0, 160, 68)
        p.command(preview(p, 100, 1, "eco"), 100)
        self.assertGreaterEqual(step(p, 100, current, 68, regular=False), p.normal - 24)
        self.assertEqual((p.reason, p.target), ("demand", 0))
        epoch = p.epoch
        renew = dict(op="renew", epoch=epoch)
        for now in range(800, 30100, 700):
            self.assertFalse(p.expire(now))
            p.command(renew, now)
        self.assertTrue(p.expire(30100))
        with self.assertRaises(Invalid):
            p.command(renew, 30101)
        request = preview(p, 30300)
        p.command(request, 30300)
        p.command({"op": "cancel"}, 30301)
        with self.assertRaises(Invalid):
            p.command(request, 30302)

    def test_validation_atomic_revision_and_malformed_input(self):
        p = applied()
        for key, value in (("stop", 1), ("stop", None), ("up", 3), ("h", -1), ("h", 3.0),
                           ("boost", True), ("boost", dict(enabled=True, strength=18)),
                           ("boost", dict(enabled=1, strength=50)),
                           ("boost", dict(enabled=True, strength=51)),
                           ("boost", dict(enabled=False, strength=105)),
                           ("boost", dict(enabled=False, strength=50, duration_ms=100)),
                           ("boost", dict(enabled=True, strength=50, duration_ms=201)),
                           ("boost", dict(enabled=True, strength=50, duration_ms=3100)),
                           ("boost", dict(enabled=True, strength=50, duration_ms=500.0)),
                           ("path", "/tmp"), ("points", [[30, 16]] * 4),
                           ("points", [[30, 16], [32, 19], [40, 60], [79, 100]]),
                           ("points", [[30, 16], [40, 19], [50, 60], [90, 70]]),
                           ("points", [[48, 16], [60, 25], [70, 31], [97, 100]])):
            profiles = deepcopy(p.profiles)
            profiles["balanced"][key] = value
            with self.subTest(key=key, value=value), self.assertRaises(Invalid):
                p.command(dict(op="apply", profiles=profiles, rev=2), 1)
            self.assertEqual(p.accepted, 1)
        for data in (b"[]", b'{"op":"hello","v":true}', b'{"v":1,"op":"x","op":"hello"}',
                     b"[" * 1500, b"\xff"):
            with self.assertRaises(Invalid):
                adapter.decode(data)
        same = dict(op="apply", profiles=deepcopy(p.profiles), rev=1)
        self.assertFalse(p.command(same, 2))
        same["profiles"]["eco"]["up"] = 2
        with self.assertRaises(Invalid):
            p.command(same, 3)
        for time_ms in (0, 2101):
            with self.assertRaises(Invalid):
                p.command(preview(p, time_ms), 2100)


class FakePower:
    connection = None
    suspended = False
    smoothed_temp = 0
    profile = "balanced"
    fan_config = dict(charging_pwm=0, smoothing=.5, pwm_quantum=8, max_pwm=255,
                      ramp_up=36, ramp_down=6, min_pwm=40)

    def __init__(self, root):
        self.fan_hwmon = root / "hwmon1"
        self.fan_hwmon.mkdir()
        self.fan_pwm = self.fan_hwmon / "pwm1"
        self.fan_enable = self.fan_hwmon / "pwm1_enable"
        self.fan_enable.write_text("3")
        self.fan_pwm.write_text("40")
        (self.fan_hwmon / "name").write_text("pwmfan")
        self.temp_paths = []
        for name, temp in zip(("cpu0", "cpu1", "gpu0", "mem0"), (32000, 34000, 33000, 35000)):
            zone = root / f"thermal_zone{len(self.temp_paths)}"
            zone.mkdir()
            (root / name).symlink_to(zone)
            (zone / "type").write_text(name)
            (zone / "temp").write_text(str(temp))
            self.temp_paths.append(zone / "temp")
        supply = root / "supply" / "usb"
        supply.mkdir(parents=True)
        (supply / "type").write_text("USB")
        (supply / "online").write_text("0")
        self.last_pwm = 40
        self.perf_tick = Mock()
        self.fan_safe = Mock()
        self.target_pwm = Mock(return_value=51)

    def fan_tick(self):
        self.perf_tick()
        self.last_pwm = 51
        self.fan_pwm.write_text("51")
        return True

    def apply_profile(self):
        pass

    def handle_prepare_for_sleep(self, _conn, _sender, _path, _iface, _signal, params):
        if not params.unpack()[0]:
            self.apply_profile()

    def load_config(self):
        pass


class AdapterFixture(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(lease, "STATE", self.root))
        self.enterContext(patch.object(service, "FUSE", self.root / "fallback"))
        self.recover = self.enterContext(patch.object(adapter.Adapter, "recover_unit",
                                                      side_effect=SystemExit(1)))
        self.enterContext(patch.multiple(hw, PWM_PARENT=self.root, SUPPLIES=self.root / "supply"))
        self.vendor = Mock(ArmadaPower=FakePower, FAN_SAFE_PWM=128)
        self.vendor.write_text.side_effect = lambda path, value: path.write_text(str(value))

    def start(self, board="ayn,odin3"):
        try:
            from gi.repository import GLib
        except ImportError:
            self.skipTest("optional powerd integration requires GLib")
        self.glib = self.vendor.GLib = GLib
        root = self.root

        class TestPower(FakePower):
            def __init__(self):
                super().__init__(root)

        self.vendor.ArmadaPower = TestPower
        self.power = adapter.adapted_class(self.vendor, lease, board)()
        self.control = self.power.adapter
        self.assertIsNotNone(self.control)
        self.addCleanup(self.control.remove, "root")
        self.addCleanup(self.control.revoke)
        # Pin a real local process with pidfd. No real user service or lease.
        self.pid = os.getpid()
        start = Path("/proc/self/stat").read_bytes().rsplit(b") ", 1)[1].split()[19]
        self.owner = [os.getuid(), self.pid, int(start)]
        lease.save_record(dict(owner=self.owner, watch=self.pid, original=[], board=board))
        if os.getuid():
            real = adapter.credentials
            self.enterContext(patch.object(adapter, "credentials",
                                           side_effect=lambda s: (real(s)[0], 0, 0)))
        self.grant = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET))
        self.grant.settimeout(.5)
        self.grant.connect(f"\0wdeck-armada-fan-v1-{self.pid}")
        self.grant.sendall(b"F1")
        self.pump()
        self.assertEqual(self.grant.recv(8), b"F1")
        self.enterContext(patch.object(lease, "is_core", return_value=True))

    def pump(self):
        context = self.glib.MainContext.default()
        for _ in range(20):
            if not context.iteration(False):
                break

    def connect(self, stop=False, boost=True):
        self.sock = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        self.sock.settimeout(.5)
        self.sock.connect(f"\0wdeck-fan-v1-{self.pid}")
        self.pump()
        self.seq, self.token = 0, None
        reply = self.ask("hello", **({"boost": True, "linked": True} if boost else {}))
        self.assertTrue(reply["caps"]["stop"])
        self.assertEqual(reply["caps"].get("boost", False), boost)
        self.assertEqual(reply["caps"].get("linked", False), boost)
        self.token = reply["lease"]
        self.profiles = reply["caps"]["defaults"]
        for curve in self.profiles.values():
            self.assertTrue(curve["stop"])
            curve["stop"] = stop
        return reply["status"]

    def ask(self, op, **fields):
        message = dict(v=1, op=op, **fields)
        if self.token is not None:
            self.seq += 1
            message.update(lease=self.token, seq=self.seq)
        self.sock.sendall(json.dumps(message).encode() + b"\n")
        self.pump()
        return json.loads(self.sock.recv(4096))


class AdapterTest(AdapterFixture):
    def test_installation_probe_neither_grants_nor_writes(self):
        self.start()
        self.grant.close()
        self.pump()
        (self.root / "lease").unlink()
        for invalid in (False, True):
            if invalid:
                self.power.fan_pwm.write_text("41")
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as link:
                link.settimeout(.5)
                link.connect(f"\0wdeck-armada-fan-v1-{self.pid}")
                link.sendall(b"V1")
                self.pump()
                self.assertEqual(link.recv(8), b"" if invalid else b"V1")
                self.assertEqual(set(self.control.handles), {"root"})
                self.assertFalse(self.control.failed)
                self.vendor.write_text.assert_not_called()

    def test_hwmon_and_power_temperature_failures(self):
        power = FakePower(self.root)
        io = hw.Hardware(power, self.vendor)
        self.assertEqual(io.sample(), ((34, 35), False))
        (self.root / "supply/usb/online").write_text("1")
        self.assertIs(io.sample()[1], True)
        (self.root / "supply/usb/online").unlink()
        self.assertIsNone(io.sample()[1])
        with patch.object(hw, "now_ms", side_effect=[0, 501]):
            self.assertIsNone(io.sample()[0][0])
        (self.root / "gpu0/type").write_text("unrelated")
        self.assertIsNone(io.sample()[0][0])
        (self.root / "cpu0/temp").unlink()
        (self.root / "cpu1/temp").write_text("99000")
        self.assertEqual(io.sample()[0], (None, 99))
        io.restore(applied())
        self.assertEqual(io.read(), 255)
        self.vendor.write_text.side_effect = lambda *_: True
        with self.assertRaises(OSError):
            io.commit(40, 34, 0)
        self.assertEqual(power.last_pwm, 255)
        for path, wrong in ((power.fan_enable, "1"), (power.fan_hwmon / "name", "other")):
            original = path.read_text()
            path.write_text(wrong)
            with self.assertRaises(ValueError):
                hw.identity(power)
            path.write_text(original)
        with patch.object(hw, "PWM_PARENT", self.root / "other"):
            with self.assertRaises(ValueError):
                hw.identity(power)

    def test_cold_handover_returns_to_vendor_safe_output(self):
        power = FakePower(self.root)
        power.fan_pwm.write_text("0")
        hw.Hardware(power, self.vendor).restore(applied(True))
        self.assertEqual(power.last_pwm, 128)

    def test_launcher_rejects_mismatch_and_preserves_fan_safe(self):
        with patch.object(service, "trusted"), patch.object(service, "DAEMON", HERE / "lease"):
            with self.assertRaisesRegex(ValueError, "unsupported power"):
                service.configure()
        for args in ([], ["--fan-safe"]):
            with patch.object(sys, "argv", ["test", *args]), patch.object(
                    service, "configure", side_effect=ImportError()) as configure, patch.object(
                    service.os, "execv") as execute:
                service.main()
                execute.assert_called_once_with(service.DAEMON, [str(service.DAEMON), *args])
                self.assertEqual(configure.call_count, int(not args))

    def test_launcher_rejects_partial_publication_before_import(self):
        data = self.root / "data"
        data.mkdir()
        helper = self.root / "helper"
        helper.write_bytes((HERE / "lease").read_bytes())
        for name in ("profiles", "handheld", "cpu", "fan_adapter", "fan_hardware", "fan_policy"):
            path = (HERE.parent if name == "handheld" else HERE) / (name + ".py")
            (data / path.name).write_bytes(path.read_bytes())
        with patch.multiple(service, trusted=Mock(), DATA=data, HELPER=helper):
            self.assertEqual(len(service.sources()), 7)
            for path in (helper, *data.iterdir()):
                original = path.read_bytes()
                path.write_bytes(original + b"\n")
                with self.subTest(name=path.name), self.assertRaisesRegex(ValueError, "incomplete fan"):
                    service.sources()
                path.write_bytes(original)
            # The internal helper imports the current trusted source, never a
            # timestamp-valid cache left over from the previous group.
            with patch.multiple(lease, DATA=data, regular_file=Mock(), trusted_directory=lambda p: p), \
                    patch.dict(sys.modules):
                self.assertEqual(lease.load_data("profiles").fan_capabilities()["min_pwm"], 40)
                self.assertEqual(lease.load_data("cpu").AUTO, b"1")
            vendor = self.root / "powerd"
            vendor.write_bytes(b"class ArmadaPower: pass\n")
            load = service.load

            def isolated(name, path, source):
                module = load(name, path, source)
                if name == "handheld":
                    module.detect = lambda: module.ODIN_3
                return module

            with patch.dict(sys.modules), patch.multiple(
                    service, DAEMON=vendor, DIGEST=service.sha256(vendor.read_bytes()).hexdigest(),
                    load=isolated):
                for module in ("profiles", "handheld", "fan_policy", "fan_adapter", "fan_hardware"):
                    sys.modules.pop(module, None)
                self.assertEqual(service.configure().ArmadaPower.__name__, "ManagedPower")

    def test_latch_precedes_adapter_import_and_persists_only_on_failure(self):
        with patch.object(service, "configure") as configure, patch.object(
                service.os, "execv") as execute, patch.object(sys, "argv", ["test"]):
            daemon = configure.return_value
            daemon.ArmadaPower.failed = False
            service.main()
            self.assertFalse(service.FUSE.exists())
            daemon.ArmadaPower.failed = True
            service.main()
            self.assertTrue(service.FUSE.exists())
            service.main()
            self.assertEqual(configure.call_count, 2)
            self.assertEqual(daemon.main.call_count, 2)
            execute.assert_called_once_with(service.DAEMON, [str(service.DAEMON)])

    def test_dropin_falls_back_in_place_before_and_during_launcher_load(self):
        import hashlib
        unit = (HERE / "50-wdeck-fan.conf").read_text().replace("\\\n", " ")
        args = shlex.split(unit.split("ExecStart=")[-1])
        self.assertEqual(args[:3], ["/usr/bin/python3", "-IB", "-c"])
        code = args[3].replace("\\n", "\n")
        launcher = self.root / "fan-service"
        digest = hashlib.sha256((HERE / "fan-service").read_bytes()).hexdigest()
        self.assertIn(digest, code)
        code = code.replace(str(service.DATA / "fan-service"), str(launcher))
        code = code.replace("/run/wdeck-fan-fallback", str(service.FUSE))
        # Stand in for Armada with a Python interpreter reading stdin. No
        # temporary executable is required on noexec test filesystems.
        code = code.replace(str(service.DAEMON), sys.executable)
        for src, latched, accepted in ((None, False, False),
                                      (b"broken !", False, True),
                                      (b"raise ImportError", False, True),
                                      (b"print('wrong digest')", False, False),
                                      (b"print('latched')", True, True),
                                      (b"import os; print(os.getpid())", False, True)):
            service.FUSE.unlink(missing_ok=True)
            if latched:
                service.FUSE.touch()
            if src is not None:
                launcher.write_bytes(src)
            script = code.replace(digest, hashlib.sha256(src).hexdigest()) if accepted else code
            with subprocess.Popen([*args[:3], script], stdin=subprocess.PIPE, env={},
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
                out, err = child.communicate(b"import os; print(os.getpid())\n", timeout=3)
                self.assertEqual((child.returncode, out.strip()), (0, str(child.pid).encode()), err)
                self.assertEqual(bool(err), latched or not accepted or src.startswith((b"broken", b"raise")))

    def test_mismatching_root_does_not_get_a_fan_grant(self):
        with patch.object(lease.socket, "socket") as sock:
            sock.return_value.getsockopt.return_value = adapter.struct.pack("3i", 34, 0, 0)
            with self.assertRaises(lease.Refused), lease.fan_grant([1000, 10, 20], "ayn,odin3", 88):
                self.fail()
            sock.return_value.sendall.assert_not_called()
            sock.return_value.close.assert_called_once()
            sock.reset_mock()
            with self.assertRaises(lease.Refused), lease.fan_grant([1000, 10, 20], "unknown", 88):
                self.fail()
            sock.assert_not_called()

    def test_restore_requires_positive_controller_receipt(self):
        owner = [1000, 21, 31]
        lease.save_record(dict(owner=owner))
        (self.root / "fan-active").touch()
        with patch.object(lease.time, "monotonic", side_effect=[1, 3]):
            with self.assertRaisesRegex(lease.Refused, "fan restoration unconfirmed"):
                lease.restore(owner)
        self.assertEqual(lease.record()["owner"], owner)
        (self.root / "fan-active").unlink()
        lease.restore(owner)
        self.assertIsNone(lease.record())

    def test_live_event_loop_expiry_disconnect_resume_and_reissue(self):
        self.start()
        self.power.fan_tick()
        self.power.perf_tick.assert_called_once()
        self.assertEqual(self.connect()["reason"], "automatic")
        self.vendor.write_text.assert_not_called()
        first = self.ask("apply", rev=0, profiles=self.profiles)["status"]
        self.assertEqual((first["accepted"], first["applied"]), (0, 0))
        self.assertTrue(self.control.marker.exists())
        self.assertEqual(self.ask("apply", rev=0, profiles=self.profiles)["status"], first)
        q = preview(self.control.policy, hw.now_ms(), profile="eco")
        audition = self.ask(**q)["status"]
        self.assertEqual((audition["preview"], audition["target"]), ("eco", 255))
        self.assertEqual(audition["profile"], "balanced")
        self.assertGreater(audition["pwm"], first["pwm"])
        self.power.perf_tick.assert_called_once()
        self.assertEqual(self.ask(**q)["error"], "stale")
        self.assertTrue(self.ask("renew", epoch=first["epoch"])["ok"])
        self.power.profile = "performance"
        self.power.apply_profile()
        for old in (dict(op="renew", epoch=first["epoch"]), q):
            reply = self.ask(**old)
            self.assertEqual((reply["ok"], reply["lease"], reply["seq"]), (True, self.token, self.seq))
            self.assertEqual(reply["status"]["applied"], 0)
            self.assertGreater(reply["status"]["epoch"], first["epoch"])
            self.assertIsNone(self.control.policy.deadline)
        self.assertIsNone(self.ask("status")["status"]["preview"])
        self.power.suspended = True
        self.power.fan_tick()
        sleep = self.ask("status")["status"]
        self.assertEqual((sleep["reason"], sleep["pwm"], sleep["applied"]), ("sleep", 51, None))
        self.power.suspended = False
        self.power.fan_tick()
        self.assertEqual(self.ask("status")["status"]["applied"], 0)
        self.assertEqual(self.power.perf_tick.call_count, 3)
        self.vendor.sd_notify.assert_called_once_with("WATCHDOG=1")
        old = self.token
        self.sock.close()
        self.pump()
        self.assertFalse(self.control.marker.exists())
        self.assertEqual(self.power.last_pwm, 51)
        self.assertIsNone(self.connect()["accepted"])
        self.assertNotEqual(old, self.token)
        self.assertTrue(self.ask("apply", rev=3, profiles=self.profiles)["ok"])
        self.grant.close()
        self.pump()
        self.assertEqual(set(self.control.handles), {"root"})
        self.assertIsNone(self.control.timer)
        self.assertFalse(self.control.marker.exists())

    def test_legacy_hello_gets_legacy_curves_and_fixed_start(self):
        self.start()
        self.connect(stop=True, boost=False)
        for c in self.profiles.values():
            self.assertEqual(c.keys(), {"points", "stop", "h", "up", "down"})
        self.assertEqual(self.ask("apply", rev=0, profiles=self.profiles)["status"]["pwm"], 0)
        c = self.profiles["balanced"]
        c.update(stop=False, boost=dict(enabled=True, strength=100))
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["error"], "invalid")
        del c["boost"]
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["pwm"], 128)

    def test_partial_capabilities_do_not_negotiate_the_extended_protocol(self):
        self.start()
        self.sock = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        self.sock.settimeout(.5)
        self.sock.connect(f"\0wdeck-fan-v1-{self.pid}")
        self.pump()
        self.token = None
        for fields in (dict(boost=True), dict(linked=True), dict(boost=True, linked=1)):
            self.assertEqual(self.ask("hello", **fields), dict(ok=False, error="invalid"))
        caps = self.ask("hello")["caps"]
        self.assertNotIn("boost", caps)
        self.assertNotIn("linked", caps)

    def test_three_profiles_stop_start_apply_power_and_recovery(self):
        self.start()
        clock = self.enterContext(patch.object(adapter, "now_ms", return_value=100))
        self.enterContext(patch.object(hw, "now_ms", clock))
        self.connect(stop=True)
        self.power.fan_config = dict(self.power.fan_config, charging_pwm=175)
        supply = self.root / "supply/usb/online"
        for name, strength, ms in (("eco", 20, 200), ("balanced", 50, 1000), ("performance", 100, 3000)):
            self.profiles[name]["boost"] = dict(enabled=True, strength=strength, duration_ms=ms)
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["pwm"], 0)
        rev = 1
        for name, expected in (("eco", 51), ("balanced", 128), ("performance", 255)):
            self.power.profile = name
            self.power.apply_profile()
            self.assertEqual(self.control.io.read(), 0)
            rev += 1
            c = self.profiles[name]
            c["stop"] = False
            status = self.ask("apply", rev=rev, profiles=self.profiles)["status"]
            self.assertEqual((status["applied"], status["pwm"]), (rev, expected))
            until = clock.return_value + c["boost"]["duration_ms"]
            self.assertEqual(self.control.motion.until, until)
            clock.return_value += 100
            self.assertTrue(self.ask("apply", rev=rev, profiles=self.profiles)["ok"])
            c["boost"]["strength"] = 60
            c["boost"]["duration_ms"] = 500
            rev += 1
            self.assertEqual(self.ask("apply", rev=rev, profiles=self.profiles)["status"]["pwm"], expected)
            self.assertEqual(self.control.motion.until, until)
            clock.return_value = until
            self.control.update(False)
            self.assertEqual(self.control.io.read(), 40)
            c["stop"] = True
            rev += 1
            self.assertEqual(self.ask("apply", rev=rev, profiles=self.profiles)["status"]["pwm"], 0)
        supply.write_text("1")
        self.power.fan_tick()
        self.assertEqual(self.control.io.read(), 175)
        self.assertEqual(self.control.policy.reason, "charging")
        supply.write_text("0")
        clock.return_value += 3000
        self.power.fan_tick()
        self.assertEqual(self.control.io.read(), 0)
        self.sock.close()
        self.pump()
        self.assertEqual(self.control.io.read(), 128)
        self.assertFalse(self.control.marker.exists())

    def test_start_hold_survives_disconnect_and_reconnect(self):
        self.start()
        clock = self.enterContext(patch.object(adapter, "now_ms", return_value=100))
        self.enterContext(patch.object(hw, "now_ms", clock))
        self.connect(stop=True)
        self.assertEqual(self.ask("apply", rev=0, profiles=self.profiles)["status"]["pwm"], 0)
        self.assertEqual(self.ask(**preview(self.control.policy, 100, 7))["status"]["pwm"], 128)
        clock.return_value = 200
        self.assertEqual(self.ask("cancel")["status"]["pwm"], 128)
        self.assertIsNotNone(self.control.timer)
        self.sock.close()
        self.pump()
        self.assertEqual(self.control.io.read(), 128)
        self.assertIsNone(self.control.timer)
        self.connect(stop=True)
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["pwm"], 128)
        self.assertIsNotNone(self.control.timer)
        clock.return_value = 1100
        self.control.update(False)
        self.assertEqual(self.control.io.read(), 0)
        self.assertIsNone(self.control.timer)

    def test_short_start_is_timed_from_confirmation_by_independent_source(self):
        self.start()
        clock = self.enterContext(patch.object(adapter, "now_ms", return_value=100))
        self.enterContext(patch.object(hw, "now_ms", clock))
        self.connect(stop=True)
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["pwm"], 0)
        self.profiles["balanced"].update(stop=False, boost=dict(enabled=True, strength=100,
                                                               duration_ms=200))

        def write(path, value):
            clock.return_value += 50
            return path.write_text(str(value))

        self.vendor.write_text.side_effect = write
        with patch.object(self.glib, "timeout_add", wraps=self.glib.timeout_add) as timer:
            self.assertEqual(self.ask("apply", rev=2, profiles=self.profiles)["status"]["pwm"], 255)
            self.assertEqual(self.control.motion.until, 350)
            self.assertEqual(timer.call_args.args[0], 200)
        clock.return_value = 350
        self.glib.source_remove(self.control.timer)
        self.control.advance()
        self.assertEqual(self.control.io.read(), 40)
        self.assertIsNone(self.control.timer)
        self.power.perf_tick.assert_not_called()

    def test_boost_never_seeds_normal_after_switch_reconnect_or_raced_deadline(self):
        self.start()
        clock = self.enterContext(patch.object(adapter, "now_ms", return_value=100))
        self.enterContext(patch.object(hw, "now_ms", clock))
        self.connect(stop=True)
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["pwm"], 0)
        for c in self.profiles.values():
            c.update(stop=False, boost=dict(enabled=True, strength=100, duration_ms=3000))
        self.assertEqual(self.ask("apply", rev=2, profiles=self.profiles)["status"]["pwm"], 255)
        clock.return_value = 1100
        self.power.profile = "eco"
        self.power.apply_profile()
        self.assertEqual((self.control.policy.normal, self.control.io.read()), (40, 255))
        self.sock.close()
        self.pump()
        self.connect()
        self.assertEqual(self.ask("apply", rev=3, profiles=self.profiles)["status"]["pwm"], 255)
        self.assertEqual(self.control.policy.normal, 40)
        clock.return_value = 3099
        commit = self.control.io.commit

        def delayed_readback(*args):
            commit(*args)
            clock.return_value = 3100

        with patch.object(self.control.io, "commit", side_effect=delayed_readback):
            self.control.update(False)
        self.assertIsNotNone(self.control.timer)
        self.control.schedule()
        self.assertIsNotNone(self.control.timer)
        self.control.update(False)
        self.assertEqual((self.control.policy.normal, self.control.io.read()), (40, 40))
        self.assertIsNone(self.control.timer)

    def test_logind_alone_invalidates_audition_without_switching_cpu_suspend(self):
        self.start()
        self.connect()
        self.ask("apply", rev=3, profiles=self.profiles)
        p = self.control.policy
        old = preview(p, hw.now_ms())
        self.ask(**old)
        signal = Mock()
        signal.unpack.return_value = (True,)
        self.power.handle_prepare_for_sleep(None, None, None, None, None, signal)
        self.assertFalse(self.power.suspended)
        self.assertEqual((p.preview, p.applied, p.reason, p.pwm), (None, None, "sleep", 51))
        self.assertIsNone(self.control.timer)
        self.assertEqual(self.ask(**old)["status"]["reason"], "sleep")
        (self.root / "gpu0/temp").write_text("99000")
        signal.unpack.return_value = (False,)
        self.power.handle_prepare_for_sleep(None, None, None, None, None, signal)
        self.assertEqual((p.preview, p.applied, p.reason, p.pwm), (None, 3, "hot", 255))
        self.assertEqual(self.ask("renew", epoch=old["epoch"])["status"]["pwm"], 255)
        self.assertIsNone(self.control.timer)
        self.assertTrue(self.control.marker.exists())
        self.power.perf_tick.assert_not_called()

    def test_late_packets_cannot_extend_a_new_preview_or_drop_saved_profiles(self):
        self.start()
        self.connect()
        self.ask("apply", rev=2, profiles=self.profiles)
        p = self.control.policy
        now = hw.now_ms()
        old = preview(p, now)
        self.ask(**old)
        self.power.temp_paths[0].write_text("0")
        self.power.fan_tick()
        self.assertEqual(self.ask(**old)["status"]["reason"], "sensor")
        self.power.temp_paths[0].write_text("32000")
        self.power.fan_tick()
        with patch.object(adapter, "now_ms", return_value=now + 500) as clock:
            self.ask(**preview(p, now + 500, profile="eco"))
            deadline = p.deadline
            clock.return_value += 100
            for stale in (dict(op="renew", epoch=old["epoch"]), old):
                reply = self.ask(**stale)
                self.assertEqual(reply["status"], p.status())
                self.assertEqual((p.preview["profile"], p.deadline, p.applied), ("eco", deadline, 2))
            self.assertEqual(self.ask("renew", epoch=p.epoch + 1)["error"], "stale")
            self.assertEqual(self.ask("renew", epoch=old["epoch"], extra=1)["error"], "invalid")
            clock.return_value = p.deadline
            reply = self.ask("renew", epoch=p.epoch)
            self.assertEqual(reply["status"]["accepted"], 2)
            self.assertIsNone(p.preview)
            self.assertIsNone(p.deadline)

    def test_malformed_sequences_split_read_and_timer_expiry(self):
        self.start()
        self.connect()
        self.ask("apply", rev=0, profiles=self.profiles)
        self.sock.sendall(b'{"op":"status","v":1,')
        self.pump()
        self.assertTrue(self.control.buffer)
        self.sock.sendall(b'"lease":1,"seq":1}\n')
        self.pump()
        self.assertEqual(json.loads(self.sock.recv(4096))["error"], "stale")
        self.assertEqual(self.ask("status", path="/tmp")["error"], "invalid")
        self.seq -= 1
        self.assertEqual(self.ask("status")["error"], "stale")
        p = self.control.policy
        self.ask(**preview(p, hw.now_ms()))
        self.assertIsNotNone(self.control.timer)
        with patch.object(adapter, "now_ms", return_value=p.deadline):
            self.power.fan_tick()
            self.assertIsNone(p.preview)
        self.assertEqual(p.pwm, 40)
        self.assertIsNone(self.control.timer)
        self.assertLessEqual(self.vendor.write_text.call_count, 2)
        self.power.load_config()
        self.assertFalse(self.control.marker.exists())
        self.assertEqual(set(self.control.handles), {"root"})

    def test_supervisor_pidfd_revokes_while_watcher_and_core_stay_connected(self):
        self.start()
        self.grant.close()
        self.pump()
        with subprocess.Popen(["/usr/bin/sleep", "5"]) as child:
            try:
                start = Path(f"/proc/{child.pid}/stat").read_bytes().rsplit(b") ", 1)[1].split()[19]
                self.pid = child.pid
                self.owner = [os.getuid(), child.pid, int(start)]
                lease.save_record(dict(owner=self.owner, watch=os.getpid(), original=[]))
                with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as link:
                    link.settimeout(.5)
                    link.connect(f"\0wdeck-armada-fan-v1-{os.getpid()}")
                    link.sendall(b"F1")
                    self.pump()
                    self.assertEqual(link.recv(8), b"F1")
                    self.connect()
                    self.ask("apply", rev=1, profiles=self.profiles)
                    self.assertTrue(self.control.marker.exists())
                    child.terminate()
                    child.wait(timeout=2)
                    self.pump()
                    self.assertFalse(self.control.marker.exists())
                    self.assertEqual(self.power.last_pwm, 51)
                    self.assertEqual(set(self.control.handles), {"root"})
            finally:
                if child.poll() is None:
                    child.terminate()

    def test_repeated_connections_reclaim_all_sources(self):
        self.start()
        baseline = len(list(Path("/proc/self/fd").iterdir()))
        for _ in range(20):
            self.connect()
            self.ask("apply", rev=0, profiles=self.profiles)
            self.ask(**preview(self.control.policy, hw.now_ms()))
            self.sock.close()
            self.pump()
            self.assertIsNone(self.control.timer)
            self.assertIsNone(self.control.policy)
            self.assertEqual(set(self.control.handles), {"root", "grant", "owner", "listen"})
        self.assertEqual(len(list(Path("/proc/self/fd").iterdir())), baseline)

    def test_telemetry_failure_preserves_hot_readback_and_stops_optional_control(self):
        self.start()
        self.connect()
        self.ask("apply", rev=0, profiles=self.profiles)
        self.power.connection = True
        self.power.fan_rpm_value = Mock(return_value=0)
        self.power.emit_properties = Mock(side_effect=OSError("disconnected"))
        self.power.temp_paths[0].write_text("99000")
        self.power.fan_tick()
        self.assertEqual((self.control.io.read(), self.power.last_pwm), (255, 255))
        self.assertTrue(self.control.failed)
        self.assertFalse(self.control.handles)
        self.assertFalse(self.control.marker.exists())
        self.power.fan_safe.assert_not_called()
        self.recover.assert_not_called()
        self.vendor.sd_notify.assert_not_called()

    def test_failed_hot_readback_retains_same_cycle_floor_when_sample_cools(self):
        self.start()
        self.connect()
        self.ask("apply", rev=1, profiles=self.profiles)
        self.power.temp_paths[0].write_text("99000")
        read = self.control.io.read

        def fail_first_hot_read():
            if read() == 255 and self.power.temp_paths[0].read_text() == "99000":
                self.power.temp_paths[0].write_text("32000")
                self.power.fan_pwm.write_text("40")
                raise OSError("readback")
            return read()

        with patch.object(self.control.io, "read", side_effect=fail_first_hot_read):
            self.power.fan_tick()
        self.assertTrue(self.control.failed)
        self.assertEqual([c.args[1] for c in self.vendor.write_text.call_args_list], [255, 255])
        self.assertEqual((read(), self.power.last_pwm), (255, 255))
        self.assertFalse(self.control.marker.exists())
        self.recover.assert_not_called()

    def test_unconfirmed_output_exits_the_daemon_without_faking_success(self):
        # Verify the actual exit in an isolated process, outside GLib's
        # exception handling. The only hardware interface is a failing mock.
        script = """
import sys
sys.path.insert(0, sys.argv[1])
from unittest.mock import Mock
from fan_adapter import Adapter
a = Adapter.__new__(Adapter)
a.io = Mock()
a.io.emergency.side_effect = OSError("unconfirmed")
try:
    a.safe()
finally:
    print('unchecked vendor shutdown')
"""
        result = subprocess.run([sys.executable, "-IB", "-c", script, str(HERE)],
                                timeout=5, capture_output=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"requesting unit recovery", result.stderr)
        self.assertFalse(result.stdout)

    def test_untrusted_node_and_stuck_readback_keep_active_marker(self):
        self.start()
        self.connect()
        self.ask("apply", rev=1, profiles=self.profiles)
        with patch.object(self.control.io, "read", side_effect=OSError("unavailable")):
            with self.assertRaises(SystemExit):
                self.power.fan_tick()
        self.assertTrue(self.control.marker.exists())
        self.assertEqual(self.power.last_pwm, 40)
        self.assertEqual(self.vendor.write_text.call_args.args[1], 255)
        self.vendor.sd_notify.assert_not_called()
        self.power.fan_enable.write_text("1")
        self.vendor.write_text.reset_mock()
        with self.assertRaises(SystemExit):
            self.control.safe()
        self.vendor.write_text.assert_not_called()
        self.assertTrue(self.control.marker.exists())
        self.power.fan_enable.write_text("3")

    def test_emergency_confirms_charge_prior_output_and_pending_hot_write(self):
        power = FakePower(self.root)
        io = hw.Hardware(power, self.vendor)
        power.fan_config = dict(power.fan_config, charging_pwm=183)
        (self.root / "supply/usb/online").write_text("1")
        io.emergency()
        self.assertEqual(io.read(), 183)
        (self.root / "supply/usb/online").write_text("0")
        power.fan_pwm.write_text("40")
        io.emergency()
        self.assertEqual(io.read(), 183)
        with patch.object(io, "read", side_effect=[183, OSError("readback")]):
            with self.assertRaises(OSError):
                io.commit(255, 35, 0)
        self.assertEqual(power.last_pwm, 183)
        power.fan_pwm.write_text("40")
        io.emergency()
        self.assertEqual((power.last_pwm, io.read()), (255, 255))
        self.vendor.write_text.reset_mock()
        power.fan_enable.write_text("1")
        with self.assertRaises(ValueError):
            io.emergency()
        self.vendor.write_text.assert_not_called()

    def test_control_flood_bad_peer_stale_and_fault_paths(self):
        self.start()
        with patch.object(lease, "is_core", return_value=False):
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as bad:
                bad.connect(f"\0wdeck-fan-v1-{self.pid}")
                self.pump()
                self.assertIsNone(self.control.policy)
        self.connect()
        self.sock.sendall(b"z" * 4096)
        self.pump()
        self.assertIsNone(self.control.policy)
        self.connect()
        self.assertTrue(self.ask("apply", rev=12, profiles=self.profiles)["ok"])
        self.assertEqual(self.ask("apply", rev=11, profiles=self.profiles)["error"], "stale")
        self.vendor.write_text.side_effect = lambda *_: False
        (self.root / "cpu0/temp").write_text("99000")
        with self.assertRaises(SystemExit):
            self.power.fan_tick()
        self.assertTrue(self.control.failed)
        self.assertTrue(self.control.marker.exists())
        self.power.fan_safe.assert_not_called()
        self.recover.assert_called_once()
        self.vendor.sd_notify.assert_not_called()
        self.assertEqual(self.power.last_pwm, 40)
        self.assertEqual(self.vendor.write_text.call_args.args[1], 255)
        self.vendor.write_text.side_effect = lambda path, value: path.write_text(str(value))


if __name__ == "__main__":
    unittest.main()
