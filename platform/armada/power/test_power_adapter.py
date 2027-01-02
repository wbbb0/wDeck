"""No host mounts, logins, system bus, power controls or installed components."""
from contextlib import ExitStack, nullcontext
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "system"))
import power_adapter as adapter

loader = SourceFileLoader("fixture_lease", str(HERE / "lease"))
lease = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(lease)


def files():
    return {name: ((HERE.parent if name.endswith("/handheld.py") else HERE)
                   / Path(name).name).read_bytes() for name in adapter.targets}


class PowerTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.multiple(
            lease, STATE=self.root / "run", FACTORY=self.root / "base", OVERRIDE=self.root / "override",
            FUSE=self.root / "fallback",
            run=Mock(side_effect=self.run_fixture), daemon_pid=Mock(return_value=41),
            service_busy=Mock(return_value=False), require_host_mounts=Mock(),
            overlay_mounts=Mock(return_value=[]), status=Mock(return_value=dict(
                profile="Balanced", suspended="False", fan_mode="managed", cpu_caps={"policy0": 42})),
            trusted=Mock(side_effect=lambda info, kind: kind(info.st_mode)
                         and info.st_uid == os.getuid() and not info.st_mode & 0o022)))
        digest = adapter.digest
        self.enterContext(patch.multiple(
            adapter, _lease=Mock(return_value=lease), update_guard=Mock(side_effect=nullcontext),
            _daemon_identity=Mock(), private_directory=Mock(), HELPER=self.root / "helper",
            DROP=self.root / adapter.DROP.name, PWM=self.root / "hwmon",
            THERMAL=self.root / "thermal", DAEMON=self.root / "vendor",
            digest=lambda data: adapter.FACTORY_DIGEST if data == b"stock" else digest(data)))
        lease.prepare_state()
        adapter.DAEMON.write_bytes(b"stock")
        lease.FACTORY.write_text("[fan]\nmax_pwm=255\npwm_quantum=8\n[suspend]\nfan_low_pwm=51\n"
                                 "fan_safe_pwm=128\nfan_safe_above=55\n")
        lease.OVERRIDE.write_text("[general]\nextra=retained\n")
        self.hwmon = adapter.PWM / "hwmon3"
        self.hwmon.mkdir(parents=True)
        for file, text in (("name", "pwmfan"), ("pwm1_enable", "3"), ("pwm1", "55")):
            (self.hwmon / file).write_text(text)
        for i, kind in enumerate(("cpu0", "gpu0", "cpu1")):
            zone = adapter.THERMAL / f"thermal_zone{i}"
            zone.mkdir(parents=True)
            (zone / "type").write_text(kind)
            (zone / "temp").write_text("32000")
        self.desktop = "plasma"
        self.changed = {}

    def run_fixture(self, *args, **_):
        if args[:2] == ("/usr/bin/loginctl", "show-seat"):
            return "5"
        if args[:2] == ("/usr/bin/loginctl", "show-session"):
            return f"Desktop={self.desktop}\nSeat=seat0\nActive=yes\nType=wayland\nRemote=no"
        if args[0] == "/usr/bin/busctl":
            return f"u {lease.daemon_pid()}"
        self.assertEqual(args[0], lease.SYSTEMCTL)
        if args[1] == "daemon-reload":
            return ""
        if args[1] == "restart":
            self.assertEqual(args[2], lease.DAEMON)
            lease.daemon_pid.return_value += 1
            return ""
        self.assertEqual(args[1], "show")
        enabled = adapter.DROP.exists()
        command = "/usr/bin/python3 -IB -c ..." if enabled else str(adapter.DAEMON)
        fields = dict(FragmentPath="/usr/lib/systemd/system/" + lease.DAEMON,
                      User="root", ActiveState="active", SubState="running", Job="", ControlPID=0,
                      NeedDaemonReload="no", WatchdogUSec="15s", Restart="always",
                      DropInPaths=str(adapter.DROP) if enabled else "",
                      ExecStart=f"{{ argv[]={command} ; }}", MainPID=lease.daemon_pid(),
                      ExecStopPost=f"{{ argv[]={adapter.DAEMON} --fan-safe ; }}")
        return "\n".join(f"{k}={v}" for k, v in (fields | self.changed).items())

    def test_exact_group_and_digest_pinned_drop(self):
        group = files()
        adapter.validate(group)
        self.assertTrue(adapter.managed(group))
        self.assertFalse(adapter.managed({}))
        self.assertEqual(list(adapter.targets)[:2], ["system/power/fan-service", "system/power/lease"])
        self.assertEqual(list(adapter.targets)[-1], "system/power/50-wdeck-fan.conf")
        for name in ("lease", "handheld.py", "profiles.py", "cpu.py", "fan_adapter.py",
                     "fan_hardware.py", "fan_policy.py"):
            key = "system/power/" + name
            with self.subTest(key=key), self.assertRaisesRegex(RuntimeError, "incomplete fan"):
                adapter.validate(group | {key: group[key] + b"\n"})
        key = "system/power/lease"
        group[key] = group[key].replace(adapter.PROTOCOL, b"")
        adapter.validate(group)
        self.assertFalse(adapter.managed(group))
        for name in ("fan-service", "50-wdeck-fan.conf"):
            key = "system/power/" + name
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                adapter.validate(group | {key: group[key] + b"\n"})
        del group["system/power/handheld.py"]
        with self.assertRaises(RuntimeError):
            adapter.validate(group)

    def component_service(self, legacy=None):
        import components
        import material
        with patch.object(sys, "path", [str(HERE.parents[2] / "tests/updates"), *sys.path]):
            import test_format as fixtures
        fixture = fixtures.Format()
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        target = fixture.tree("aarch64", components=True)
        api = fixtures.API
        trust = dict(source=api["GITHUB_RELEASES"], channel="stable", target=target, legacy={})
        key = self.root / "synthetic"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
        trust["key"] = api["key_bytes"](subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout"]))
        owner = components.Peer(":1.43", 1000, 24, 55, "2")
        authority = Mock()
        authority.peer.return_value = owner
        authority.challenge.return_value.check.return_value = components.ACCEPTED
        targets = {k: (self.root / path.name, mode) for k, (path, mode) in adapter.targets.items()}
        self.enterContext(patch.multiple(adapter, targets=targets, HELPER=targets["system/power/lease"][0]))
        self.enterContext(patch.object(components, "private_directory",
                                       side_effect=lambda path: self.assertEqual(path, self.root)))
        store = material.Material(api, trust, self.root, {"power": adapter})
        if legacy is not None:
            trust["legacy"]["power"] = store.image("power", legacy)["digest"]
            store = material.Material(api, trust, self.root, {"power": adapter})
            for name, content in legacy.items():
                path, mode = targets[name]
                path.write_bytes(content)
                path.chmod(mode)
        board = "ayaneo,pocketds"
        api["save"](self.root / "state.json", components.initial(store, board))
        service = components.Components(store, lambda: board, authority)
        doc, signature = self.root / "manifest", self.root / "sig"
        def issue(group, serial):
            for name, content in group.items():
                (fixture.root / name).write_bytes(content)
            for name in ("SHA256SUMS", fixtures.INSTALL["LAYOUT"]):
                (fixture.root / name).unlink()
            fixtures.INSTALL["write_layout"](fixture.root, target)
            fixtures.seal(fixture.root)
            fixture.pack()
            index = fixtures.SIGN["make_index"](fixture.archive, channel="stable", serial=serial,
                                                valid_days=1, now=int(time.time()))
            doc.write_bytes(api["encode"](index))
            subprocess.run(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", doc,
                            "-out", signature], check=True)

        def reserve(action):
            paths = (doc, signature, fixture.archive) if action in ("install", "update") else ()
            with ExitStack() as stack:
                fds = [stack.enter_context(path.open("rb")).fileno() for path in paths]
                return service.reserve(owner, action, ["power"], fds)

        def apply(action):
            return service.apply(owner, *reserve(action))

        issue(files(), 50)
        return service, owner, issue, reserve, apply

    def test_component_transaction_signed_group_activation_failure_and_restore(self):
        import components
        service, _, _, _, apply = self.component_service()

        self.desktop = "gamescope"
        self.assertEqual(apply("install"), components.DESKTOP)
        service.authority.challenge.assert_not_called()
        self.desktop = "plasma"
        with patch.object(adapter, "_fan", side_effect=[None, RuntimeError(), None]):
            self.assertEqual(apply("install"), components.FAILED)
            self.assertEqual(service._files("power"), {})
        with patch.object(adapter, "_fan"):
            self.assertEqual(apply("install"), components.COMPLETE)
            self.assertEqual(service._files("power"), files())
            (lease.STATE / "fan-active").touch()
            self.assertEqual(apply("disable"), components.FAILED)
            self.assertEqual(service._files("power"), files())
            (lease.STATE / "fan-active").unlink()
            self.assertEqual(apply("disable"), components.COMPLETE)
            self.assertEqual(service._files("power"), {})
            self.assertEqual(apply("restore"), components.COMPLETE)
            self.assertEqual(service._files("power"), files())

    def _repair_old_power(self, restore):
        import components
        service, owner, issue, reserve, apply = self.component_service()
        with patch.object(adapter, "_fan") as fan:
            self.assertEqual(apply("install"), components.COMPLETE)
            group = files()
            launcher = "system/power/fan-service"
            drop = "system/power/50-wdeck-fan.conf"
            old = adapter.digest(group[launcher]).encode()
            group[launcher] += b"\n# synthetic second release\n"
            group[drop] = group[drop].replace(old, adapter.digest(group[launcher]).encode())
            issue(group, 51)
            if restore:
                self.assertEqual(apply("update"), components.COMPLETE)
                self.assertEqual(apply("restore"), components.COMPLETE)
            else:
                self.assertEqual(service.cancel(owner, *reserve("update")), components.CANCELLED)
            before = service._load()
            self.assertEqual(before["high"], 51)
            adapter.HELPER.unlink()
            self.assertEqual(service.inventory()["components"]["power"]["status"], "missing")
            self.desktop = "gamescope"
            self.assertEqual(apply("repair"), components.DESKTOP)
            self.desktop = "plasma"
            pid = lease.daemon_pid()
            fan.reset_mock()
            self.assertEqual(apply("repair"), components.COMPLETE)
            self.assertEqual(lease.daemon_pid(), pid)
            self.assertGreaterEqual(fan.call_count, 2)
            for call in fan.call_args_list:
                self.assertEqual(call.args, (pid, True, True))
            self.assertEqual(service._files("power"), files())
            after = service._load()
            for field in ("high", "seen", "previous", "groups", "trust"):
                self.assertEqual(before[field], after[field])
            issue(files(), 50)
            with self.assertRaisesRegex(RuntimeError, "older"):
                reserve("update")

    def test_repair_power_after_cancelled_newer_reservation(self):
        self._repair_old_power(False)

    def test_repair_power_after_rollback_to_signed_older_group(self):
        self._repair_old_power(True)

    def test_repair_does_not_restart_into_a_partial_group_or_undo_under_a_changed_daemon(self):
        import components
        service, owner, _, reserve, apply = self.component_service()
        with patch.object(adapter, "_fan"):
            self.assertEqual(apply("install"), components.COMPLETE)
            pid = lease.daemon_pid()
            adapter.HELPER.unlink()
            with patch.object(adapter, "activate", side_effect=RuntimeError):
                self.assertEqual(apply("repair"), components.FAILED)
            self.assertFalse(adapter.HELPER.exists())
            self.assertEqual(lease.daemon_pid(), pid)
            token = reserve("repair")
            def changed_daemon(*_):
                lease.daemon_pid.return_value += 1
                raise RuntimeError()
            with patch.object(adapter, "activate", side_effect=changed_daemon):
                self.assertEqual(service.apply(owner, *token), components.ACCEPTED)
            with self.assertRaisesRegex(RuntimeError, "changed during repair"):
                service.recover()
            self.assertEqual(service._files("power"), files())
            self.assertEqual(service.status(owner, *token), components.ACCEPTED)
            self.assertEqual(service.lease(owner, "release", 23, 40), 0)
            self.assertEqual(lease.daemon_pid(), pid + 1)

    def test_unrelated_pending_job_allows_only_return_by_original_owner(self):
        import components
        service, owner, _, _, apply = self.component_service()
        with patch.object(adapter, "_fan"):
            self.assertEqual(apply("install"), components.COMPLETE)
        state = service._load()
        pending = dict(operation="1" * 32, component="armada-update")
        state["pending"] = pending
        state["receipts"].append(dict(operation=pending["operation"], target=service._target(pending),
                                       uid=owner.uid, state=components.ACCEPTED))
        service._save(state)
        record = dict(owner=[owner.uid, 23, 40])
        lease.save_record(record)
        event = Mock()
        event.poll.return_value = []
        with patch.object(lease, "owner_event", side_effect=lambda _: nullcontext(event)), \
                patch.object(adapter, "_caller"), patch.object(lease, "acquire") as acquire:
            self.assertEqual(service.lease(owner, "acquire", 23, 40), 0)
            acquire.assert_not_called()
            with self.assertRaisesRegex(lease.Refused, "another Armada power lease"):
                service.lease(owner, "release", 23, 41)
            self.assertEqual(lease.record(), record)
            self.assertEqual(service.lease(owner, "release", 23, 40), 1)
            self.assertIsNone(lease.record())
            self.assertEqual(service._load(), state)

    def test_repair_missing_drop_only_when_factory_control_is_confirmed(self):
        import components
        service, _, _, _, apply = self.component_service()
        with patch.object(adapter, "_fan"):
            self.assertEqual(apply("install"), components.COMPLETE)
            adapter.DROP.unlink()
            pid = lease.daemon_pid()
            self.changed = dict(NeedDaemonReload="yes")
            self.assertEqual(apply("repair"), components.FAILED)
            self.assertFalse(adapter.DROP.exists())
            self.changed = {}
            self.assertEqual(apply("repair"), components.COMPLETE)
            self.assertEqual(lease.daemon_pid(), pid + 1)
            self.assertEqual(service._files("power"), files())

    def test_legacy_power_keeps_lease_until_idle_and_cannot_be_repaired_as_managed(self):
        import components
        legacy = files()
        key = "system/power/lease"
        legacy[key] = legacy[key].replace(adapter.PROTOCOL, b"# legacy interface")
        service, owner, _, reserve, apply = self.component_service(legacy)
        with patch.object(adapter, "_fan"), patch.object(adapter, "request") as request:
            marker = lease.STATE / "lease"
            marker.write_text("existing owner")
            self.assertEqual(apply("update"), components.FAILED)
            self.assertEqual(marker.read_text(), "existing owner")
            self.assertEqual(service._files("power"), legacy)
            self.assertEqual(service.lease(owner, "acquire", 22, 31), 2)
            request.assert_not_called()
            marker.unlink()
            self.assertEqual(apply("update"), components.COMPLETE)
            self.assertEqual(service._files("power"), files())
            self.assertEqual(apply("restore"), components.COMPLETE)
            self.assertEqual(service._files("power"), legacy)
            adapter.HELPER.unlink()
            with self.assertRaises(RuntimeError):
                reserve("repair")
            self.assertFalse(adapter.HELPER.exists())

    def test_guard_blocks_acquire_through_publication_and_rollback(self):
        with adapter.guard():
            with self.assertRaises(BlockingIOError), lease.request_lock():
                self.fail()
        with lease.request_lock():
            with self.assertRaises(BlockingIOError), adapter.guard():
                self.fail()
        adapter.update_guard.side_effect = RuntimeError("updater busy")
        with self.assertRaisesRegex(RuntimeError, "updater busy"), adapter.guard():
            self.fail()

    def test_guard_rejects_stop_post_mount_and_each_recovery_artifact(self):
        for name in ("lease", "lease.new", "profiles.conf", "fan-active"):
            path = lease.STATE / name
            path.touch()
            with self.subTest(name=name), self.assertRaises(RuntimeError), adapter.guard():
                self.fail()
            self.assertTrue(path.exists())
            path.unlink()
        for check, value in (("service_busy", True), ("overlay_mounts", ["mounted"])):
            with patch.object(lease, check, return_value=value), self.assertRaises(RuntimeError), adapter.guard():
                self.fail()
        lease.run.assert_not_called()

    def test_desktop_rechecked_after_challenge(self):
        self.assertTrue(adapter.can_apply())
        self.desktop = "gamescope"
        self.assertFalse(adapter.can_apply())
        with self.assertRaises(RuntimeError):
            adapter.snapshot()
        lease.status.assert_not_called()

    def test_interrupted_restart_blocks_rollback_writes_until_settled(self):
        adapter.before_publish()
        for delta in (dict(Job="42"), dict(ControlPID=52), dict(MainPID=0),
                      dict(ActiveState="deactivating"), dict(SubState="stop-post"),
                      dict(ActiveState="failed", SubState="dead", MainPID=0)):
            self.changed = delta
            with self.subTest(delta=delta), self.assertRaises(RuntimeError):
                adapter.before_publish()
        self.changed = dict(ActiveState="failed", SubState="failed", MainPID=0)
        adapter.before_publish()

    def test_realistic_health_rejects_active_but_unsupported_service(self):
        self.assertEqual(adapter.snapshot()["pid"], 41)
        for delta in (dict(WatchdogUSec="0"), dict(ExecStopPost=""), dict(DropInPaths="/other"),
                      dict(User="user"), dict(NeedDaemonReload="yes"), dict(MainPID=50)):
            self.changed = delta
            with self.subTest(delta=delta), self.assertRaises(RuntimeError):
                adapter.snapshot()
        self.changed = {}
        lease.status.return_value["fan_mode"] = "manual"
        with self.assertRaises(RuntimeError):
            adapter.snapshot()

    def test_latched_fuse_has_no_removal_or_restart_path(self):
        lease.FUSE.write_text("33\n")
        for enabled in (False, True):
            if enabled:
                adapter.DROP.touch()
            with self.assertRaises((RuntimeError, lease.Refused)):
                adapter.snapshot()
        self.assertEqual(lease.FUSE.read_text(), "33\n")
        self.assertEqual(lease.daemon_pid(), 41)

    def test_live_adapter_requires_daemon_identity_and_real_probe(self):
        lease.FUSE.write_text("41\n")
        adapter.DROP.touch()
        adapter.HELPER.write_bytes((HERE / "lease").read_bytes())
        adapter.HELPER.chmod(0o755)
        with patch.object(socket, "socket") as conn:
            link = conn.return_value.__enter__.return_value
            link.getsockopt.return_value = struct.pack("3i", 41, 0, 0)
            link.recv.return_value = b"V1"
            self.assertTrue(adapter.snapshot()["managed"])
            link.sendall.assert_called_once_with(b"V1")
            for peer, uid, reply in ((42, 0, b"V1"), (41, 1, b"V1"), (41, 0, b"")):
                link.getsockopt.return_value = struct.pack("3i", peer, uid, 0)
                link.recv.return_value = reply
                with self.assertRaises(RuntimeError):
                    adapter.snapshot()
            adapter.HELPER.unlink()
            link.sendall.reset_mock()
            with self.assertRaisesRegex(RuntimeError, "fan protocol unavailable"):
                adapter.snapshot(repair=True)
            link.sendall.assert_called_once_with(b"V1")
            link.recv.return_value = b"V1"
            self.assertEqual(adapter.snapshot(repair=True)["live_repair"]["pid"], 41)

    def test_config_and_thermal_mismatch_block_before_daemon_restart(self):
        before = adapter.snapshot()
        lease.OVERRIDE.write_text("[suspend]\nfan_safe_pwm=127\n")
        with self.assertRaises(RuntimeError):
            adapter.activate(before, True)
        self.assertEqual(lease.daemon_pid(), 41)
        for path in (self.hwmon / "pwm1", self.hwmon / "fan1_input",
                     adapter.THERMAL / "thermal_zone1/temp"):
            previous = path.read_text() if path.exists() else None
            path.write_text("0")
            with self.assertRaises(RuntimeError):
                adapter._feedback()
            if previous is None:
                path.unlink()
            else:
                path.write_text(previous)
        binding = adapter.THERMAL / "thermal_zone1/cdev3"
        binding.mkdir()
        (binding / "type").write_text("pwm-fan")
        with self.assertRaises(RuntimeError):
            adapter._feedback()

    def test_post_switch_and_rollback_require_real_reload_and_status(self):
        before = json.loads(json.dumps(adapter.snapshot()))
        adapter.activate(before, False)
        self.assertEqual(lease.daemon_pid(), 42)
        lease.status.return_value["cpu_caps"] = {}
        with self.assertRaises(RuntimeError):
            adapter.restore(before)
        lease.status.return_value["cpu_caps"] = {"policy0": 42}
        adapter.restore(before)
        self.assertEqual(lease.daemon_pid(), 44)
        # A previous restart or reboot may already have replaced the PID
        # recorded by snapshot. Verify the restart of today's daemon.
        with patch.object(lease, "run", side_effect=lambda *a, **kw:
                          "" if a[1] == "restart" else self.run_fixture(*a, **kw)):
            with self.assertRaises(RuntimeError):
                adapter.restore(before)

    def test_caller_and_owner_are_siblings_or_parent_in_one_service(self):
        with patch.object(adapter, "_process") as proc:
            proc.side_effect = [(10, "a"), (1, "a"), (10, "a")]
            adapter._caller(1000, 11, 12)
            proc.side_effect = [(10, "a"), (1, "a")]
            adapter._caller(1000, 11, 10)
            for owner in ((13, "a"), (10, "b")):
                proc.side_effect = [(10, "a"), (1, "a"), owner]
                with self.assertRaises(RuntimeError):
                    adapter._caller(1000, 11, 12)

    def test_lease_receipts_distinguish_denial_from_lost_confirmation(self):
        event = Mock()
        event.poll.return_value = []
        args = (1000, 21, 23, 40)
        with patch.multiple(lease, owner_event=Mock(side_effect=lambda _: nullcontext(event)),
                            release=Mock(), acquire=Mock()), patch.object(adapter, "_caller"):
            self.assertEqual(adapter.request("acquire", *args), 1)
            lease.acquire.assert_called_once_with([1000, 23, 40])
            lease.acquire.side_effect = RuntimeError()
            self.assertEqual(adapter.request("acquire", *args), 2)
            (lease.STATE / "lease").touch()
            with self.assertRaises(RuntimeError):
                adapter.request("acquire", *args)
            adapter.update_guard.side_effect = RuntimeError()
            self.assertEqual(adapter.request("release", *args), 1)
            lease.release.assert_called_once_with([1000, 23, 40])
            with self.assertRaises(RuntimeError):
                adapter.request("_watch", *args)


if __name__ == "__main__":
    unittest.main()
