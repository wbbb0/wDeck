#!/usr/bin/python3
"""No system bus, network, real installer, writable system paths or privileged commands."""
import fcntl
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch


ROOT = Path(__file__).resolve().parents[2]


def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, str(ROOT / path))
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader(name, loader))
    loader.exec_module(module)
    return module


helper = load("update_helper", "platform/armada/update-helper")
installer = load("update_install", "tools/install-update-helper.py")
REPO = "ghcr.io/armada-os/armada"
ACTIVE = "sha256:" + "1" * 64
TARGET = "sha256:" + "2" * 64
OLD = "b" * 64
BASE = dict(id="a" * 32, booted=ACTIVE, channel="beta", repository=REPO)
STOPPED = dict(LoadState="loaded", FragmentPath="/etc/systemd/system/" + helper.UNIT,
               DropInPaths="", ActiveState="inactive", SubState="dead", Job="", MainPID="0",
               ControlPID="0")


def properties(state):
    return "\n".join(f"{key}={value}" for key, value in state.items())


ROUTE = dict(proxy="http://[::1]:8123", no_proxy="localhost,10.0.0.0/8,::1")
INSTALL = dict(BASE, target=TARGET, **ROUTE)
REAL_POPEN = subprocess.Popen


class Isolated(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.addCleanup(patch.stopall)
        patch.object(helper, "BASE", self.root).start()
        for name in ("run", "Popen"):
            patch.object(subprocess, name, side_effect=AssertionError("unexpected system command")).start()


class Checks(Isolated):
    def test_protocol_probe_is_unprivileged(self):
        with patch.object(sys, "argv", ["helper", "--protocol"]), patch("builtins.print") as output, \
                patch.object(os, "geteuid", return_value=1000):
            self.assertEqual(helper.main(), 0)
            output.assert_called_once_with("2")

    def test_reject_extra_parameters_sources_and_untrusted_strings(self):
        helper.validate("install", INSTALL)
        helper.validate("channel", dict(BASE, value="preview"))
        helper.validate("rollback", dict(BASE, checksum=OLD))
        for changes in (dict(id=None), dict(id="A" * 32), dict(id="a" * 33), dict(id="../request"),
                        dict(override="--help"), dict(repository=REPO + ".evil"), dict(channel="main"),
                        dict(target=ACTIVE), dict(booted=""), dict(proxy="http://user@localhost:8912"),
                        dict(proxy="https://proxy:8080"), dict(proxy="http://a:65536"),
                        dict(proxy="http://a:80/foo"), dict(proxy="http://[::1%usb]:80"),
                        dict(proxy=[]), dict(proxy="http://localhost:80\nPATH=/evil"),
                        dict(no_proxy="*;bash"), dict(no_proxy="\n"), dict(no_proxy="10.0.0.0/35"),
                        dict(no_proxy="a," * 129 + "b"), dict(no_proxy="::1%name")):
            with self.subTest(changes=changes), self.assertRaises(helper.Refused):
                helper.validate("install", dict(INSTALL, **changes))
        helper.validate("install", dict(INSTALL, no_proxy="a," * 128 + "b"))
        for action, request in (("system", {}), ("channel", dict(BASE, value="testing")),
                                ("rollback", dict(BASE, checksum="../../other")),
                                ("rollback", dict(BASE, checksum=OLD, proxy=None))):
            with self.assertRaises(helper.Refused):
                helper.validate(action, request)

    def test_clean_environment(self):
        with patch.dict(os.environ, HTTP_PROXY="http://ambient:80", PYTHONPATH="unsafe"):
            direct = helper.network_environment(dict(INSTALL, proxy=None))
            self.assertFalse(any(name in direct for name in ("HTTP_PROXY", "https_proxy", "PYTHONPATH")))
            self.assertEqual(direct["NO_PROXY"], ROUTE["no_proxy"])
            proxied = helper.network_environment(INSTALL)
            for key in ("https_proxy", "HTTP_PROXY", "all_proxy"):
                self.assertEqual(proxied[key], ROUTE["proxy"])

    def test_active_local_unlocked_seat(self):
        fields = "Active=yes\nRemote=no\nUser=1000\nLockedHint=no\nSeat=seat0"
        with patch.object(helper.pwd, "getpwnam", return_value=Mock(pw_uid=1000)):
            with patch.object(helper, "capture", side_effect=["c1", fields]):
                helper.require_session("1000")
            for change in ("Active=no", "Remote=yes", "LockedHint=yes", "User=1001"):
                key = change.split("=")[0]
                details = "\n".join(change if x.startswith(key) else x for x in fields.splitlines())
                with patch.object(helper, "capture", side_effect=["c1", details]), self.assertRaises(helper.Refused):
                    helper.require_session("1000")
            with self.assertRaises(helper.Refused):
                helper.require_session("1001")

    def test_power_threshold_and_ignored_peripherals(self):
        usb = self.root / "usb"
        battery = self.root / "battery"
        usb.mkdir()
        battery.mkdir()
        (usb / "type").write_text("USB")
        (battery / "type").write_text("Battery")
        with self.assertRaises(helper.Refused):
            helper.require_power(self.root)
        (usb / "online").write_text("1")
        helper.require_power(self.root)
        (battery / "capacity").write_text("29")
        with self.assertRaises(helper.Refused):
            helper.require_power(self.root)
        (battery / "scope").write_text("Device")
        helper.require_power(self.root)
        (battery / "scope").unlink()
        (battery / "capacity").write_text("30")
        helper.require_power(self.root)

    def test_foreign_deployment_guard(self):
        p = self.root / "43"
        p.mkdir()
        (p / "comm").write_text("bootc\n")
        (p / "status").write_text("Uid:\t0\t0\t0\t0\n")
        (p / "cmdline").write_bytes(b"/usr/bin/bootc\0status\0--format\0json")
        helper.require_idle(self.root)
        (p / "cmdline").write_bytes(b"/usr/bin/bootc\0upgrade\0")
        with self.assertRaises(helper.Refused):
            helper.require_idle(self.root)
        (p / "comm").write_text("armada-update\n")
        with self.assertRaises(helper.Refused):
            helper.require_idle(self.root)
        (p / "comm").write_text("armada-tools-pr\n")
        (p / "cmdline").write_bytes(b"python3\0armada-tools-priv\0get-os\0")
        helper.require_idle(self.root)
        (p / "cmdline").write_bytes(b"python3\0armada-tools-priv\0channel-beta\0")
        with self.assertRaises(helper.Refused):
            helper.require_idle(self.root)

    def test_maintenance_allows_stopped_failure_but_never_pending_work(self):
        with patch.object(helper, "require_idle") as idle:
            helper.require_maintenance(STOPPED, self.root)
            failed = dict(STOPPED, ActiveState="failed", SubState="failed", Job="0")
            helper.require_maintenance(failed, self.root)
            for delta in (dict(ActiveState="activating"), dict(Job="27"), dict(MainPID="42"),
                          dict(ControlPID="7"), dict(SubState="stop-post"), dict(Job=None)):
                with self.subTest(delta=delta), self.assertRaises(helper.Refused):
                    helper.require_maintenance(dict(failed, **delta), self.root)
            request = self.root / "request"
            request.symlink_to(self.root / "missing")
            with self.assertRaises(helper.Refused):
                helper.require_maintenance(failed, self.root)
            request.unlink()
            status = self.root / "status.json"
            for raw in (b"{", b'{"state":"running"}', b'{"state":"unknown"}',
                        b'{"state":"running","state":"done"}', b"0" * 4097):
                status.write_bytes(raw)
                with self.assertRaises(helper.Refused):
                    helper.require_maintenance(failed, self.root)
            status.write_text('{"state":"failed"}')
            helper.require_maintenance(failed, self.root)
            idle.side_effect = helper.Refused("busy")
            with self.assertRaises(helper.Refused):
                helper.require_maintenance(failed, self.root)


class Service(Isolated):
    def setUp(self):
        super().setUp()
        self.current = dict(version="old", image=REPO + ":beta", checksum="a" * 64, incompatible=False)
        self.booted = dict(ostree=dict(checksum=self.current["checksum"]), image=dict(imageDigest=ACTIVE))
        self.info = dict(booted=self.current, staged=None, rollback=dict(self.current, checksum=OLD),
                         rollback_queued=False, reboot_ready=False, channel="beta",
                         repository=REPO, channels=["stable", "beta", "preview"])
        self.status = self.root / "status.json"
        self.vendor = self.root / "vendor"
        self.vendor.write_text('#!/bin/sh\n[ "$#" = 0 ] || exit 8\n'
                               '[ "$HTTPS_PROXY" = "http://[::1]:8123" ] || exit 9\n'
                               '[ "$no_proxy" = "localhost,10.0.0.0/8,::1" ] || exit 10\n'
                               'echo "proxy $HTTPS_PROXY" >&2\n'
                               'printf "10%%\\n9%%\\n62%%\\n100%%\\n"\n')
        self.vendor.chmod(0o700)
        patch.object(helper, "UPDATE", str(self.vendor)).start()

        def only_vendor(args, **kwargs):
            self.assertEqual(args, [str(self.vendor)])
            return REAL_POPEN(args, **kwargs)

        subprocess.Popen.side_effect = only_vendor
        self.local = dict(booted=self.booted, staged=None, rollbackQueued=False)
        self.deployed = dict(self.local, staged=dict(image=dict(imageDigest=TARGET,
                                                              image=dict(image=REPO + ":beta"))))
        self.power = patch.object(helper, "require_power").start()
        self.session = patch.object(helper, "require_session").start()
        self.idle = patch.object(helper, "require_idle").start()
        patch.object(helper, "runtime").start()
        self.snapshot = patch.object(helper, "summary", return_value=self.info).start()
        self.deploy = patch.object(helper, "deployment", side_effect=[self.local, self.deployed]).start()
        self.capture = patch.object(helper, "capture", side_effect=self.command).start()
        self.remote = TARGET
        self.previous_ref = "ostree-image-signed:docker://" + REPO + ":beta"
        self.state = STOPPED.copy()
        self.number = 0

    def fresh(self, request=INSTALL):
        self.number += 1
        return dict(request, id=f"{self.number:032x}")

    def command(self, *args, **kwargs):
        if args[0] == "/usr/bin/systemctl":
            return properties(self.state)
        if args[0] == "/usr/bin/skopeo":
            self.assertEqual(args[-1], "docker://" + REPO + ":beta")
            self.assertEqual(kwargs["env"]["HTTP_PROXY"], ROUTE["proxy"])
            return self.remote
        if args[0] == "/usr/bin/rpm-ostree":
            return json.dumps(dict(deployments=[
                {"booted": current, "checksum": checksum,
                 "container-image-reference-digest": ACTIVE if current else getattr(
                     self, "previous_digest", "sha256:" + "c" * 64),
                 "container-image-reference":
                 "ostree-image-signed:docker://" + REPO + ":beta" if current else self.previous_ref}
                for current, checksum in ((True, self.current["checksum"]), (False, OLD))]))
        if args == (helper.TOOLS, "channel-preview"):
            self.info["channel"] = "preview"
        elif args == (helper.TOOLS, "rollback-os", OLD):
            self.info["rollback_queued"] = True
            self.info["reboot_ready"] = True
        else:
            raise AssertionError(args)

    def perform(self, action="install", request=INSTALL):
        request = self.fresh(request)
        ack = helper.submit(action, request, "1000")
        pending = self.root / "request"
        self.assertEqual(ack, dict(accepted=True, id=request["id"], action=action,
                                   target=request[helper.TARGET[action]]))
        self.assertEqual(stat.S_IMODE(pending.stat().st_mode), 0o600)
        code = helper.worker()
        self.assertFalse(pending.exists())
        helper.finish()
        self.assertNotIn(ROUTE["proxy"], self.status.read_text())
        state = json.loads(self.status.read_bytes())
        self.assertEqual(helper.identity(state), helper.identity(ack))
        receipt = self.root / (request["id"] + ".json")
        self.assertEqual(receipt.read_bytes(), self.status.read_bytes())
        self.assertEqual(stat.S_IMODE(receipt.stat().st_mode), 0o644)
        self.assertEqual(state["state"], "done" if code == 0 else "failed")
        self.assertEqual(stat.S_IMODE(self.status.stat().st_mode), 0o644)
        return state

    def test_proxy_progress_and_postcheck(self):
        with patch.object(helper, "report", wraps=helper.report) as report:
            state = self.perform()
            self.assertEqual(state["progress"], 100)
            self.assertEqual([args.args[2] for args in report.call_args_list if len(args.args) > 2],
                             [10, 62, 100, 100])
        self.assertEqual(subprocess.Popen.call_count, 1)
        self.assertEqual(self.power.call_count, 2)

    def invoke(self, request, action="install"):
        stream = io.BytesIO(json.dumps(request).encode())
        # Only main's privilege gate is mocked. File ownership checks use the
        # real fixture owner, including for unprivileged CI runs.
        owner = os.geteuid()
        with patch.object(os, "geteuid", side_effect=[0] + [owner] * 32), patch.object(os, "umask"), \
                patch.dict(os.environ, PKEXEC_UID="1000"), patch.object(sys, "stdin", Mock(buffer=stream)), \
                patch.object(sys, "argv", ["helper", action]), patch("builtins.print") as output:
            self.assertEqual(helper.main(), 0)
        return json.loads(output.call_args.args[0])

    def test_client_exits_before_worker_and_first_read_is_final(self):
        self.assertEqual(self.invoke(dict(INSTALL, id="bad")), {"error": "invalid"})
        self.assertFalse((self.root / "request").exists())
        self.invoke(INSTALL)  # Drop the reply. No client remains.
        self.assertEqual(helper.worker(), 0)
        self.assertEqual(self.invoke(INSTALL), dict(accepted=True, id=INSTALL["id"],
                                                   action="install", target=TARGET))
        self.assertEqual(self.invoke(dict(INSTALL, target="sha256:" + "9" * 64)), {"error": "invalid"})
        with self.assertRaisesRegex(helper.Refused, "invalid"):
            helper.submit("rollback", dict(BASE, checksum=OLD), "1000")
        self.assertFalse((self.root / "request").exists())
        first = self.status.read_bytes()
        self.assertEqual(json.loads(first)["state"], "done")
        later = self.perform("channel", dict(BASE, value="preview"))
        self.assertNotEqual(later["id"], BASE["id"])
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertEqual((self.root / (BASE["id"] + ".json")).read_bytes(), first)
        self.assertEqual(json.loads(self.status.read_bytes()), later)
        self.assertEqual(subprocess.Popen.call_count, 1)

    def test_full_history_preserves_results_and_refuses_new_work(self):
        with patch.object(helper, "MAX_RESULTS", 1):
            self.invoke(INSTALL)
            self.assertEqual(helper.worker(), 0)
            self.assertTrue(self.invoke(INSTALL)["accepted"])
            self.assertEqual(self.invoke(self.fresh()), {"error": "limit"})
            self.assertFalse((self.root / "request").exists())
            self.assertEqual(subprocess.Popen.call_count, 1)

    def test_timeout_before_worker_never_reissues_the_request(self):
        def timeout(*args, **kwargs):
            if args[1] == "start":
                self.state["Job"] = "73"
                raise helper.Refused("failed")
            return self.command(*args, **kwargs)

        self.capture.side_effect = timeout
        self.assertEqual(self.invoke(INSTALL), {"error": "unconfirmed"})
        pending = self.root / "request"
        original = pending.read_bytes()
        self.assertEqual(self.invoke(INSTALL), {"error": "unconfirmed"})
        self.assertEqual(self.invoke(self.fresh()), {"error": "busy"})
        self.assertEqual(pending.read_bytes(), original)
        self.assertFalse(self.status.exists())
        self.assertEqual(helper.worker(), 0)
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertEqual(subprocess.Popen.call_count, 1)

    def test_timeout_after_fast_completion_returns_matching_receipt(self):
        def timeout(*args, **kwargs):
            if args[1] == "start":
                # Simulate an older worker which did not take the claim lock.
                pending = self.root / "request"
                helper.report(json.loads(pending.read_bytes()), "done", 100)
                pending.unlink()
                raise helper.Refused("failed")
            return self.command(*args, **kwargs)

        self.capture.side_effect = timeout
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertEqual(json.loads(self.status.read_bytes())["state"], "done")
        subprocess.Popen.assert_not_called()

    def test_stopped_before_claim_preserves_interruption_for_recheck(self):
        def timeout(*args, **kwargs):
            if args[1] == "start":
                self.state.update(ActiveState="failed", SubState="failed")
                raise helper.Refused("failed")
            return self.command(*args, **kwargs)

        self.capture.side_effect = timeout
        self.assertEqual(self.invoke(INSTALL), {"error": "unconfirmed"})
        with patch.object(time, "monotonic", return_value=float("inf")):
            self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertFalse((self.root / "request").exists())
        self.assertEqual(json.loads(self.status.read_bytes())["error"], "interrupted")
        subprocess.Popen.assert_not_called()

    def orphan(self):
        publish = helper.publish

        def crash(*args, **kwargs):
            publish(*args, **kwargs)
            raise SystemExit()

        with patch.object(helper, "publish", side_effect=crash), self.assertRaises(SystemExit):
            self.invoke(INSTALL)
        self.assertNotIn("start", [call.args[1] for call in self.capture.call_args_list])
        return self.root / "request"

    def test_orphan_only_reconciled_for_current_owner_after_expiry(self):
        path = self.orphan()
        raw = path.read_bytes()
        request = dict(id=BASE["id"])
        self.assertEqual(self.invoke(request, "--reconcile"), dict(error="busy"))
        self.assertEqual(self.invoke(INSTALL, "--reconcile"), dict(error="invalid"))
        with patch.object(time, "monotonic", return_value=json.loads(raw)["expires"] + 1):
            self.assertEqual(self.invoke(dict(id="b" * 32), "--reconcile"), dict(error="busy"))
            with self.assertRaisesRegex(helper.Refused, "busy"):
                helper.submit("--reconcile", request, "1001")
            with (self.root / "lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                self.assertEqual(self.invoke(request, "--reconcile"), dict(error="busy"))
            for change in (dict(Job="23"), dict(ControlPID="8"), dict(MainPID="43"),
                           dict(ActiveState="activating"), dict(SubState="stop-post")):
                with patch.dict(self.state, change):
                    self.assertEqual(self.invoke(request, "--reconcile"), dict(error="busy"))
            with patch.object(helper, "require_idle", side_effect=helper.Refused("busy")):
                self.assertEqual(self.invoke(request, "--reconcile"), dict(error="busy"))
            self.status.write_bytes(b'{"state":"running"}')
            self.assertEqual(self.invoke(request, "--reconcile"), dict(error="busy"))
            self.status.unlink()
            self.assertEqual(path.read_bytes(), raw)
            self.assertEqual(self.invoke(request, "--reconcile"), dict(request, reconciled=True))
        self.assertFalse(path.exists())
        self.assertEqual(json.loads(self.status.read_bytes())["error"], "interrupted")
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertNotIn("start", [call.args[1] for call in self.capture.call_args_list])
        subprocess.Popen.assert_not_called()

    def test_maintenance_can_retire_verified_legacy_request_without_executing_it(self):
        path = self.orphan()
        old = json.loads(path.read_bytes())
        del old["target"], old["request"]["id"]
        path.write_text(json.dumps(old))
        with self.assertRaises(helper.Refused):
            helper.worker()
        with patch.object(time, "monotonic", return_value=old["expires"] + 1):
            with (self.root / "lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                helper.require_maintenance(STOPPED, self.root)
        self.assertFalse(path.exists())
        result = json.loads(self.status.read_bytes())
        self.assertEqual(result["target"], TARGET)
        self.assertEqual(result["error"], "interrupted")
        subprocess.Popen.assert_not_called()

    def test_new_operation_does_not_silently_replace_orphan(self):
        path = self.orphan()
        original = json.loads(path.read_bytes())
        with patch.object(time, "monotonic", return_value=original["expires"] + 1):
            for invalid in (dict(expires="1"), dict(target=ACTIVE), dict(extra="untrusted")):
                path.write_text(json.dumps(dict(original, **invalid)))
                self.assertEqual(self.invoke(self.fresh()), dict(error="busy"))
                self.assertTrue(path.exists())
                self.assertFalse(self.status.exists())
            path.write_text(json.dumps(original))
            self.assertEqual(self.invoke(self.fresh()), dict(error="busy"))
        self.assertFalse(path.exists())
        self.assertEqual(json.loads(self.status.read_bytes())["id"], BASE["id"])
        subprocess.Popen.assert_not_called()
        self.assertEqual(self.perform()["state"], "done")

    def test_only_trusted_default_dropin_allowed_at_both_entry_points(self):
        default = str(helper.VENDOR_DROP)
        real = Path.lstat
        with patch.object(Path, "lstat", autospec=True) as inspect:
            def view(path):
                if path != helper.VENDOR_DROP and path not in helper.VENDOR_DROP.parents:
                    return real(path)
                return Mock(st_mode=0o100644 if path == helper.VENDOR_DROP else 0o40755,
                            st_uid=0, st_size=128)

            inspect.side_effect = view
            self.assertTrue(helper.trusted_dropins(default))
            for bad in (dict(st_uid=1000), dict(st_mode=0o100666), dict(st_size=0), dict(st_mode=0o120777)):
                invalid = view(helper.VENDOR_DROP)
                for key, value in bad.items():
                    setattr(invalid, key, value)
                inspect.side_effect = lambda path: invalid if path == helper.VENDOR_DROP else view(path)
                self.assertFalse(helper.trusted_dropins(default))
            inspect.side_effect = view
            for drops in (default, default + " /etc/unknown.conf"):
                self.state["DropInPaths"] = drops
                with patch.object(installer, "systemctl", return_value=properties(self.state).encode()):
                    if drops == default:
                        self.assertEqual(helper.unit_state(), self.state)
                        self.assertEqual(installer.require_maintenance(vars(helper), base=self.root), self.state)
                    else:
                        with self.assertRaises(helper.Refused):
                            helper.unit_state()
                        with self.assertRaises(RuntimeError):
                            installer.require_maintenance(vars(helper), base=self.root)

    def test_killed_after_vendor_exit_cannot_be_attributed_from_external_state(self):
        self.invoke(INSTALL)
        with patch.object(helper, "deployment", side_effect=[self.local, SystemExit()]), \
                self.assertRaises(SystemExit):
            helper.worker()
        self.assertEqual(json.loads(self.status.read_bytes())["state"], "running")
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertEqual(self.invoke(self.fresh()), {"error": "busy"})
        self.info["staged"] = self.deployed["staged"]
        helper.finish()
        self.assertEqual(json.loads(self.status.read_bytes())["error"], "interrupted")
        self.assertEqual(self.perform()["error"], "busy")
        self.assertEqual(subprocess.Popen.call_count, 1)

    def interrupt_snapshot(self, *, twice=False):
        self.invoke(INSTALL)
        write = helper.publish

        def cut(name, data, *args, **kwargs):
            if name == "status.json" and data["state"] != "running":
                raise OSError("process interrupted")
            return write(name, data, *args, **kwargs)

        with patch.object(helper, "publish", side_effect=cut):
            with self.assertRaises(OSError):
                helper.worker()
            if twice:
                with self.assertRaises(OSError):
                    helper.finish()
        self.assertEqual(json.loads(self.status.read_bytes())["state"], "running")
        self.assertFalse((self.root / "request").exists())
        return helper.result_path(INSTALL)

    def test_exclusive_receipt_is_single_link_even_without_final_cleanup(self):
        item = dict(INSTALL, action="install")
        result = helper.result_path(item)
        # Simulate process death immediately after publication. A second link
        # to a temporary name would make the durable receipt unreadable.
        with patch.object(Path, "unlink"):
            helper.report(item, "done")
        self.assertEqual(result.stat().st_nlink, 1)
        original = result.read_bytes()
        with self.assertRaises(FileExistsError):
            helper.report(item, "failed")
        self.assertEqual(result.read_bytes(), original)

    def test_stop_post_recovers_interrupted_snapshot_write(self):
        self.interrupt_snapshot()
        helper.finish()
        helper.finish()
        self.assertEqual(json.loads(self.status.read_bytes())["state"], "done")
        self.assertEqual(subprocess.Popen.call_count, 1)

    def test_locked_maintenance_recovers_after_worker_and_stop_post_interruption(self):
        result = self.interrupt_snapshot(twice=True)
        terminal = result.read_bytes()
        self.assertEqual(json.loads(terminal)["state"], "done")
        with (self.root / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with patch.object(installer, "systemctl", return_value=properties(STOPPED).encode()):
                installer.require_maintenance(vars(helper), base=self.root)
        self.assertEqual(self.status.read_bytes(), terminal)
        self.assertEqual(result.read_bytes(), terminal)
        self.assertTrue(self.invoke(INSTALL)["accepted"])
        self.assertEqual(subprocess.Popen.call_count, 1)

    def test_failed_receipt_restores_only_after_idle_and_exact_match(self):
        self.remote = ACTIVE
        result = self.interrupt_snapshot(twice=True)
        running = self.status.read_bytes()
        terminal = result.read_bytes()
        self.assertEqual(json.loads(terminal)["error"], "changed")
        stopped = dict(STOPPED, ActiveState="failed", SubState="failed")

        def blocked(**delta):
            with self.assertRaisesRegex(helper.Refused, "busy"):
                helper.require_maintenance(dict(stopped, **delta), self.root)
            self.assertEqual(self.status.read_bytes(), running)

        with (self.root / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for delta in (dict(Job="1"), dict(MainPID="4"), dict(ControlPID="5"),
                          dict(ActiveState="active", SubState="running")):
                blocked(**delta)
            with patch.object(helper, "require_idle", side_effect=helper.Refused("busy")):
                blocked()
            pending = self.root / "request"
            pending.write_text("{}")
            blocked()
            pending.unlink()
            result.unlink()
            blocked()
            for delta in (dict(id="b" * 32), dict(action="channel"), dict(target=ACTIVE),
                          dict(state="running"), dict(state="done"), dict(extra="private")):
                result.write_text(json.dumps(dict(json.loads(terminal), **delta)))
                blocked()
            result.write_bytes(terminal)
            helper.require_maintenance(stopped, self.root)
        self.assertEqual(self.status.read_bytes(), terminal)
        subprocess.Popen.assert_not_called()

    def test_network_failure_retained_then_fresh_confirmation(self):
        def offline(*args, **kwargs):
            if args[0] == "/usr/bin/skopeo":
                raise helper.Refused("network")
            return self.command(*args, **kwargs)

        self.capture.side_effect = offline
        failed = self.perform()
        self.assertEqual(failed["error"], "network")
        self.capture.side_effect = self.command
        self.assertTrue(self.invoke(dict(INSTALL, id=failed["id"]))["accepted"])
        subprocess.Popen.assert_not_called()
        self.assertEqual(self.perform()["state"], "done")
        self.assertEqual(subprocess.Popen.call_count, 1)

    def test_no_takeover_of_a_foreign_unit_or_competing_updater(self):
        for delta in (dict(LoadState="not-found"), dict(DropInPaths="/etc/override"),
                      dict(FragmentPath="/etc/other")):
            self.state = dict(STOPPED, **delta)
            self.assertEqual(self.invoke(INSTALL), {"error": "unsupported"})
        self.state = STOPPED.copy()
        self.idle.side_effect = [None, None, None, helper.Refused("busy")]
        self.assertEqual(self.perform()["error"], "busy")
        subprocess.Popen.assert_not_called()

    def test_external_change_after_command_invalidates_rollback_or_channel(self):
        self.snapshot.side_effect = [self.info, dict(self.info, rollback_queued=True, reboot_ready=True,
                                                   rollback=dict(self.current, checksum="f" * 64))]
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "changed")
        self.info.update(rollback_queued=False, reboot_ready=False)
        self.deploy.side_effect = [self.local]
        self.snapshot.side_effect = [self.info, dict(self.info, channel="preview", staged=self.current)]
        self.assertEqual(self.perform("channel", dict(BASE, value="preview"))["error"], "changed")

    def test_busy_and_changed(self):
        self.info["staged"] = self.current
        self.assertEqual(self.perform()["error"], "busy")
        subprocess.Popen.assert_not_called()

    def test_channel_change_is_local(self):
        self.assertEqual(self.perform("channel", dict(BASE, value="preview"))["state"], "done")
        self.power.assert_not_called()
        self.assertEqual(self.info["channel"], "preview")

    def test_verified_rollback_only(self):
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["state"], "done")
        self.assertTrue(self.info["rollback_queued"])

    def test_rollback_without_image_identity(self):
        self.previous_digest = None
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "unsupported")
        self.assertFalse(self.info["rollback_queued"])

    def test_replaced_rollback_target(self):
        self.info["rollback"]["checksum"] = "f" * 64
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "changed")
        self.assertFalse(self.info["rollback_queued"])

    def test_unknown_prior_repository(self):
        self.info["rollback"]["image"] = "example.com/untrusted:beta"
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "unsupported")
        self.assertFalse(self.info["rollback_queued"])

    def test_unsigned_previous_deployment(self):
        self.previous_ref = "ostree-unverified-registry:" + REPO + ":beta"
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "unsupported")
        self.assertFalse(self.info["rollback_queued"])

    def test_unsupported_previous_channel(self):
        self.info["rollback"]["image"] = REPO + ":custom"
        self.previous_ref = "ostree-image-signed:docker://" + REPO + ":custom"
        self.assertEqual(self.perform("rollback", dict(BASE, checksum=OLD))["error"], "unsupported")
        self.assertFalse(self.info["rollback_queued"])

    def test_changed_booted_or_remote_image(self):
        self.remote = ACTIVE
        self.assertEqual(self.perform()["error"], "changed")
        self.remote = TARGET
        self.booted["image"]["imageDigest"] = TARGET
        self.assertEqual(self.perform()["error"], "changed")
        subprocess.Popen.assert_not_called()

    def test_race_with_republished_tag_after_start(self):
        self.deployed["staged"]["image"]["imageDigest"] = ACTIVE
        self.assertEqual(self.perform()["error"], "changed")

    def test_hook_storage_failure(self):
        self.vendor.write_text("#!/bin/sh\necho 'armada-update: update does not fit: ...' >&2\nexit 7\n")
        self.assertEqual(self.perform()["error"], "storage")

    def test_serialized_submit_and_recovery(self):
        self.state["ActiveState"] = "activating"
        with self.assertRaisesRegex(helper.Refused, "busy"):
            helper.submit("install", INSTALL, "1000")
        self.state["ActiveState"] = "inactive"
        with (self.root / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(helper.Refused, "busy"):
                helper.submit("install", INSTALL, "1000")
        helper.submit("install", self.fresh(), "1000")
        helper.finish()
        self.assertEqual(json.loads(self.status.read_text())["error"], "interrupted")
        self.assertFalse((self.root / "request").exists())
        helper.submit("install", self.fresh(), "1000")
        with patch.object(time, "monotonic", return_value=float("inf")):
            self.assertEqual(helper.worker(), 1)
        self.assertEqual(json.loads(self.status.read_text())["error"], "interrupted")
        self.assertEqual(self.perform()["state"], "done")


class Installation(Isolated):
    def setUp(self):
        super().setUp()
        self.data = Path(helper.__file__).read_bytes()
        for name in ("HELPER", "UNIT", "RULE"):
            patch.object(installer, name, self.root / getattr(installer, name).name).start()
        self.reload = patch.object(installer, "systemctl").start()
        self.idle = patch.object(helper, "require_idle").start()
        patch.object(installer, "RUNTIME", self.root).start()
        self.reload.return_value = properties(dict(STOPPED, LoadState="not-found", FragmentPath="")).encode()

    def test_reviewed_source_only(self):
        digest = hashlib.sha256(self.data).hexdigest()
        self.assertEqual(installer.read_source(Path(helper.__file__), digest), self.data)
        with self.assertRaises(RuntimeError):
            installer.read_source(Path(helper.__file__), "0" * 64)
        installer.HELPER.symlink_to(self.root / "other")
        with self.assertRaises(RuntimeError):
            installer.change(True, self.data, vars(helper))
        self.assertTrue(installer.HELPER.is_symlink())

    def test_installer_reuses_maintenance_guard_for_install_and_removal(self):
        unit = installer.UNIT
        failed = dict(STOPPED, FragmentPath=str(unit), ActiveState="failed", SubState="failed")
        missing = dict(STOPPED, FragmentPath="", LoadState="not-found")
        with patch.object(helper, "require_idle"):
            for state in (failed, missing):
                self.reload.return_value = properties(state).encode()
                self.assertEqual(installer.require_maintenance(vars(helper), unit, self.root), state)
            for delta in (dict(Job="1"), dict(ControlPID="2"), dict(DropInPaths="foreign"),
                          dict(FragmentPath="/untrusted"), dict(LoadState="error")):
                self.reload.return_value = properties(dict(failed, **delta)).encode()
                with self.assertRaises(RuntimeError):
                    installer.require_maintenance(vars(helper), unit, self.root)
            self.reload.return_value = properties(failed).encode()
            (self.root / "request").touch()
            with self.assertRaisesRegex(RuntimeError, "busy"):
                installer.require_maintenance(vars(helper), unit, self.root)

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_rollback_on_reload_failure(self):
        self.reload.side_effect = [self.reload.return_value] * 2 + [
            RuntimeError("reload"), self.reload.return_value, b""]
        with self.assertRaises(RuntimeError):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(list(self.root.iterdir()), [])
        self.assertEqual(self.reload.call_args.args, ("daemon-reload",))

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_vendor_activity_before_reload_restores_files_without_reloading(self):
        self.idle.side_effect = [None, helper.Refused("busy"), None]
        with self.assertRaisesRegex(RuntimeError, "busy"):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(list(self.root.iterdir()), [])
        self.assertNotIn(("daemon-reload",), [call.args for call in self.reload.call_args_list])

    def unit_state(self, *args):
        if args[0] == "show" and installer.UNIT.exists():
            return properties(dict(STOPPED, FragmentPath=str(installer.UNIT))).encode()
        return self.reload.return_value

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_files_changed_during_maintenance_are_preserved(self):
        def competing_install():
            installer.HELPER.write_bytes(b"another installer")
            installer.HELPER.chmod(0o755)

        self.reload.side_effect = self.unit_state
        self.idle.side_effect = competing_install
        with self.assertRaisesRegex(RuntimeError, "changed"):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(installer.HELPER.read_bytes(), b"another installer")
        self.assertFalse(installer.UNIT.exists())
        installer.HELPER.unlink()
        self.idle.side_effect = None
        installer.change(True, self.data, vars(helper))
        with tempfile.NamedTemporaryFile(dir=self.root, delete=False) as temp:
            temp.write(installer.POLICY)
        copy = Path(temp.name)
        copy.chmod(0o644)
        self.idle.side_effect = lambda: copy.replace(installer.RULE)
        with self.assertRaisesRegex(RuntimeError, "changed"):
            installer.change(False, self.data, vars(helper))
        self.assertEqual(installer.RULE.read_bytes(), installer.POLICY)

    def test_atomic_add_refuses_a_racing_file(self):
        link = os.link

        def race(source, target):
            target.write_bytes(b"another installer")
            return link(source, target)

        with patch.object(os, "link", side_effect=race), self.assertRaises(FileExistsError):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(installer.HELPER.read_bytes(), b"another installer")

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_reload_must_confirm_unit_and_restored_files(self):
        for state in (self.reload.return_value, properties(dict(STOPPED, FragmentPath=str(installer.UNIT),
                                                               DropInPaths="/etc/foreign")).encode()):
            self.reload.side_effect = [self.reload.return_value] * 2 + [b"", state, self.reload.return_value, b""]
            with self.assertRaises(RuntimeError):
                installer.change(True, self.data, vars(helper))
            self.assertEqual(list(self.root.iterdir()), [])

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_late_job_blocks_even_compensating_writes(self):
        busy = properties(dict(STOPPED, FragmentPath=str(installer.UNIT), Job="42")).encode()
        self.reload.side_effect = [self.reload.return_value] * 2 + [b"", busy, busy]
        with self.assertRaisesRegex(RuntimeError, "rollback blocked"):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(installer.HELPER.read_bytes(), self.data)
        self.assertEqual(installer.UNIT.read_bytes(), installer.SERVICE)
        self.assertEqual(installer.RULE.read_bytes(), installer.POLICY)

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_compensation_never_removes_external_replacement(self):
        def replace_on_reload(*args):
            if args[0] == "daemon-reload":
                installer.HELPER.write_bytes(b"external change")
            return self.unit_state(*args)

        self.reload.side_effect = replace_on_reload
        with self.assertRaisesRegex(RuntimeError, "incomplete rollback"):
            installer.change(True, self.data, vars(helper))
        self.assertEqual(installer.HELPER.read_bytes(), b"external change")
        self.assertFalse(installer.RULE.exists())
        self.assertFalse(installer.UNIT.exists())

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_idempotent_install_and_guarded_removal(self):
        self.reload.side_effect = self.unit_state
        installer.change(True, self.data, vars(helper))
        installer.change(True, self.data, vars(helper))
        installer.RULE.write_bytes(b"changed\n")
        with self.assertRaises(RuntimeError):
            installer.change(False, self.data, vars(helper))
        self.assertEqual(installer.HELPER.read_bytes(), self.data)
        installer.RULE.write_bytes(installer.POLICY)
        installer.change(False, self.data, vars(helper))
        self.assertFalse(list(self.root.iterdir()))


if __name__ == "__main__":
    unittest.main()
