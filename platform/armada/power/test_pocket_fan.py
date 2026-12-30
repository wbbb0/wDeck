"""Board-specific fan grants using temporary nodes and the local GLib loop."""
from pathlib import Path
import os
import socket
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_fan as fixture


BOARD = "ayaneo,pocketds"


class ClientFixture(fixture.AdapterFixture):
    def open_client(self):
        self.sock = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        self.sock.settimeout(.5)
        self.sock.connect(f"\0wdeck-fan-v1-{self.pid}")
        self.pump()
        self.seq, self.token = 0, None


class OdinFanTest(ClientFixture):
    def test_odin_hot_handshake_keeps_adjustable_points_and_boost(self):
        self.start()
        self.open_client()
        reply = self.ask("hello", boost=True, linked=True, hot=True)
        caps = reply["caps"]
        self.assertEqual((caps["board"], caps["min_pwm"]), ("ayn,odin3", 40))
        self.assertTrue(caps["hot"] and caps["linked"] and caps["stop"] and caps["boost"])
        self.assertNotIn("fixed", caps)
        self.token = reply["lease"]
        profiles = caps["defaults"]
        profiles["balanced"]["hot"] = 80
        self.power.temp_paths[1].write_text("95000")
        self.assertTrue(self.ask("apply", profiles=profiles, rev=1)["ok"])
        self.assertEqual(self.control.io.read(), 204)


class PocketFanTest(ClientFixture):
    def setUp(self):
        super().setUp()
        config = dict(fixture.FakePower.fan_config, min_pwm=32)
        self.enterContext(patch.object(fixture.FakePower, "fan_config", config))

    def connect_hot(self):
        self.open_client()
        for features in ({}, dict(boost=True, linked=True), dict(hot=True),
                         dict(boost=True, linked=True, hot=1)):
            self.assertFalse(self.ask("hello", **features)["ok"])
        reply = self.ask("hello", boost=True, linked=True, hot=True)
        caps = reply["caps"]
        self.assertEqual((caps["board"], caps["min_pwm"]), (BOARD, 32))
        self.assertTrue(caps["hot"] and caps["linked"])
        self.assertFalse(caps["stop"] or caps["boost"])
        self.token = reply["lease"]
        self.profiles = caps["defaults"]
        return reply["status"]

    def test_board_configuration_and_kernel_writer_are_checked_at_grant(self):
        power = fixture.FakePower(self.root)
        io = fixture.hw.Hardware(power, self.vendor, board=BOARD)
        io.check_grant()
        for change in (dict(min_pwm=40), dict(max_pwm=210), dict(pwm_quantum=4), dict(ramp_up=0)):
            with patch.dict(power.fan_config, change), self.assertRaises(ValueError):
                io.check_grant()
        zone = self.root / "thermal_zone33"
        zone.mkdir()
        device = self.root / "cooling_device7"
        device.mkdir()
        (zone / "cdev0").symlink_to(device)
        (device / "type").write_text("cpufreq")
        io.check_grant()
        (device / "type").write_text("pwm-fan")
        with self.assertRaisesRegex(ValueError, "kernel thermal"):
            io.check_grant()
        with self.assertRaises(ValueError):
            io.commit(0, 34, None)
        self.vendor.write_text.assert_not_called()

    def test_wrong_board_or_old_watcher_never_opens_pocket_control(self):
        self.start(BOARD)
        self.grant.close()
        self.pump()
        for extra in ({}, dict(board="ayn,odin3")):
            fixture.lease.save_record(dict(owner=self.owner, watch=os.getpid(), original=[], **extra))
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as link:
                link.settimeout(.5)
                link.connect(f"\0wdeck-armada-fan-v1-{self.pid}")
                link.sendall(b"F1")
                self.pump()
                self.assertEqual(link.recv(8), b"")
                self.assertEqual(set(self.control.handles), {"root"})
        self.vendor.write_text.assert_not_called()

    def test_fixed_curve_hotspot_sleep_and_reconnect(self):
        self.start(BOARD)
        self.connect_hot()
        self.vendor.write_text.assert_not_called()
        self.assertEqual(self.control.policy.ramp, (36, 6))
        for change in (dict(stop=True), dict(boost={}), dict(up=2), dict(points=[]),
                       dict(hot=79), dict(hot=101)):
            profiles = dict(self.profiles, eco=dict(self.profiles["eco"], **change))
            self.assertFalse(self.ask("apply", rev=1, profiles=profiles)["ok"])
            self.assertFalse(self.control.marker.exists())
        for name, percent in (("eco", 80), ("balanced", 90), ("performance", 100)):
            self.profiles[name]["hot"] = percent
        self.assertEqual(self.ask("apply", rev=1, profiles=self.profiles)["status"]["applied"], 1)
        sensor = self.power.temp_paths[0]
        sensor.write_text("94900")
        self.power.fan_tick()
        self.assertLess(self.power.last_pwm, 204)
        sensor.write_text("95000")
        for profile, pwm in (("eco", 204), ("balanced", 230), ("performance", 255)):
            self.power.profile = profile
            self.power.apply_profile()
            self.assertEqual(self.control.io.read(), pwm)
        sensor.write_text("33000")
        self.power.suspended = True
        self.power.fan_tick()
        self.assertEqual(self.power.last_pwm, 51)
        self.assertIsNone(self.ask("status")["status"]["applied"])
        self.power.suspended = False
        self.power.fan_tick()
        self.assertEqual(self.ask("status")["status"]["applied"], 1)
        old = self.token
        self.sock.close()
        self.pump()
        self.assertEqual(self.power.last_pwm, 51)
        self.assertFalse(self.control.marker.exists())
        self.assertIsNone(self.connect_hot()["accepted"])
        self.assertNotEqual(self.token, old)
        self.assertTrue(self.ask("apply", rev=0, profiles=self.profiles)["ok"])
        self.grant.close()
        self.pump()
        self.assertFalse(self.control.marker.exists())
        self.assertEqual(set(self.control.handles), {"root"})
        self.assertEqual(self.control.io.read(), 51)

    def test_fallback_uses_pocket_guards_and_never_overwrites_a_higher_output(self):
        self.start(BOARD)
        self.connect_hot()
        self.assertTrue(self.ask("apply", rev=0, profiles=self.profiles)["ok"])
        self.power.temp_paths[0].write_text("78000")
        self.sock.close()
        self.pump()
        self.assertEqual(self.power.last_pwm, 104)
        self.connect_hot()
        self.assertTrue(self.ask("apply", rev=0, profiles=self.profiles)["ok"])
        self.power.fan_pwm.write_text("212")
        self.power.fan_tick()
        self.assertTrue(self.control.failed)
        self.assertEqual(self.power.last_pwm, 212)
        self.assertFalse(self.control.handles)
        self.assertFalse(self.control.marker.exists())

    def test_unexpected_stop_disables_adapter_without_starting_a_boost(self):
        self.start(BOARD)
        self.connect_hot()
        self.assertTrue(self.ask("apply", rev=0, profiles=self.profiles)["ok"])
        self.power.fan_pwm.write_text("0")
        self.power.fan_tick()
        self.assertTrue(self.control.failed)
        self.assertEqual(self.control.io.read(), 255)
        self.assertFalse(self.control.motion.until)
        self.assertFalse(self.control.marker.exists())


if __name__ == "__main__":
    unittest.main()
