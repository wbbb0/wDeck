"""Disposable private trees; no host bus, policy, service, or system installation."""
from contextlib import ExitStack, contextmanager
import dataclasses
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_format as fixtures
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[2]
SYSTEM = ROOT / "platform/armada/system"
sys.path.insert(0, str(SYSTEM))
import armada_adapter
import components as c
import material
sys.path.pop(0)

API = fixtures.API
NAME = "armada-update"
BOARD = "ayaneo,pocketds"
KEY = "system/armada-update/"
OWNER = c.Peer(":1.23", 1000, 120, 51, "c1")
AUTH = c.Peer(":1.24", 1000, 121, 53, "c1")
HELPER = runpy.run_path(str(ROOT / "tools/install-update-helper.py"))
WORKER = runpy.run_path(str(ROOT / "platform/armada/update-helper"))


class Loss(BaseException):
    """Interrupt after a durable write without invoking normal error handling."""


class Adapter:
    def __init__(self, root):
        self.targets = {key: (root / path.name, mode)
                        for key, (path, mode) in armada_adapter.targets.items()}
        self.locked = self.online = self.fail = self.busy = False
        self.seen = []
        self.during = lambda: None

    def validate(self, files):
        with patch.object(armada_adapter, "_trusted", return_value=(HELPER, {})):
            armada_adapter.validate(files)

    @contextmanager
    def guard(self):
        if self.busy:
            raise RuntimeError()
        self.locked = True
        try:
            yield
        finally:
            self.locked = False

    def snapshot(self):
        assert self.locked
        return dict(active=self.online)

    def before_publish(self):
        assert self.locked
        if self.busy:
            raise RuntimeError("service busy")

    def activate(self, before, enabled):
        assert self.locked
        self.seen.append(enabled)
        self.online = enabled
        self.during()
        if self.fail:
            raise RuntimeError()

    def restore(self, before):
        assert self.locked
        self.online = before["active"]


class Fixture(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        fixture = fixtures.Format()
        fixture.setUp()
        cls.addClassCleanup(fixture.doCleanups)
        fixture.tree("aarch64", components=True)
        key = fixture.base / "synthetic"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
        public = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout"])
        cls.trust = dict(key=API["key_bytes"](public), source=API["GITHUB_RELEASES"],
                         channel="stable", target=API["TARGETS"]["aarch64"], legacy={})
        cls.releases = {}
        for serial, label in [(1, "A"), (2, "B"), (2, "C"), (3, "policy"), (4, "expired")]:
            tree = fixture.root
            (tree / (KEY + "update-helper")).write_bytes(
                b"#!/usr/bin/python3 -IBS\n# " + label.encode() + b"\nraise AssertionError()\n")
            (tree / (KEY + "service")).write_bytes(HELPER["SERVICE"])
            (tree / (KEY + "policy.rules")).write_bytes(b"changed" if label == "policy" else HELPER["POLICY"])
            (tree / "SHA256SUMS").unlink()
            (tree / fixtures.INSTALL["LAYOUT"]).unlink()
            fixtures.INSTALL["write_layout"](tree, cls.trust["target"])
            fixtures.seal(tree)
            fixture.pack()
            doc = fixtures.SIGN["make_index"](fixture.archive, channel="stable", serial=serial,
                                              valid_days=1, now=1 if label == "expired" else int(c.time.time()))
            raw = API["encode"](doc)
            source = fixture.base / "release"
            source.write_bytes(raw)
            sig = subprocess.check_output(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", source])
            cls.releases[label] = [raw, sig, fixture.archive.read_bytes()]

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.system = self.root / "system"
        self.system.mkdir()
        self.addCleanup(patch.stopall)
        def isolated(path):
            self.assertEqual(path, self.system)
        patch.object(c, "private_directory", isolated).start()
        self.adapter = Adapter(self.system)
        self.material = material.Material(API, dict(self.trust), self.root, {NAME: self.adapter})
        self.authority = Mock()
        self.authority.peer.side_effect = {OWNER.sender: OWNER, AUTH.sender: AUTH}.__getitem__
        self.request = self.authority.challenge.return_value
        self.request.check.return_value = c.ACCEPTED
        self.request.sender = AUTH.sender
        API["save"](self.root / "state.json", c.initial(self.material, BOARD))
        self.restart()

    def restart(self):
        self.service = c.Components(self.material, lambda: BOARD, self.authority)

    @contextmanager
    def descriptors(self, label):
        with ExitStack() as stack:
            fds = []
            for i, data in enumerate(self.releases[label] if label else []):
                path = self.root / str(i)
                path.write_bytes(data)
                fds.append(stack.enter_context(path.open("rb")).fileno())
            yield fds

    def reserve(self, action="install", label="A"):
        with self.descriptors(label) as fds:
            return self.service.reserve(OWNER, action, [NAME], fds)

    def apply(self, action="install", label="A", code=c.COMPLETE):
        key = self.reserve(action, label)
        self.assertEqual(self.service.apply(AUTH, *key), code)
        self.assertEqual(self.service.status(OWNER, *key), code)
        return key

    def status(self):
        return self.service.inventory()["components"][NAME]["status"]


class Backend(Fixture):
    def test_entire_lifecycle_with_distinct_auth_and_immutable_copy(self):
        self.assertEqual(self.status(), "absent")
        key = self.reserve()
        (self.root / "2").write_bytes(b"changed by owner after reserve")
        self.assertEqual(self.service.apply(AUTH, *key), c.COMPLETE)
        self.assertEqual(self.service.apply(AUTH, *key), c.COMPLETE)
        self.assertEqual(self.service.cancel(OWNER, *key), c.COMPLETE)
        self.authority.challenge.assert_called_once_with(AUTH.sender, *key)
        self.assertEqual(self.status(), "enabled")
        before = self.service._files(NAME)
        self.apply("update", "B")
        self.assertNotEqual(self.service._files(NAME), before)
        self.apply("restore", None)
        self.assertEqual(self.service._files(NAME), before)
        self.apply("disable", None)
        self.assertFalse(self.adapter.online)
        self.assertEqual(self.status(), "absent")
        self.apply("restore", None)
        self.assertTrue(self.adapter.online)
        self.assertEqual(self.service._files(NAME), before)
        self.restart()
        self.assertEqual(self.service.status(AUTH, *key), c.COMPLETE)
        self.assertEqual(self.service._load()["high"], 2)
        for version in ("A", "C"):
            with self.assertRaisesRegex(RuntimeError, "older"):
                self.reserve("update", version)

    def test_cancel_denied_unavailable_timeout_and_owner_change(self):
        for verdict in (c.CANCELLED, c.DENIED, c.DESKTOP, c.UNKNOWN):
            self.request.check.return_value = verdict
            self.apply(code=verdict or c.FAILED)
        self.request.check.return_value = c.ACCEPTED
        key = self.reserve()
        self.assertEqual(self.service.status(dataclasses.replace(AUTH, uid=999), *key), c.UNKNOWN)
        self.assertEqual(self.service.apply(AUTH, key[0], "e" * 64), c.UNKNOWN)
        with self.assertRaises(RuntimeError):
            self.service.apply(dataclasses.replace(AUTH, login="c2"), *key)
        self.service.expire(OWNER.sender)
        self.assertEqual(self.service.apply(AUTH, *key), c.CANCELLED)
        key = self.reserve()
        with patch.object(c.time, "monotonic", return_value=1e20):
            self.service.expire()
        self.assertEqual(self.service.status(OWNER, *key), c.CANCELLED)
        key = self.reserve()
        self.authority.peer.side_effect = lambda _: dataclasses.replace(AUTH, birth=102)
        self.assertEqual(self.service.apply(AUTH, *key), c.FAILED)
        self.assertEqual(self.status(), "absent")

    def test_cancel_race_and_irreversible_boundary(self):
        key = self.reserve()
        with self.assertRaisesRegex(RuntimeError, "busy"):
            self.reserve()
        hold, entered = threading.Event(), threading.Event()
        def delayed():
            entered.set()
            self.assertTrue(hold.wait(3))
            return c.ACCEPTED
        self.request.check.side_effect = delayed
        result = []
        task = threading.Thread(target=lambda: result.append(self.service.apply(AUTH, *key)))
        task.start()
        self.assertTrue(entered.wait(3))
        self.assertEqual(self.service.apply(AUTH, *key), c.VERIFYING)
        self.assertEqual(self.service.cancel(AUTH, *key), c.CANCELLED)
        self.request.cancel.assert_called_once()
        hold.set()
        task.join(4)
        self.assertEqual(result, [c.CANCELLED])
        self.assertEqual(self.status(), "absent")
        key = self.reserve()
        self.adapter.during = lambda: result.append(self.service.cancel(AUTH, *key))
        self.assertEqual(self.service.apply(AUTH, *key), c.COMPLETE)
        self.assertEqual(result[-1], c.ACCEPTED)

    def test_signature_expiry_size_policy_integrity_and_storage(self):
        for label in ("expired", "policy"):
            with self.assertRaises((RuntimeError, API["Failure"])):
                self.reserve(label=label)
        for index in range(3):
            with self.descriptors("A") as fds:
                (self.root / str(index)).write_bytes(b"x" * 64)
                with self.assertRaises((RuntimeError, API["Failure"])):
                    self.service.reserve(OWNER, "install", [NAME], fds)
        with patch.dict(API, check_space=Mock(side_effect=OSError(28, "full"))), self.assertRaises(OSError):
            self.reserve()
        with self.descriptors("A") as fds, (self.root / "2").open("r+b") as stream:
            with self.assertRaises(RuntimeError):
                self.service.reserve(OWNER, "install", [NAME], fds[:2] + [stream.fileno()])
            for action, groups in (("shell", [NAME]), ("install", []), ("install", ["../power"]),
                                   ("install", ["power"]), ("install", [NAME, NAME])):
                with self.assertRaises(RuntimeError):
                    self.service.reserve(OWNER, action, groups, fds)
        self.assertFalse((self.root / "incoming").exists())
        self.assertEqual(self.service._load()["high"], 0)

    def test_repair_only_registered_missing_files_and_conflicts(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        self.assertEqual(self.status(), "missing")
        self.apply("repair")
        self.assertEqual(policy.read_bytes(), HELPER["POLICY"])
        policy.write_bytes(b"external")
        self.assertEqual(self.status(), "conflict")
        with self.assertRaises(RuntimeError):
            self.reserve("repair")
        self.assertEqual(policy.read_bytes(), b"external")
        policy.unlink()
        policy.symlink_to(self.root / "0")
        self.assertEqual(self.status(), "conflict")
        policy.unlink()
        os.link(self.root / "0", policy)
        self.assertEqual(self.status(), "conflict")

    def _repair_after_newer_reservation(self, restore):
        self.apply()
        before = self.service._files(NAME)
        if restore:
            self.apply("update", "B")
            self.apply("restore", None)
        else:
            self.assertEqual(self.service.cancel(OWNER, *self.reserve("update", "B")), c.CANCELLED)
        state = self.service._load()
        self.assertEqual(state["high"], 2)
        self.adapter.targets[KEY + "policy.rules"][0].unlink()
        self.restart()
        self.assertEqual(self.status(), "missing")
        for label, reason in (("A", "older"), ("B", "wrong repair"), ("C", "older")):
            with self.assertRaisesRegex(RuntimeError, reason):
                self.reserve("repair", label)
        self.apply("repair", None)
        self.restart()
        self.assertEqual(self.status(), "enabled")
        self.assertEqual(self.service._files(NAME), before)
        repaired = self.service._load()
        for key in ("high", "seen", "groups", "previous", "trust", "board"):
            self.assertEqual(repaired[key], state[key])
        with self.assertRaisesRegex(RuntimeError, "older"):
            self.reserve("update", "A")
        self.apply("update", "B")

    def test_repair_current_after_cancelled_newer_reservation(self):
        self._repair_after_newer_reservation(False)

    def test_repair_current_after_restore_to_older_group(self):
        self._repair_after_newer_reservation(True)

    def test_local_repair_requires_registered_missing_members_and_verifiable_copy(self):
        with self.assertRaises(RuntimeError):
            self.reserve("repair", None)
        self.apply()
        with self.assertRaisesRegex(RuntimeError, "incomplete"):
            self.reserve("repair", None)
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        state = self.service._load()
        entry = state["groups"][NAME]
        for change in (dict(digest="f" * 64), dict(uid=entry["uid"] + 1), dict(files={}),
                       dict(modes={}), dict(files=entry["files"] | material.pack({KEY + "policy.rules": b"new"}))):
            state["groups"][NAME] = entry | change
            self.service._save(state)
            self.assertEqual(self.status(), "conflict")
            with self.assertRaises(RuntimeError):
                self.reserve("repair", None)
        state["groups"].clear()
        self.service._save(state)
        with self.assertRaises(RuntimeError):
            self.reserve("repair", None)
        self.assertFalse(policy.exists())

    def test_local_repair_rechecks_owner_and_members_and_recovers_exact_missing_set(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        self.request.check.return_value = c.DENIED
        self.apply("repair", None, c.DENIED)
        self.assertFalse(policy.exists())
        self.request.check.return_value = c.ACCEPTED
        key = self.reserve("repair", None)
        policy.write_bytes(b"external")
        policy.chmod(0o644)
        self.assertEqual(self.service.apply(AUTH, *key), c.FAILED)
        self.assertEqual(policy.read_bytes(), b"external")
        policy.unlink()
        self.adapter.targets[KEY + "service"][0].unlink()
        before = self.service._files(NAME)
        key = self.reserve("repair", None)
        self.adapter.during = Mock(side_effect=Loss)
        with self.assertRaises(Loss):
            self.service.apply(AUTH, *key)
        self.restart()
        self.service.recover()
        self.assertEqual(self.service.status(AUTH, *key), c.FAILED)
        self.assertEqual(self.service._files(NAME), before)
        self.assertEqual(self.status(), "missing")
        self.adapter.during = lambda: None
        self.apply("repair", None)
        self.assertEqual(self.status(), "enabled")

    def test_local_repair_does_not_overwrite_racing_creation(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        key = self.reserve("repair", None)
        def concurrent_file(path, mode, *args):
            data = material.read_file(path, mode, *args)
            if path == policy and data is None and any(self.system.glob(".wdeck-*")):
                policy.write_bytes(b"external")
                policy.chmod(mode)
            return data
        with patch.object(c, "read_file", concurrent_file):
            self.assertEqual(self.service.apply(AUTH, *key), c.ACCEPTED)
        self.assertEqual(policy.read_bytes(), b"external")
        self.assertEqual(self.status(), "recovering")
        self.assertFalse(any(self.system.glob(".wdeck-*")))

    def test_matching_external_repair_is_not_ours_to_undo_after_restart(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        key = self.reserve("repair", None)
        def race(temp, path):
            path.write_bytes(temp.read_bytes())
            path.chmod(0o644)
            raise Loss()
        with patch.object(c, "rename_atomic", race), self.assertRaises(Loss):
            self.service.apply(AUTH, *key)
        self.restart()
        with self.assertRaisesRegex(RuntimeError, "unverified repair owner"):
            self.service.recover()
        self.assertEqual(policy.read_bytes(), HELPER["POLICY"])
        self.assertEqual(self.status(), "recovering")

    def test_compensation_checks_the_actual_file_moved_out_of_the_public_name(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        self.adapter.fail = True
        move = c.rename_atomic
        def race(source, dest, **kw):
            if source == policy:
                policy.write_bytes(b"external")
            move(source, dest, **kw)
        with patch.object(c, "rename_atomic", race):
            key = self.apply("repair", None, c.ACCEPTED)
        self.assertEqual(policy.read_bytes(), b"external")
        self.restart()
        with self.assertRaisesRegex(RuntimeError, "unresolved component"):
            self.service.recover()
        self.assertEqual(self.service.status(AUTH, *key), c.ACCEPTED)
        self.assertEqual(policy.read_bytes(), b"external")

    def test_compensation_preserves_both_files_when_another_writer_reclaims_the_name(self):
        self.apply()
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.unlink()
        self.adapter.fail = True
        move = c.rename_atomic
        def race(source, dest, **kw):
            if source == policy:
                other = self.root / "independent"
                other.write_bytes(HELPER["POLICY"])
                other.chmod(0o644)
                other.replace(policy)
                move(source, dest, **kw)
                policy.write_bytes(b"second writer")
                policy.chmod(0o644)
            else:
                move(source, dest, **kw)
        with patch.object(c, "rename_atomic", race):
            key = self.apply("repair", None, c.ACCEPTED)
        held = c.staging(policy, key[0]) / "held"
        self.assertEqual(held.read_bytes(), HELPER["POLICY"])
        self.assertEqual(policy.read_bytes(), b"second writer")
        self.restart()
        with self.assertRaisesRegex(RuntimeError, "unresolved component"):
            self.service.recover()
        self.assertEqual(held.read_bytes(), HELPER["POLICY"])
        self.assertEqual(policy.read_bytes(), b"second writer")

    def _race_replacement(self, restoring):
        self.apply()
        helper = self.adapter.targets[KEY + "update-helper"][0]
        if restoring:
            self.apply("update", "B")
        move = c.rename_atomic
        def race(source, dest, **kw):
            if kw.get("exchange"):
                self.assertEqual(dest, helper)
                helper.write_bytes(b"external")
            move(source, dest, **kw)
        with patch.object(c, "rename_atomic", race):
            key = self.apply("restore", None, c.ACCEPTED) if restoring else self.apply("update", "B", c.ACCEPTED)
        self.assertEqual(helper.read_bytes(), b"external")
        incoming = c.staging(helper, key[0]) / "incoming"
        self.assertIn(b"# A" if restoring else b"# B", incoming.read_bytes())
        self.restart()
        with self.assertRaisesRegex(RuntimeError, "unresolved component"):
            self.service.recover()
        self.assertEqual(helper.read_bytes(), b"external")

    def test_update_preserves_the_actual_displaced_file(self):
        self._race_replacement(False)

    def test_restore_preserves_the_actual_displaced_file(self):
        self._race_replacement(True)

    def test_writer_after_exchange_keeps_both_versions_until_reconciliation(self):
        self.apply()
        helper = self.adapter.targets[KEY + "update-helper"][0]
        previous = helper.read_bytes()
        move = c.rename_atomic
        def race(source, dest, **kw):
            move(source, dest, **kw)
            if kw.get("exchange"):
                helper.write_bytes(b"late change")
        with patch.object(c, "rename_atomic", race):
            key = self.apply("update", "B", c.ACCEPTED)
        stage = c.staging(helper, key[0])
        self.assertEqual((stage / "held").read_bytes(), previous)
        self.assertEqual(helper.read_bytes(), b"late change")
        self.restart()
        with self.assertRaisesRegex(RuntimeError, "unresolved component"):
            self.service.recover()
        # Simulate independent reconciliation and preservation of both files.
        helper.rename(self.root / "external")
        (stage / "held").rename(helper)
        stage.rmdir()
        self.service.recover()
        self.assertEqual(self.service.status(AUTH, *key), c.FAILED)
        self.assertEqual(helper.read_bytes(), previous)
        self.assertEqual((self.root / "external").read_bytes(), b"late change")

    def test_unmanaged_group_requires_exact_reviewed_legacy_digest(self):
        self.apply()
        state = self.service._load()
        legacy = state["groups"][NAME]["digest"]
        state["groups"].clear()
        self.service._save(state)
        self.assertEqual(self.status(), "conflict")
        self.material.trust["legacy"] = {NAME: legacy}
        self.assertEqual(self.status(), "enabled")
        self.apply("update", "B")
        self.apply("restore", None)
        self.assertEqual(self.service._load()["groups"][NAME]["digest"], legacy)

    def test_busy_activation_failure_and_receipt_after_restart(self):
        self.adapter.busy = True
        self.apply(code=c.FAILED)
        self.assertFalse(self.adapter.seen)
        self.adapter.busy = False
        self.apply()
        before = self.service._files(NAME)
        self.adapter.fail = True
        self.apply("update", "B", c.FAILED)
        self.assertEqual(self.service._files(NAME), before)
        self.assertTrue(self.adapter.online)
        key = self.reserve("disable", None)
        self.restart()
        self.assertEqual(self.service.status(AUTH, *key), c.CANCELLED)

    def test_interruption_before_during_and_after_publication(self):
        for point in range(5):
            key = self.reserve()
            original = self.material.install["sync_dir"]
            self.count = 0
            def interrupt(path):
                original(path)
                if path == self.system or path == self.root:
                    self.count += 1
                    if self.count == point + 1:
                        raise Loss()
            with patch.dict(self.material.install, sync_dir=interrupt), self.assertRaises(Loss):
                self.service.apply(AUTH, *key)
            self.restart()
            self.service.recover()
            self.service.recover()
            self.assertEqual(self.service.status(AUTH, *key), c.COMPLETE if point == 4 else c.FAILED)
            self.assertEqual(self.adapter.online, point == 4)
            self.assertEqual(self.status(), "enabled" if point == 4 else "absent")

    def test_external_change_during_recovery_preserves_evidence(self):
        self.apply()
        key = self.reserve("update", "B")
        self.adapter.during = Mock(side_effect=Loss)
        with self.assertRaises(Loss):
            self.service.apply(AUTH, *key)
        self.restart()
        self.assertEqual(self.service.status(AUTH, *key), c.ACCEPTED)
        self.assertEqual(self.status(), "recovering")
        policy = self.adapter.targets[KEY + "policy.rules"][0]
        policy.write_bytes(b"external")
        with self.assertRaisesRegex(RuntimeError, "unverified recovery"):
            self.service.recover()
        self.assertEqual(policy.read_bytes(), b"external")
        with self.assertRaisesRegex(RuntimeError, "busy"):
            self.reserve()
        policy.write_bytes(HELPER["POLICY"])
        self.service.recover()
        self.assertEqual(self.status(), "enabled")
        self.assertEqual(self.service.status(AUTH, *key), c.FAILED)

    def test_late_service_job_prohibits_even_compensating_writes(self):
        self.apply()
        before = self.service._files(NAME)
        self.adapter.fail = True
        self.adapter.during = lambda: setattr(self.adapter, "busy", True)
        key = self.apply("update", "B", c.ACCEPTED)
        self.assertNotEqual(self.service._files(NAME), before)
        self.assertEqual(self.status(), "recovering")
        self.restart()
        with self.assertRaises(RuntimeError):
            self.service.recover()
        self.adapter.busy = False
        self.service.recover()
        self.assertEqual(self.service.status(OWNER, *key), c.FAILED)
        self.assertEqual(self.service._files(NAME), before)

    def test_unconfirmed_intent_sync_cannot_be_cancelled_or_replayed(self):
        key = self.reserve()
        original = self.material.install["sync_dir"]
        def fail_sync(path):
            original(path)
            raise OSError("directory sync unconfirmed")
        with patch.dict(self.material.install, sync_dir=fail_sync):
            self.assertEqual(self.service.apply(AUTH, *key), c.ACCEPTED)
        self.service.expire(OWNER.sender)
        self.assertEqual(self.service.cancel(AUTH, *key), c.ACCEPTED)
        self.assertEqual(self.service.apply(AUTH, *key), c.ACCEPTED)
        self.assertEqual(self.status(), "recovering")
        self.restart()
        self.service.recover()
        self.assertEqual(self.status(), "absent")
        self.assertEqual(self.service.status(AUTH, *key), c.FAILED)

    def test_cancel_invalidates_challenge_even_if_receipt_cannot_be_written(self):
        key = self.reserve()
        def delayed():
            with patch.dict(API, save=Mock(side_effect=OSError(28, "full"))), self.assertRaises(OSError):
                self.service.cancel(AUTH, *key)
            return c.ACCEPTED
        self.request.check.side_effect = delayed
        self.assertEqual(self.service.apply(AUTH, *key), c.VERIFYING)
        self.assertEqual(self.status(), "absent")
        self.assertFalse(self.adapter.seen)
        self.restart()
        self.assertEqual(self.service.status(AUTH, *key), c.CANCELLED)

    def test_power_requires_desktop_and_managed_complete_group(self):
        power = Mock()
        power.targets = {key: (self.system / Path(key).name, 0o644)
                         for key in fixtures.INSTALL["SYSTEM_COMPONENTS"]["power"]}
        power.can_apply.return_value = False
        power.managed.return_value = True
        self.material.adapters["power"] = power
        with self.descriptors("A") as fds:
            key = self.service.reserve(OWNER, "install", ["power"], fds)
        self.assertEqual(self.service.apply(AUTH, *key), c.DESKTOP)
        self.authority.challenge.assert_not_called()
        power.managed.return_value = False
        with self.descriptors("A") as fds, self.assertRaises(RuntimeError):
            self.service.reserve(OWNER, "install", ["power"], fds)
        self.assertEqual(self.service.lease(AUTH, "acquire", 45, 67), 2)
        power.request.assert_not_called()
        state = self.service._load()
        state["groups"]["power"] = self.material.image("power", dict.fromkeys(power.targets, b"managed"))
        self.service._save(state)
        with self.assertRaisesRegex(RuntimeError, "requires managed power lease"):
            self.service.reserve(OWNER, "repair", ["power"], [])

    def test_power_entry_protects_dependencies_in_both_directions(self):
        power = Mock()
        keys = ["system/power/" + name for name in ("fan-service", "cpu.py", "lease", "50-wdeck-fan.conf")]
        power.targets = {key: (self.system / Path(key).name, 0o644) for key in keys}
        power.managed.side_effect = lambda files: files.get("system/power/lease") == b"managed"
        self.material.adapters["power"] = power
        legacy = dict.fromkeys(keys, b"legacy")
        managed = dict.fromkeys(keys, b"managed")
        self.service._publish("power", {}, legacy)
        published = []
        move = c.rename_atomic
        def record(source, target, **kw):
            if kw.get("exchange"):
                published.append(target.name)
            return move(source, target, **kw)
        with patch.object(c, "rename_atomic", record):
            self.service._publish("power", legacy, managed)
            self.assertEqual(published, [Path(key).name for key in keys])
            published.clear()
            self.service._publish("power", managed, legacy)
            self.assertEqual(published, [Path(key).name for key in reversed(keys)])

    @contextmanager
    def maintenance(self):
        ctl = Mock()
        proc = self.root / "proc"
        proc.mkdir()
        installer = HELPER["require_maintenance"].__globals__
        worker = WORKER["require_maintenance"].__globals__
        idle = WORKER["require_idle"]
        props = dict(ActiveState="inactive", SubState="dead", Job="", ControlPID="0", MainPID="0",
                     FragmentPath="", LoadState="not-found", DropInPaths="")
        def systemctl(*args):
            if args == ("daemon-reload",):
                return b""
            self.assertEqual(args[:3], ("show", "--all", armada_adapter.UNIT))
            self.assertEqual(set(args[3:]), {"-p" + key for key in props})
            return "\n".join(f"{key}={value}" for key, value in props.items()).encode()
        ctl.side_effect = systemctl
        with patch.object(armada_adapter, "_trusted", return_value=(installer, WORKER)), \
                patch.object(armada_adapter, "BASE", self.system), \
                patch.dict(installer, systemctl=ctl), \
                patch.dict(worker, require_idle=lambda: idle(proc)):
            yield props, proc, ctl

    def test_armada_unit_identity_transitions_or_pending_request_block_transaction(self):
        with self.maintenance() as (state, _, _):
            self.assertEqual(armada_adapter.snapshot()["LoadState"], "not-found")
            for change in (dict(DropInPaths="/another.conf"), dict(LoadState="loaded"),
                           dict(LoadState="masked"), dict(FragmentPath="/another.service"),
                           dict(ActiveState="active"), dict(ActiveState="deactivating"),
                           dict(ActiveState="activating"), dict(SubState="stop-post"),
                           dict(Job="312"), dict(ControlPID="31"), dict(MainPID="42")):
                with self.subTest(change=change), patch.dict(state, change), self.assertRaises(RuntimeError):
                    armada_adapter.snapshot()
            (self.system / "request").touch()
            with self.assertRaisesRegex(RuntimeError, "busy"):
                armada_adapter.before_publish()

    def test_maintenance_accepts_stopped_failed_unit(self):
        with self.maintenance() as (state, proc, ctl):
            state.update(ActiveState="failed", SubState="failed", Job="0", LoadState="loaded",
                         FragmentPath=str(armada_adapter.targets[KEY + "service"][0]))
            status = self.system / "status.json"
            status.write_text('{"state":"failed"}')
            self.assertEqual(armada_adapter.snapshot()["ActiveState"], "failed")
            for value in ('{"state":"running"}', '{"state":"unknown"}', '{'):
                status.write_text(value)
                with self.assertRaisesRegex(RuntimeError, "busy"):
                    armada_adapter.before_publish()
            status.write_text('{"state":"done"}')
            armada_adapter.before_publish()
            vendor = proc / "123"
            vendor.mkdir()
            (vendor / "comm").write_bytes(b"armada-update\n")
            (vendor / "status").write_bytes(b"Uid:\t0\t0\t0\t0\n")
            with self.assertRaisesRegex(RuntimeError, "busy"):
                armada_adapter.activate(state, True)
            self.assertNotIn(("daemon-reload",), [call.args for call in ctl.call_args_list])

    def test_recover_missing_unit_does_not_require_a_stale_cached_fragment(self):
        with self.maintenance(), patch.object(armada_adapter, "targets", self.adapter.targets):
            armada_adapter.restore(dict(LoadState="loaded"))

    def test_lost_journal_or_changed_device_never_bootstraps(self):
        self.apply()
        with self.assertRaises(RuntimeError):
            c.Components(self.material, lambda: "different", self.authority)
        self.service.file.unlink()
        with self.assertRaises(RuntimeError):
            self.restart()
        self.assertFalse(self.service.file.exists())


if __name__ == "__main__":
    unittest.main()
