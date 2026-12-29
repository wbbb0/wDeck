"""No host PWM, system service or administrator installation is touched."""
from copy import deepcopy
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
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
    policy = Policy(stop, "balanced")
    policy.command(dict(op="apply", rev=1, profiles=deepcopy(policy.caps["defaults"])), 0)
    return policy


def preview(p, now, step=17, profile="balanced"):
    return dict(op="preview", at_ms=now, step=step, epoch=p.epoch, profile=profile,
                rev=p.accepted, curve=deepcopy(p.profiles[profile]))


def step(p, now, current, temp=36, peak=None, regular=True, online=False, charge=0):
    p.expire(now)
    p.pwm = p.plan(now, regular, current, (temp, peak or temp or 0), online, charge, .5)
    return p.pwm


class PolicyTest(unittest.TestCase):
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
        for key, value in (("stop", 1), ("stop", True), ("up", 3), ("h", -1), ("h", 3.0),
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
            zone = root / name
            zone.mkdir()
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

    def load_config(self):
        pass


class AdapterTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(lease, "STATE", self.root))
        self.enterContext(patch.object(adapter, "RESTART", self.root / "verified"))
        self.enterContext(patch.multiple(hw, PWM_PARENT=self.root, SUPPLIES=self.root / "supply"))
        self.vendor = Mock(ArmadaPower=FakePower, FAN_SAFE_PWM=128)
        self.vendor.write_text.side_effect = lambda path, value: path.write_text(str(value))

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
            io.commit(40, 34)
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

    def test_cold_handover_arms_only_after_root_confirmation(self):
        self.assertFalse(adapter.restart_verified(lease))
        adapter.RESTART.write_text(f"odin3-v1 {os.uname().release} 128\n")
        adapter.RESTART.chmod(0o600)
        self.assertEqual(adapter.restart_verified(lease), os.getuid() == 0)
        adapter.RESTART.chmod(0o666)
        self.assertFalse(adapter.restart_verified(lease))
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

    def test_mismatching_root_does_not_get_a_fan_grant(self):
        with patch.object(lease.socket, "socket") as sock:
            sock.return_value.getsockopt.return_value = adapter.struct.pack("3i", 34, 0, 0)
            with lease.fan_grant([1000, 10, 20], "ayn,odin3", 88):
                pass
            sock.return_value.sendall.assert_not_called()
            sock.return_value.close.assert_called_once()
            sock.reset_mock()
            with lease.fan_grant([1000, 10, 20], "ayaneo,pocketds", 88):
                pass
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

    def start(self):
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
        self.power = adapter.adapted_class(self.vendor, lease)()
        self.control = self.power.adapter
        self.assertIsNotNone(self.control)
        self.addCleanup(self.control.remove, "root")
        self.addCleanup(self.control.revoke)
        # Pin a real local process with pidfd. No real user service or lease.
        self.pid = os.getpid()
        start = Path("/proc/self/stat").read_bytes().rsplit(b") ", 1)[1].split()[19]
        self.owner = [os.getuid(), self.pid, int(start)]
        lease.save_record(dict(owner=self.owner, watch=self.pid, original=[]))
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

    def connect(self):
        self.sock = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        self.sock.settimeout(.5)
        self.sock.connect(f"\0wdeck-fan-v1-{self.pid}")
        self.pump()
        self.seq, self.token = 0, None
        reply = self.ask("hello")
        self.assertFalse(reply["caps"]["stop"])
        self.token = reply["lease"]
        self.profiles = reply["caps"]["defaults"]
        return reply["status"]

    def ask(self, op, **fields):
        message = dict(v=1, op=op, **fields)
        if self.token is not None:
            self.seq += 1
            message.update(lease=self.token, seq=self.seq)
        self.sock.sendall(json.dumps(message).encode() + b"\n")
        self.pump()
        return json.loads(self.sock.recv(4096))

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
        self.assertEqual(self.ask("renew", epoch=first["epoch"])["error"], "stale")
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
        self.power.fan_tick()
        self.assertTrue(self.control.failed)
        self.assertTrue(self.control.marker.exists())
        self.power.fan_safe.assert_called_once()
        self.assertFalse(self.control.handles)
        self.power.fan_tick()
        self.assertEqual(self.power.last_pwm, 51)


if __name__ == "__main__":
    unittest.main()
