#!/usr/bin/python3
"""No system bus, network, real installer, writable system paths or privileged commands."""
import fcntl
import hashlib
import importlib.machinery
import importlib.util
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
BASE = dict(booted=ACTIVE, channel="beta", repository=REPO)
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
    def test_reject_extra_parameters_sources_and_untrusted_strings(self):
        helper.validate("install", INSTALL)
        helper.validate("channel", dict(BASE, value="preview"))
        helper.validate("rollback", dict(BASE, checksum=OLD))
        for changes in (dict(override="--help"), dict(repository=REPO + ".evil"), dict(channel="main"),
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
        self.deployed = dict(staged=dict(image=dict(imageDigest=TARGET, image=dict(image=REPO + ":beta"))))
        self.power = patch.object(helper, "require_power").start()
        self.session = patch.object(helper, "require_session").start()
        patch.object(helper, "require_idle").start()
        patch.object(helper, "runtime").start()
        self.snapshot = patch.object(helper, "summary", return_value=self.info).start()
        self.deploy = patch.object(helper, "deployment", side_effect=[self.local, self.deployed]).start()
        self.capture = patch.object(helper, "capture", side_effect=self.command).start()
        self.remote = TARGET
        self.previous_ref = "ostree-image-signed:docker://" + REPO + ":beta"
        self.state = "inactive"

    def command(self, *args, **kwargs):
        if args[0] == "/usr/bin/systemctl":
            return self.state
        if args[0] == "/usr/bin/skopeo":
            self.assertEqual(args[-1], "docker://" + REPO + ":beta")
            self.assertEqual(kwargs["env"]["HTTP_PROXY"], ROUTE["proxy"])
            return self.remote
        if args[0] == "/usr/bin/rpm-ostree":
            return json.dumps(dict(deployments=[
                {"booted": current, "checksum": checksum,
                 "container-image-reference-digest": getattr(self, "previous_digest", "sha256:" + "c" * 64),
                 "container-image-reference":
                 "ostree-image-signed:docker://" + REPO + ":beta" if current else self.previous_ref}
                for current, checksum in ((True, self.current["checksum"]), (False, OLD))]))
        if args == (helper.TOOLS, "channel-preview"):
            self.info["channel"] = "preview"
        elif args == (helper.TOOLS, "rollback-os", OLD):
            self.info["rollback_queued"] = True
        else:
            raise AssertionError(args)

    def perform(self, action="install", request=INSTALL):
        ack = helper.submit(action, request, "1000")
        pending = self.root / "request"
        self.assertTrue(ack["accepted"])
        self.assertEqual(stat.S_IMODE(pending.stat().st_mode), 0o600)
        code = helper.worker()
        self.assertFalse(pending.exists())
        helper.finish()
        self.assertNotIn(ROUTE["proxy"], self.status.read_text())
        state = json.loads(self.status.read_bytes())
        self.assertEqual(state["id"], ack["id"])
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
        self.state = "activating"
        with self.assertRaisesRegex(helper.Refused, "busy"):
            helper.submit("install", INSTALL, "1000")
        self.state = "inactive"
        with (self.root / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with self.assertRaisesRegex(helper.Refused, "busy"):
                helper.submit("install", INSTALL, "1000")
        helper.submit("install", INSTALL, "1000")
        helper.finish()
        self.assertEqual(json.loads(self.status.read_text())["error"], "interrupted")
        self.assertFalse((self.root / "request").exists())
        helper.submit("install", INSTALL, "1000")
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

    def test_reviewed_source_only(self):
        digest = hashlib.sha256(self.data).hexdigest()
        self.assertEqual(installer.read_source(Path(helper.__file__), digest), self.data)
        with self.assertRaises(RuntimeError):
            installer.read_source(Path(helper.__file__), "0" * 64)
        installer.HELPER.symlink_to(self.root / "other")
        with self.assertRaises(RuntimeError):
            installer.change(True, self.data)
        self.assertTrue(installer.HELPER.is_symlink())

    def test_rollback_on_reload_failure(self):
        self.reload.side_effect = [RuntimeError("reload"), b""]
        with self.assertRaises(RuntimeError):
            installer.change(True, self.data)
        self.assertEqual(list(self.root.iterdir()), [])

    @unittest.skipUnless(os.geteuid() == 0, "trusted root ownership fixture")
    def test_idempotent_install_and_guarded_removal(self):
        installer.change(True, self.data)
        installer.change(True, self.data)
        installer.RULE.write_bytes(b"changed\n")
        with self.assertRaises(RuntimeError):
            installer.change(False, self.data)
        self.assertEqual(installer.HELPER.read_bytes(), self.data)
        installer.RULE.write_bytes(installer.POLICY)
        installer.change(False, self.data)
        self.assertFalse(list(self.root.iterdir()))


if __name__ == "__main__":
    unittest.main()
