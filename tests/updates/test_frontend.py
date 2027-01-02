#!/usr/bin/python3
"""All state, keys, executables and the update feed are disposable fixtures."""
import errno
import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
import subprocess as sp
import sys
import tarfile
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[2] / "tools"
API = runpy.run_path(str(TOOLS / "wdeck-update.py"))
INSTALL = API["INSTALL"]
PY = [sys.executable, "-I", "-B"]


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_private(path, data):
    path.write_bytes(data)
    path.chmod(0o600)


class Frontend(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        self.home = root / "home"
        self.data = root / "separate-data"
        self.runtime = root / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": str(self.runtime),
                    "XDG_DATA_HOME": str(self.data), "LC_ALL": "C.UTF-8"}
        self.base = self.home / ".local/share/wdeck"
        self.releases = self.base / "releases"
        self.state = self.base / "update-state.json"
        self.current = self.base / "current"
        self.feed = root / "channel"
        self.feed.mkdir()
        self.base.mkdir(parents=True, mode=0o700)
        self.releases.mkdir(mode=0o700)
        self.private = root / "publisher.pem"
        self.public = root / "fixture.pub"
        sp.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", self.private], check=True)
        sp.run(["openssl", "pkey", "-in", self.private, "-pubout", "-out", self.public], check=True)
        self.old = self.release(self.releases / "fixture-a")
        self.current.symlink_to("releases/fixture-a")
        self.database = self.data / "wdeck/library.sqlite"
        self.database.parent.mkdir(mode=0o700, parents=True)
        db = sqlite3.connect(self.database)
        db.execute(f"pragma user_version={API['SCHEMA']}")
        db.execute("create table game (id integer primary key)")
        db.execute("insert into game values(7)")
        db.commit()
        db.close()
        self.database.chmod(0o600)
        self.initial = sha(self.database)
        self.new = self.release(root / "fixture-b")
        self.bundle = self.feed / "fixture-b.tar.xz"
        self.enroll()
        self.pack()

    def release(self, root):
        root.mkdir(mode=0o700)
        for name in API["NEEDED"] - {"SHA256SUMS"}:
            path = root / name
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            if name.startswith("bin/"):
                shutil.copyfile("/usr/bin/true", path)
                path.chmod(0o700)
            elif path.name in ("install-armada.py", "wdeck-update.py"):
                shutil.copyfile(TOOLS / path.name, path)
            elif path.name == "library-version":
                path.write_text(f"{API['SCHEMA']}\n")
            elif path.name == "build-target":
                path.write_text(API["TARGET"] + "\n")
            else:
                path.write_text("# fixture " + root.name + "\n")
            path.chmod(0o700 if name in INSTALL["EXECUTABLES"] else 0o600)
        self.seal(root)
        return root

    def seal(self, root):
        manifest = "".join(f"{sha(p)}  {p.relative_to(root)}\n"
                           for p in sorted(root.rglob("*")) if p.is_file() and p.name != "SHA256SUMS")
        (root / "SHA256SUMS").write_text(manifest)

    def tool(self, running=None):
        return (self.old if running is None else running) / "platform/armada/wdeck-update.py"

    def enroll(self):
        sp.run([*PY, self.tool(), "enroll", "--tree", sha(self.old/"SHA256SUMS"), "--public", self.public,
                "--serial", "11", "--channel", "stable", "--source", self.feed],
               env=self.env, capture_output=True, check=True, timeout=60)

    def pack(self):
        with tarfile.open(self.bundle, "w:xz", preset=0) as tar:
            for name in ["bin", "licenses", "platform", "SHA256SUMS"]:
                tar.add(self.new / name, name)
        sp.run([*PY, TOOLS / "sign-update.py", self.bundle, "--channel", "stable",
                "--serial", "12", "--signing-key", self.private], capture_output=True, check=True)

    def resign(self, **changes):
        doc = self.feed / "release.json"
        raw = json.loads(doc.read_bytes())
        raw.update(changes)
        doc.write_bytes(API["encode"](raw))
        sp.run(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", self.private,
                "-in", doc, "-out", self.feed / "release.sig"], check=True)

    def call(self, op="inspect", proof=None, *, running=None, error=None, permission=True,
             before=None, **options):
        with sp.Popen([*PY, self.tool(running)], env=self.env, text=True, stdin=sp.PIPE,
                      stdout=sp.PIPE, stderr=sp.PIPE) as child:
            meta = self.database.stat()
            request = {"op": op, "proof": proof, "library": [meta.st_dev, meta.st_ino]}
            child.stdin.write(json.dumps(dict(request, **options)) + "\n")
            child.stdin.flush()
            events = []
            for line in child.stdout:
                event=json.loads(line)
                events.append(event)
                if event["event"] == "ready":
                    if op == "activate":
                        proof = (running or self.old).name
                    self.assertEqual(event["proof"], proof)
                    if before:
                        before()
                    if permission:
                        child.stdin.write(json.dumps({"commit": proof}) + "\n")
                        child.stdin.flush()
                    else:
                        child.stdin.close()
            code = child.wait(timeout=10)
            self.assertEqual(child.stderr.read(), "")
            self.assertTrue(events)
            if error:
                self.assertNotEqual(code, 0)
                self.assertEqual(events[-1]["code"], error, events)
            else:
                self.assertEqual(code, 0, events)
                self.assertEqual(events[-1]["event"], "status", events)
            return events[-1]

    def offline(self, tag=None, *, error=None):
        args = [*PY, TOOLS / "wdeck-update.py", "recover"]
        if tag is not None:
            args.append(tag)
        before = (self.state.read_bytes(), os.readlink(self.current))
        result = sp.run(args, env=self.env, capture_output=True, timeout=45)
        event = json.loads(result.stdout)
        if error:
            self.assertNotEqual(result.returncode, 0, event)
            self.assertEqual(event, {"event": "error", "code": error})
        else:
            self.assertEqual(result.returncode, 0, event)
            self.assertEqual(event["event"], "recovered" if tag is not None else "recovery")
        if error or tag is None:
            self.assertEqual((self.state.read_bytes(), os.readlink(self.current)), before)
        return event

    def test_offline_recovery_withdraws_a_failed_first_start_and_preserves_trust(self):
        self.offline(error="no-fallback")
        self.call("install", self.call("check")["install"])
        installed = self.releases / self.new.name
        config = self.base / "update-trust.json"
        trust = config.read_bytes()
        before = json.loads(self.state.read_bytes())
        self.feed.rename(self.feed.with_name("offline"))
        installed.rename(installed.with_name("lost"))
        self.assertEqual(self.offline()["target"], self.old.name)
        self.offline("lost", error="changed")
        self.offline(self.old.name)
        self.offline(self.old.name)  # retry when the acknowledgement was lost
        self.assertEqual(self.current.resolve(), self.old)
        self.assertEqual(config.read_bytes(), trust)
        after = json.loads(self.state.read_bytes())
        self.assertEqual(after, dict(before, current=before["active"]))
        self.assertEqual(self.call()["selected"], self.old.name)
        self.assertEqual(sha(self.database), self.initial)
        self.call("check", error="source")

    def test_offline_recovery_does_not_trust_repaired_manifests_or_a_different_link(self):
        self.call("install", self.call("check")["install"])
        new = self.releases / self.new.name
        (new / "bin/wdeck-session").write_bytes(b"failed build")
        for raw in (str(new), "releases/./fixture-b", "releases//fixture-b", "releases/unknown",
                    "releases/fixture-a/../fixture-b", "releases/alias"):
            self.current.unlink()
            self.current.symlink_to(raw)
            self.offline(self.old.name, error="changed")
        self.current.unlink()
        self.current.symlink_to("releases/fixture-b")
        new.rename(self.releases / "hold")
        new.symlink_to("hold")
        self.offline(self.old.name, error="changed")
        new.unlink()
        (self.releases / "hold").rename(new)
        marker = self.old / "platform/armada/build-target"
        valid = marker.read_bytes()
        marker.write_bytes(b"unrelated-target\n")
        self.seal(self.old)
        self.offline(self.old.name, error="incompatible")
        marker.write_bytes(valid)
        self.seal(self.old)
        self.offline(self.old.name)
        self.assertEqual((new / "bin/wdeck-session").read_bytes(), b"failed build")
        self.assertEqual(self.call()["selected"], self.old.name)

    def test_manual_return_requires_explicit_reconciliation_and_busy_checks(self):
        self.call("install", self.call("check")["install"])
        bypass = sp.run([*PY, TOOLS / "install-armada.py", self.old.name],
                        env=self.env, capture_output=True, timeout=45)
        self.assertNotEqual(bypass.returncode, 0)
        self.assertEqual(self.current.resolve(), self.releases / self.new.name)
        self.current.unlink()
        self.current.symlink_to("releases/" + self.old.name)
        self.call(error="changed")
        self.assertEqual(self.offline()["target"], self.old.name)
        for lock in (self.runtime / "wdeck/core.lock", self.base / "install.lock"):
            with lock.open("r+b") as fd:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.offline(self.old.name, error="busy")
        self.env["WDECK_TRIAL"] = "1"
        self.offline(self.old.name, error="unmanaged")
        del self.env["WDECK_TRIAL"]
        copy = self.database.with_name("saved")
        self.database.rename(copy)
        self.offline(self.old.name, error="incompatible")
        copy.rename(self.database)
        with sqlite3.connect(self.database) as db:
            db.execute(f"pragma user_version={API['SCHEMA'] - 1}")
        self.offline(self.old.name, error="incompatible")
        with sqlite3.connect(self.database) as db:
            db.execute(f"pragma user_version={API['SCHEMA']}")
        self.offline(self.old.name)
        self.assertEqual(self.call()["selected"], self.old.name)

    def test_offline_recovery_remembers_boot_history_and_never_selects_a_newer_previous(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call("activate", running=running)
        self.new = self.release(self.home.parent / "fixture-c")
        self.bundle = self.feed / "fixture-c.tar.xz"
        self.pack()
        self.resign(serial=13)
        self.call("install", self.call("check", running=running)["install"], running=running)
        self.assertEqual(self.offline()["alternative"], self.old.name)
        self.offline(running.name)
        self.offline(running.name)
        self.assertEqual(self.call(running=running)["previous"], self.old.name)
        self.offline(self.old.name)
        self.offline(self.old.name)
        self.assertNotIn("previous", self.call("activate"))
        self.offline(running.name, error="no-fallback")
        self.assertEqual(json.loads(self.state.read_bytes())["high"], 13)
        self.assertEqual(sha(self.database), self.initial)

    def test_offline_cancelled_third_version_still_allows_the_booted_predecessor(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call("activate", running=running)
        self.new = self.release(self.home.parent / "fixture-c")
        self.bundle = self.feed / "fixture-c.tar.xz"
        self.pack()
        self.resign(serial=13)
        self.call("install", self.call("check", running=running)["install"], running=running,
                  permission=False, error="cancelled")
        before = json.loads(self.state.read_bytes())
        self.assertEqual(before["prepared"], before["pending"])
        self.assertEqual(before["pending"]["tag"], self.new.name)
        (running / "bin/wdeck-home").write_bytes(b"failed between updates")
        self.assertEqual(self.offline()["target"], self.old.name)
        self.offline(self.new.name, error="changed")
        self.offline(running.name, error="incompatible")
        self.offline(self.old.name)
        self.assertEqual(json.loads(self.state.read_bytes()),
                         dict(before, current=before["previous"], pending=None))
        self.assertEqual(self.call()["selected"], self.old.name)
        self.assertEqual(sha(self.database), self.initial)

    def test_offline_recovery_survives_a_second_interruption_before_or_after_selection(self):
        from unittest.mock import patch
        self.call("install", self.call("check")["install"], permission=False, error="cancelled")
        before = self.state.read_bytes()
        self.assertEqual(json.loads(before)["pending"]["tag"], self.new.name)

        def select(tag):
            self.current.unlink()
            self.current.symlink_to(f"releases/{tag}")

        for stage in ("first-finish", "intent", "changed-link", "last-finish"):
            with self.subTest(stage=stage):
                # Original upgrade crashed after the link switch into B.
                write_private(self.state, before)
                select(self.new.name)
                (self.releases / self.new.name / "bin/wdeck-home").write_bytes(b"bad program")
                self.assertEqual(self.offline()["target"], self.old.name)
                journal = API["Journal"](self.base)
                save = API["save"]
                count = 0

                def interrupt(path, state):
                    nonlocal count
                    count += 1
                    if stage == "changed-link" and count == 3:
                        raise InterruptedError()
                    save(path, state)
                    if count == {"first-finish": 1, "intent": 2, "last-finish": 3}.get(stage):
                        raise InterruptedError()

                with patch.dict(os.environ, self.env, clear=True), patch.dict(
                        journal.recover.__globals__, save=interrupt), self.assertRaises(InterruptedError):
                    journal.recover(self.old.name)
                self.offline(self.old.name)
                self.assertEqual(self.call()["selected"], self.old.name)
                restored = json.loads(self.state.read_bytes())
                self.assertEqual(restored, dict(json.loads(before), pending=None))
                self.assertEqual(sha(self.database), self.initial)

    def test_damaged_optional_materials_do_not_mask_a_completed_rollback(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / self.new.name
        self.call("activate", running=current)
        originals = self.base / "update-materials"
        originals.mkdir(mode=0o700)
        damaged = originals / "record.json"
        damaged.write_bytes(b"invalid")
        damaged.chmod(0o600)
        offer = self.call(running=current)
        result = self.call("rollback", offer["rollback"], running=current)
        self.assertEqual(result["selected"], self.old.name)
        self.assertEqual(self.current.resolve(), self.old)
        self.assertEqual(damaged.read_bytes(), b"invalid")

    def test_offline_recovery_can_withdraw_a_failed_rollback_without_executing_it(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / self.new.name
        offer = self.call("activate", running=current)
        self.call("rollback", offer["rollback"], running=current, permission=False, error="cancelled")
        self.current.unlink()
        self.current.symlink_to("releases/" + self.old.name)
        (self.old / "bin/wdeck-home").write_bytes(b"bad older build")
        self.assertEqual(self.offline(), {"event": "recovery", "selected": self.old.name,
                                          "target": self.old.name, "withdraw": current.name})
        self.offline(self.old.name, error="incompatible")
        self.offline(current.name)
        self.assertEqual(self.call(running=current)["selected"], current.name)
        self.assertEqual(sha(self.database), self.initial)

    def test_offline_interrupted_withdrawal_and_repeated_preview_follow_the_link(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call("activate", running=running)
        older, newer = self.old.name, running.name
        self.offline(older)
        self.assertEqual(self.offline(), {"event": "recovery", "selected": older,
                                          "target": older, "withdraw": newer})
        self.offline(older)
        # The user tries to withdraw the rollback. The pointer to B has
        # changed, but finish() did not run and B itself has failed.
        before = json.loads(self.state.read_bytes())
        write_private(self.state, API["encode"](dict(before, pending=before["active"])))
        self.current.unlink()
        self.current.symlink_to("releases/" + newer)
        (running / "bin/wdeck-home").write_bytes(b"cannot boot")
        self.assertEqual(self.offline()["target"], older)
        self.offline(newer, error="incompatible")
        self.offline(older)
        self.assertEqual(self.offline()["target"], older)
        self.assertEqual(self.call("activate")["selected"], older)
        self.offline(newer, error="no-fallback")

    def test_offline_two_unusable_releases_may_skip_to_a_booted_older_copy(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call("activate", running=running)
        self.new = self.release(self.home.parent / "fixture-c")
        self.bundle = self.feed / "fixture-c.tar.xz"
        self.pack()
        self.resign(serial=13)
        self.call("install", self.call("check", running=running)["install"], running=running)
        (running / "bin/wdeck-home").write_bytes(b"failed B")
        (self.releases / self.new.name / "bin/wdeck-home").write_bytes(b"failed C")
        before = json.loads(self.state.read_bytes())
        observed = {"event": "recovery", "selected": self.new.name,
                    "target": running.name, "alternative": self.old.name}
        for interrupted in (True, False):
            state = before
            if interrupted:
                state = dict(before, current=before["active"], pending=before["current"])
            write_private(self.state, API["encode"](state))
            self.current.unlink()
            self.current.symlink_to("releases/" + self.new.name)
            self.assertEqual(self.offline(), observed)
            self.offline(running.name, error="incompatible")
            self.offline(self.new.name, error="changed")
            self.offline(self.old.name)
            self.assertEqual(self.offline()["target"], self.old.name)
            self.assertEqual(json.loads(self.state.read_bytes()),
                             dict(before, current=before["previous"], pending=None))
        self.assertEqual(self.call()["selected"], self.old.name)
        self.assertEqual(sha(self.database), self.initial)

    def test_recovery_rejects_an_unpaired_installer_before_writing_intent(self):
        self.call("install", self.call("check")["install"])
        original = self.state.read_bytes()
        tool = self.home / "wdeck-update.py"
        installer = tool.with_name("install-armada.py")
        shutil.copyfile(TOOLS / tool.name, tool)
        body = (TOOLS / installer.name).read_text()
        installer.write_text(body.replace("RECOVERY_API = 1", "RECOVERY_API = 0"))
        result = sp.run([*PY, tool, "recover", self.old.name], env=self.env,
                        capture_output=True, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(json.loads(result.stdout)["code"], "incompatible")
        self.assertEqual(self.state.read_bytes(), original)
        self.assertEqual(os.readlink(self.current), "releases/fixture-b")

    def test_offline_rechecks_database_and_link_at_the_publish_boundary(self):
        from unittest.mock import patch
        self.call("install", self.call("check")["install"])
        select = INSTALL["select_release"]
        journal = API["Journal"](self.base)
        other = self.database.with_name("replaced")
        shutil.copy2(self.database, other)

        def swap_database(*args, **kwargs):
            os.replace(other, self.database)
            select(*args, **kwargs)

        def replace_link(*args, **kwargs):
            target = os.readlink(self.current)
            self.current.unlink()
            self.current.symlink_to(target)
            select(*args, **kwargs)

        for action in (swap_database, replace_link):
            with patch.dict(os.environ, self.env, clear=True), patch.dict(
                    INSTALL, select_release=action), self.assertRaises(API["Failure"]):
                journal.recover(self.old.name)
            self.assertEqual(os.readlink(self.current), "releases/fixture-b")
        self.offline(self.old.name)
        self.assertEqual(self.call()["selected"], self.old.name)

    def test_offline_after_switch_never_overwrites_a_replaced_ledger(self):
        from unittest.mock import patch
        self.call("install", self.call("check")["install"])
        select = INSTALL["select_release"]
        journal = API["Journal"](self.base)
        changed = None

        def replace_state(*args, **kwargs):
            nonlocal changed
            select(*args, **kwargs)
            state = json.loads(self.state.read_bytes())
            changed = API["encode"](dict(state, high=state["high"] + 1, seen=None))
            write_private(self.state, changed)

        with patch.dict(os.environ, self.env, clear=True), patch.dict(
                INSTALL, select_release=replace_state), self.assertRaises(API["Failure"]):
            journal.recover(self.old.name)
        self.assertEqual(os.readlink(self.current), "releases/fixture-a")
        self.assertEqual(self.state.read_bytes(), changed)
        self.offline(self.old.name)
        self.assertEqual(json.loads(self.state.read_bytes())["high"], 13)
        self.assertEqual(self.call()["selected"], self.old.name)

    def test_noncanonical_selection_cannot_finish_a_pending_install(self):
        self.call("install", self.call("check")["install"], permission=False, error="cancelled")
        before = self.state.read_bytes()
        for raw in ("releases/./fixture-b", str(self.releases / self.new.name)):
            self.current.unlink()
            self.current.symlink_to(raw)
            self.call(error="changed")
            self.assertEqual(self.state.read_bytes(), before)

    def test_offline_recovery_rejects_contradictory_state(self):
        self.call("install", self.call("check")["install"])
        before = json.loads(self.state.read_bytes())
        for change in [{"tag": self.old.name}, {"serial": before["active"]["serial"]}]:
            conflict = dict(before["current"], **change)
            write_private(self.state, API["encode"](dict(before, prepared=conflict)))
            self.offline(self.old.name, error="state")
        write_private(self.state, API["encode"](dict(before, version=True)))
        self.offline(self.old.name, error="state")
        write_private(self.state, API["encode"](before))
        trust = self.base / "update-trust.json"
        write_private(trust, API["encode"](dict(json.loads(trust.read_bytes()), channel="different")))
        self.offline(self.old.name, error="state")

    def test_prepare_cancel_restart_rollback_and_reuse(self):
        update = self.call("check")
        self.assertEqual(update["candidate"], "fixture-b")
        self.call("install",update["install"],permission=False,error="cancelled")
        self.assertEqual(self.current.resolve(),self.old)
        target=self.releases/"fixture-b"
        self.assertTrue(target.is_dir())
        status = self.call("install", self.call("check")["install"])
        self.assertEqual(status["previous"], self.old.name)
        self.assertEqual(self.current.resolve(), target)
        self.call("check",error="changed")
        # Running A can withdraw a pending B. Reuse only the exact bound tree.
        restored = self.call("rollback",status["rollback"])
        self.assertNotIn("previous", restored)
        self.assertEqual(self.current.resolve(),self.old)
        self.call("install",update["install"],error="candidate-changed")
        self.call("install",self.call("check")["install"])
        prior=self.call("activate", running=target)
        self.assertEqual(prior["previous"],self.old.name)
        selected=self.call("rollback",prior["rollback"],running=target)
        self.assertEqual(self.current.resolve(),self.old)
        self.call("rollback",selected["rollback"],running=target)
        self.assertEqual(self.current.resolve(),target)
        self.assertEqual(sha(self.database),self.initial)

    def test_booted_rollback_needs_fresh_manifest_to_select_newer_release(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / "fixture-b"
        back = self.call("activate", running=current)["rollback"]
        chosen = self.call("rollback", back, running=current)
        self.assertIn("rollback", chosen)  # still running B, can withdraw
        prior = self.call("activate")
        self.assertNotIn("rollback", prior)  # actually restarted A
        saved = {name: (self.feed / name).read_bytes() for name in ("release.json", "release.sig")}
        self.resign(expires=int(time.time()) - 1)
        self.call("check", error="expired")
        self.call("rollback", chosen["rollback"], error="changed")
        for name, raw in saved.items():
            (self.feed / name).write_bytes(raw)
        self.bundle.unlink()  # only the two renewed checks use the feed
        offer = self.call("check")
        self.assertNotIn("previous", offer)
        self.call("install", offer["install"])
        self.assertEqual(self.current.resolve(), current)

    def test_corrupt_package_signature_and_identity(self):
        doc = self.feed/"release.json"
        approved=self.call("check")
        data=doc.read_bytes()
        doc.write_bytes(data+b" ")
        self.call("check",error="signature")
        doc.write_bytes(data)
        payload=self.bundle.read_bytes()
        self.bundle.write_bytes(payload[:-1]+bytes([payload[-1]^2]))
        self.call("install",approved["install"],error="checksum")
        self.bundle.write_bytes(payload)
        self.resign(tree="0"*64)
        self.call("check",error="older")
        self.resign(serial=10)
        self.call("check",error="older")
        self.resign(serial=13,target="unknown")
        self.call("check",error="incompatible")
        self.resign(target=API["TARGET"],schema=API["SCHEMA"] + 1)
        self.call("check",error="incompatible")
        self.resign(schema=API["SCHEMA"],expires=int(time.time())-1)
        self.call("check",error="expired")
        self.assertEqual(self.current.resolve(), self.old)
        self.assertFalse((self.releases/"fixture-b").exists())

    def test_installed_version_and_pending_release_must_stay_anchored(self):
        proposal=self.call("check")
        (self.releases/"fixture-b").mkdir(mode=0o700)
        self.call("install",proposal["install"],error="conflict")
        (self.releases/"fixture-b").rmdir()
        self.call("install",proposal["install"],permission=False,error="cancelled")
        published=self.releases/"fixture-b"
        (published/"platform/armada/supervise").write_text("# replaced")
        self.seal(published)
        self.call("install",self.call("check")["install"],error="incompatible")
        self.assertEqual(self.current.resolve(),self.old)
        self.current.unlink()
        self.current.symlink_to("releases/fixture-b")
        self.call(error="incompatible")
        self.assertEqual(sha(self.database),self.initial)

    def test_stale_approval_configuration_and_recovery(self):
        config=self.base/"update-trust.json"
        original=config.read_bytes()
        approved=self.call("check")
        def change():
            cfg=json.loads(original)
            cfg["channel"]="preview"
            write_private(config,API["encode"](cfg))
        self.call("install",approved["install"],before=change,error="changed")
        self.assertEqual(self.current.resolve(),self.old)
        self.call(error="state")
        write_private(config,original)
        pending=self.state.read_bytes()
        self.call("install",self.call("check")["install"])
        # Recreate crash between atomic current switch and journal finalization.
        write_private(self.state,pending)
        result=self.call(running=self.releases/"fixture-b")
        self.assertEqual(result["selected"],"fixture-b")
        self.assertIsNone(json.loads(self.state.read_bytes())["pending"])
        self.assertEqual(sha(self.database),self.initial)

    def test_wrong_architecture_and_schema_guard(self):
        binary=self.new/"bin/wdeck-session"
        binary.write_bytes(b"invalid")
        self.seal(self.new)
        with self.assertRaises(sp.CalledProcessError):
            self.pack()
        # Simulate a defective publisher bypassing the packaging check. The
        # client must independently reject it even with a valid signature.
        self.resign(sha256=sha(self.bundle), size=self.bundle.stat().st_size,
                    tree=sha(self.new/"SHA256SUMS"))
        approved=self.call("check")
        self.call("install",approved["install"],error="incompatible")
        with sqlite3.connect(self.database) as db:
            db.execute(f"pragma user_version={API['SCHEMA'] + 1}")
        self.call("install",approved["install"],error="incompatible")
        self.assertEqual(self.current.resolve(),self.old)

    def test_missing_trust_busy_and_low_space(self):
        import fcntl
        with (self.base/"install.lock").open("rb") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            self.call("check",error="busy")
        self.state.unlink()
        (self.base/"update-trust.json").unlink()
        self.call(error="unconfigured")
        with self.assertRaises(API["Failure"]):
            API["check_space"](self.base,1<<62)


    def test_grant_rechecks_individual_files_and_live_library(self):
        target = self.releases / "fixture-b" / "platform/armada/supervise"
        proof = self.call("check")["install"]
        self.call("install", proof, before=lambda: target.write_text("changed"), error="changed")
        self.assertEqual(self.current.resolve(), self.old)
        shutil.copyfile(self.new / "platform/armada/supervise", target)
        displaced = self.database.with_name("detached.sqlite")
        self.call("install", self.call("check")["install"], before=lambda: self.database.rename(displaced),
                  error="incompatible")
        self.assertEqual(self.current.resolve(), self.old)
        shutil.copyfile(displaced, self.database)
        self.database.chmod(0o600)

        def substitute():
            os.replace(displaced, self.database)

        self.call("install", self.call("check")["install"], before=substitute, error="incompatible")
        self.assertEqual(self.current.resolve(), self.old)

    def test_withdraw_preserves_predecessor_and_signer_rejects_missing_file(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / "fixture-b"
        self.call("activate", running=current)
        self.new = self.release(self.home.parent / "fixture-c")
        self.bundle = self.feed / "fixture-c.tar.xz"
        self.pack()
        self.resign(serial=13)
        chosen = self.call("install", self.call("check", running=current)["install"], running=current)
        self.assertEqual(chosen["previous"], "fixture-b")
        restored = self.call("rollback", chosen["rollback"], running=current)
        self.assertEqual(restored["previous"], "fixture-a")
        self.assertEqual(self.current.resolve(), current)
        self.resign(serial=14, expires=int(time.time()) - 10)
        self.call("check", running=current, error="expired")
        self.assertEqual(self.call(running=current)["previous"], "fixture-a")
        (self.new / "platform/armada/handheld.py").unlink()
        self.seal(self.new)
        with self.assertRaises(sp.CalledProcessError):
            self.pack()

    def test_interrupt_reclaims_only_registered_scratch(self):
        unrelated = self.releases / ".frontend-unrelated"
        unrelated.mkdir()
        keep = unrelated / "bundle"
        keep.write_bytes(b"user content")
        for hard in (False, True):
            proof = self.call("check")["install"]
            meta = self.database.stat()
            with sp.Popen([*PY, self.tool()], env=self.env, text=True, stdin=sp.PIPE,
                          stdout=sp.PIPE, stderr=sp.PIPE) as child:
                child.stdin.write(json.dumps({"op": "install", "proof": proof,
                                              "library": [meta.st_dev, meta.st_ino]}) + "\n")
                child.stdin.flush()
                for line in child.stdout:
                    if json.loads(line)["event"] == "verifying":
                        (child.kill if hard else child.terminate)()
                        break
                self.assertNotEqual(child.wait(timeout=10), 0)
            self.assertEqual((self.base / "update-work.json").exists(), hard)
            self.call()
            self.assertFalse((self.base / "update-work.json").exists())
            self.assertEqual(self.current.resolve(), self.old)
            self.assertEqual(list(self.releases.glob(".frontend-*")), [unrelated])
            self.assertEqual(keep.read_bytes(), b"user content")
        mark = "7" * 32
        invalid = self.releases / (".frontend-" + mark)
        invalid.mkdir(mode=0o700)
        write_private(self.base / "update-work.json", API["encode"](
            {"dev": invalid.stat().st_dev, "inode": invalid.stat().st_ino + 1, "id": mark}))
        self.call(error="scratch")
        self.assertTrue(invalid.is_dir())

    def test_activation_requires_readiness_command_identity_and_selection(self):
        self.call("install", self.call("check")["install"])
        before = self.state.read_bytes()
        current = self.releases / self.new.name
        self.assertEqual(self.call(running=current)["active"], self.old.name)
        self.assertEqual(self.call("activate")["active"], self.old.name)
        self.call("activate", require_selected=True, error="changed")
        self.call("activate", running=current, library=[0, 0], error="incompatible")
        self.assertEqual(self.state.read_bytes(), before)
        self.call("activate", running=current, require_selected=True, permission=False, error="cancelled")
        self.assertEqual(self.state.read_bytes(), before)
        selected = self.call("activate", running=current, require_selected=True)
        self.assertEqual(selected["active"], current.name)
        self.assertEqual(self.call(running=current)["active"], current.name)
        self.assertEqual(json.loads(self.state.read_bytes())["previous"]["tag"], self.old.name)

    def test_interrupted_enrollment_recovers_only_the_missing_trust_file(self):
        config = self.base / "update-trust.json"
        original_trust = config.read_bytes()
        original_state = self.state.read_bytes()
        args = SimpleNamespace(public=self.public, channel="stable", serial=11,
                               tree=sha(self.old / "SHA256SUMS"), source=str(self.feed))
        journal = API["Journal"](self.base)
        journal.running = self.old.name
        real_save = API["save"]

        for failure in (errno.ENOSPC, errno.EIO):
            with self.subTest(failure=failure):
                self.state.unlink()
                config.unlink()

                def fail_second_write(path, document):
                    if path != config:
                        return real_save(path, document)
                    if failure == errno.ENOSPC:
                        raise OSError(failure, "fixture write fault")

                    def lose_unflushed_rename(_):
                        # Model the trust rename disappearing on restart.
                        config.unlink()
                        raise OSError(failure, "fixture directory sync fault")

                    with patch.dict(INSTALL, sync_dir=lose_unflushed_rename):
                        return real_save(path, document)

                with patch.dict(journal.bootstrap.__globals__, save=fail_second_write):
                    with self.assertRaises(OSError) as raised:
                        journal.bootstrap(args)
                self.assertEqual(raised.exception.errno, failure)
                self.assertFalse(config.exists())
                self.assertEqual(self.state.read_bytes(), original_state)
                identity = self.state.stat().st_ino
                self.enroll()
                self.assertEqual(config.read_bytes(), original_trust)
                self.assertEqual(self.state.read_bytes(), original_state)
                self.assertEqual(self.state.stat().st_ino, identity)
                self.assertEqual(self.call()["active"], self.old.name)

    def test_interrupted_enrollment_rechecks_trust_tree_and_link(self):
        config = self.base / "update-trust.json"
        config.unlink()
        before = self.state.read_bytes()
        args = dict(public=self.public, channel="stable", serial=11,
                    tree=sha(self.old / "SHA256SUMS"), source=str(self.feed))
        journal = API["Journal"](self.base)
        journal.running = self.old.name
        other_private = self.home.parent / "other.pem"
        other_public = self.home.parent / "other.pub"
        sp.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", other_private], check=True)
        sp.run(["openssl", "pkey", "-in", other_private, "-pubout", "-out", other_public], check=True)
        for new in ({"serial": 12}, {"tree": "0" * 64}, {"public": other_public},
                    {"source": str(self.feed.with_name("other"))}, {"channel": "preview"}):
            with self.subTest(new=new), self.assertRaisesRegex(API["Failure"], "enrolled"):
                journal.bootstrap(SimpleNamespace(**dict(args, **new)))
        program = self.old / "bin/wdeck-home"
        original = program.read_bytes()
        program.write_bytes(b"changed")
        with self.assertRaisesRegex(API["Failure"], "incompatible"):
            journal.bootstrap(SimpleNamespace(**args))
        program.write_bytes(original)

        def replace_link(directory, item):
            snapshots = API["validated"](directory, item)
            self.current.unlink()
            self.current.symlink_to("releases/" + self.old.name)
            return snapshots

        with patch.dict(journal.bootstrap.__globals__, validated=replace_link):
            with self.assertRaisesRegex(API["Failure"], "changed"):
                journal.bootstrap(SimpleNamespace(**args))
        self.assertEqual(self.state.read_bytes(), before)
        self.assertFalse(config.exists())
        self.enroll()

    def test_missing_trust_cannot_reset_update_history(self):
        self.call("install", self.call("check")["install"])
        selected = self.call()["selected"]
        self.call("rollback", self.call()["rollback"])
        config = self.base / "update-trust.json"
        config.unlink()
        before = self.state.read_bytes()
        journal = API["Journal"](self.base)
        journal.running = self.old.name
        self.assertNotEqual(selected, self.old.name)
        for serial in (11, 12):
            args = SimpleNamespace(public=self.public, channel="stable", serial=serial,
                                   tree=sha(self.old / "SHA256SUMS"), source=str(self.feed))
            with self.assertRaisesRegex(API["Failure"], "enrolled"):
                journal.bootstrap(args)
        self.assertFalse(config.exists())
        self.assertEqual(self.state.read_bytes(), before)

    def test_unbooted_selection_cannot_check_or_install_another_release(self):
        self.call("install", self.call("check")["install"])
        selected = self.releases / self.new.name
        self.new = self.release(self.home.parent / "fixture-c")
        self.bundle = self.feed / "fixture-c.tar.xz"
        self.pack()
        self.resign(serial=13)
        before = self.state.read_bytes()
        self.call("check", running=selected, error="changed")
        self.call("install", "0" * 64, running=selected, error="changed")
        self.assertEqual(self.state.read_bytes(), before)
        self.call("activate", running=selected, require_selected=True)
        self.assertEqual(self.call("check", running=selected)["candidate"], self.new.name)

    def test_renewal_updates_replay_protection_without_reinstalling(self):
        self.call("install", self.call("check")["install"])
        active = self.releases / self.new.name
        self.call("activate", running=active)
        before = json.loads(self.state.read_bytes())
        identity = (active.stat().st_dev, active.stat().st_ino)
        previous_index = (self.feed / "release.json").read_bytes()
        previous_signature = (self.feed / "release.sig").read_bytes()
        self.resign(tag="fixture-renewal", serial=13)
        self.assertNotIn("candidate", self.call("check", running=active))
        after = json.loads(self.state.read_bytes())
        self.assertEqual(after, dict(before, high=13, seen=sha(self.feed / "release.json")))
        self.assertEqual((active.stat().st_dev, active.stat().st_ino), identity)
        self.assertFalse((self.releases / "fixture-renewal").exists())
        (self.feed / "release.json").write_bytes(previous_index)
        (self.feed / "release.sig").write_bytes(previous_signature)
        self.call("check", running=active, error="older")

    def test_rolled_back_tree_renewed_after_rollback_is_an_upgrade(self):
        self.check_rolled_back_renewal(False)

    def test_renewal_seen_before_rollback_is_an_upgrade_after_rollback(self):
        self.check_rolled_back_renewal(True)

    def test_renewal_cannot_rebind_an_unactivated_tag(self):
        offer = self.call("check")
        self.call("install", offer["install"], permission=False, error="cancelled")
        before = self.state.read_bytes()
        self.resign(serial=13)
        self.call("check", error="changed")
        self.assertEqual(self.state.read_bytes(), before)
        self.assertEqual(self.current.resolve(), self.old)

    def check_rolled_back_renewal(self, seen_before):
        self.call("install", self.call("check")["install"])
        original = self.releases / self.new.name
        self.call("activate", running=original)
        saved = {name: (self.feed / name).read_bytes() for name in ("release.json", "release.sig")}
        renewed = self.releases / "fixture-renewal"
        archive = self.bundle.rename(self.feed / (renewed.name + ".tar.xz"))
        self.resign(tag=renewed.name, serial=13)
        if seen_before:
            self.assertNotIn("candidate", self.call("check", running=original))
        self.call("rollback", self.call(running=original)["rollback"], running=original)
        self.call("activate")
        offer = self.call("check")
        self.assertEqual(offer.get("candidate"), renewed.name)
        self.assertEqual(json.loads(self.state.read_bytes())["high"], 13)
        selected = self.call("install", offer["install"])
        self.assertEqual((selected["active"], selected["selected"]), (self.old.name, renewed.name))
        self.call("check", error="changed")
        self.call("rollback", selected["rollback"])
        archive.unlink()
        self.call("install", self.call("check")["install"])
        active = self.call("activate", running=renewed)
        self.assertEqual((active["active"], active["previous"]), (renewed.name, self.old.name))
        self.assertEqual(sha(original / "SHA256SUMS"), sha(renewed / "SHA256SUMS"))
        for name, data in saved.items():
            (self.feed / name).write_bytes(data)
        self.call("check", running=renewed, error="older")

    def test_direct_uses_the_same_history_and_cannot_reenroll(self):
        offer = self.call("check")
        local = self.feed.with_name("direct")
        self.feed.rename(local)
        trust = (self.base / "update-trust.json").read_bytes()
        direct = [*PY, self.tool(), "direct", local, self.new.name]
        independent = [*PY, TOOLS / "wdeck-update.py", "direct", local, self.new.name]

        def apply(command):
            result = sp.run(command, env=self.env, capture_output=True, text=True, timeout=15)
            return result.returncode, json.loads(result.stdout.splitlines()[-1])

        lock = self.runtime / "wdeck/core.lock"
        lock.parent.mkdir(mode=0o700)
        with lock.open("w+b") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.assertEqual(apply(direct), (1, {"event": "error", "code": "busy"}))
        code, selected = apply(independent)
        self.assertEqual(code, 0, selected)
        self.assertEqual(selected["active"], self.old.name)
        self.assertEqual(selected["selected"], self.new.name)
        self.assertEqual((self.base / "update-trust.json").read_bytes(), trust)
        before = self.state.read_bytes()
        for args in ([], ["--replace"]):
            result = apply([*PY, self.tool(self.current.resolve()), "enroll", "--tree",
                            sha(self.current.resolve() / "SHA256SUMS"), "--public", self.public,
                            "--serial", "13", "--channel", "stable", "--source", local, *args])
            self.assertEqual(result, (1, {"event": "error", "code": "enrolled"}))
        self.assertEqual(self.state.read_bytes(), before)
        self.call("rollback", selected["rollback"])
        local.rename(self.feed)
        self.call("install", offer["install"], error="candidate-changed")
        self.call("install", self.call("check")["install"])
        self.assertEqual(self.current.resolve(), self.releases / self.new.name)

    def test_recovery_refuses_a_different_expected_library(self):
        self.call("install", self.call("check")["install"])
        journal = API["Journal"](self.base)
        before = self.state.read_bytes()
        with patch.dict(os.environ, self.env, clear=True), self.assertRaisesRegex(API["Failure"], "incompatible"):
            journal.recover(self.old.name, expected_library=[0, 0])
        self.assertEqual(self.state.read_bytes(), before)
        self.assertEqual(self.current.resolve(), self.releases / self.new.name)

    def test_github_asset_identity_change_invalidates_offer(self):
        url = API["GITHUB_RELEASES"]
        self.resign(target="armada-aarch64")
        doc = (self.feed / "release.json").read_bytes()
        sig = (self.feed / "release.sig").read_bytes()
        tag = self.new.name
        files = {"release.json": doc, "release.sig": sig, f"{tag}.tar.xz": self.bundle.read_bytes()}
        route = {}
        ids = {}
        for i, name in enumerate(files, 10):
            ids[name] = i
            route[f"{url}/assets/{i}"] = files[name]

        def metadata(release_id, ids):
            return API["encode"]({"id": release_id, "url": f"{url}/{release_id}", "published_at": "today",
                                  "draft": False, "prerelease": False, "tag_name": tag,
                                  "body": "\u202e你好\\\"\n👾" * 1000,
                                  "assets": [{"id": i, "name": name, "url": f"{url}/assets/{i}",
                                              "state": "uploaded", "size": len(files[name])}
                                             for name, i in ids.items()]})

        latest = API["GITHUB_LATEST"]
        route[latest] = metadata(42, ids)
        requested = []

        def fetch_http(address, destination, limit, deadline, **options):
            requested.append(address)
            self.assertLessEqual(len(route[address]), limit)
            destination.write_bytes(route[address])

        journal = API["Journal"](self.base)
        journal.running = self.old.name
        journal.read_trusted()
        journal.trust["source"] = latest
        globals_ = journal.action.__globals__
        replies = []
        with tempfile.TemporaryDirectory(dir=self.home) as scratch, patch.dict(
                globals_, fetch_http=fetch_http, TARGET="armada-aarch64",
                emit=lambda **event: replies.append(event)):
            scratch = Path(scratch)
            check = scratch / "check"
            check.mkdir()
            journal.action({"op": "check"}, check)
            offer, = replies
            self.assertEqual(offer["candidate"], tag)
            self.assertIn("你好", offer["notes"])
            self.assertNotIn("\u202e", offer["notes"])
            self.assertLessEqual(len(API["encode"](offer)) + 1, 2048)
            install = scratch / "install"
            install.mkdir()
            # Signed bytes and tag stay identical, but GitHub replaced an asset.
            ids[f"{tag}.tar.xz"] = 53
            route[latest] = metadata(42, ids)
            with self.assertRaisesRegex(API["Failure"], "candidate-changed"):
                journal.action({"op": "install", "proof": offer["install"]}, install)
        self.assertEqual(requested,
                         [latest, f"{url}/assets/10", f"{url}/assets/11"] * 2)
        self.assertEqual(self.current.resolve(), self.old)

    @unittest.skipUnless(os.getenv("WD_UPDATE_BRIDGE"), "offline X11 suite only")
    def test_frontend_actor(self):
        projections = self.home / "center.json"
        env = dict(os.environ, WD_FRONTEND_HOME=str(self.home), WD_FRONTEND_DATA=str(self.data),
                   WD_CENTER_FIXTURE=str(projections),
                   XDG_CONFIG_HOME=str(self.home / ".config"))
        sp.run(["cargo", "test", "--locked", "-p", "wdeck-session", "frontend_actor_bridge", "--",
                "--ignored", "--nocapture", "--test-threads=1"], env=env, check=True, timeout=240)
        sp.run(["python3", "-I", "-B", Path(__file__).with_name("test_center_ui.py"),
                Path(env["WD_STORAGE_BIN"]) / "wdeck-home", projections],
               env=env, check=True, timeout=90)
        self.assertEqual(self.current.resolve(), self.old)
        self.assertEqual(sha(self.database), self.initial)

class GithubTransport(unittest.TestCase):
    class Curl:
        def __init__(self, response=b"", code=0):
            self.stdin = io.BytesIO()
            self.stdout = io.BytesIO(response)
            self.code = code

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

        def wait(self, *, timeout):
            return self.code

        def poll(self):
            return self.code

    def request(self, response, directory, *, code=0, redirect=False, api=True, limit=64):
        process = self.Curl(response, code)
        deadline = time.monotonic() + 15
        with patch.object(sp, "Popen", return_value=process) as run:
            url = API["GITHUB_LATEST"]
            result = API["http_request"](url, directory / "out", limit, deadline,
                                         progress=False, api=api, redirect=redirect)
            command, = run.call_args.args
            self.assertNotIn(url, command)
            self.assertNotIn("--location", command)
            self.assertIn("--suppress-connect-headers", command)
            return result

    def test_direct_response_rate_limit_and_bounded_redirect(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.assertIsNone(self.request(b"HTTP/2 200 \r\ncontent-length: 3\r\n\r\nabc", root))
            self.assertEqual((root / "out").read_bytes(), b"abc")
            for status in (b"HTTP/2 429 \r\n", b"HTTP/1.1 403 Forbidden\r\n"):
                with self.assertRaises(API["RateLimit"]) as captured:
                    self.request(status + b"retry-after: 37\r\n\r\n", root)
                self.assertEqual(captured.exception.seconds, 37)
            self.assertGreaterEqual(API["rate_delay"]({b"x-ratelimit-remaining": b"0",
                                                        b"x-ratelimit-reset": str(int(time.time())+40).encode()}),
                                    39)
            cdn = b"https://release-assets.githubusercontent.com/asset?grant=opaque"
            for bad in (b"http://release-assets.githubusercontent.com/asset",
                        b"https://release-assets.githubusercontent.com.example.org/asset",
                        b"https://release-assets.githubusercontent.com@evil.example/asset",
                        b"https://release-assets.githubusercontent.com:8443/asset",
                        b"https://127.0.0.1/asset"):
                with self.assertRaisesRegex(API["Failure"], "source"):
                    self.request(b"HTTP/2 302 \r\nlocation: " + bad + b"\r\n\r\n", root, redirect=True)
            redirect = b"HTTP/2 302 \r\nlocation: " + cdn + b"\r\n\r\n"
            self.assertEqual(self.request(redirect, root, redirect=True), cdn.decode())
            with self.assertRaisesRegex(API["Failure"], "source"):
                self.request(redirect, root, api=False)

    def test_new_route_per_attempt_without_stale_environment(self):
        response = b"HTTP/2 200 \r\n\r\n"
        attempts = [self.Curl(response + b"partial", code=18), self.Curl(response + b"finished")]
        changes = [{"https_proxy": "http://127.0.0.1:13478", "no_proxy": "localhost"},
                   {"https_proxy": "", "no_proxy": "localhost"}]
        with tempfile.TemporaryDirectory() as root, \
                patch.dict(os.environ, WDECK_UPDATE_ROUTE_PIPE="1", HTTPS_PROXY="stale"), \
                patch.object(sp, "Popen", side_effect=attempts) as curl, \
                patch.object(API["select"], "select", return_value=([1], [], [])), \
                patch.dict(API["http_request"].__globals__, read_command=lambda _: changes.pop(0),
                           emit=lambda **kw: self.assertEqual(kw, {"event": "route"}) if kw.get("event") == "route" else None):
            path = Path(root) / "output"
            API["fetch_http"](API["GITHUB_LATEST"], path, 64, time.monotonic() + 10)
            self.assertEqual(path.read_bytes(), b"finished")
            envs = [c.kwargs["env"] for c in curl.call_args_list]
            self.assertEqual([e["https_proxy"] for e in envs], ["http://127.0.0.1:13478", ""])
            self.assertTrue(all("HTTPS_PROXY" not in e for e in envs))

    def test_network_retry_discards_partial_output_with_one_deadline(self):
        response = b"HTTP/2 200 \r\n\r\n"
        attempts = [self.Curl(response + b"partial", code=18), self.Curl(response + b"finished")]
        end = time.monotonic() + 10
        with tempfile.TemporaryDirectory() as root, patch.object(sp, "Popen", side_effect=attempts) as curl:
            path = Path(root) / "output"
            API["fetch_http"](API["GITHUB_LATEST"], path, 64, end)
            self.assertEqual(path.read_bytes(), b"finished")
            self.assertEqual(curl.call_count, 2)
            timeouts = [c.args[0][c.args[0].index("--max-time") + 1] for c in curl.call_args_list]
            self.assertLess(float(timeouts[1]), float(timeouts[0]))

    def test_asset_follows_one_cdn_redirect_without_api_headers(self):
        cdn = b"https://release-assets.githubusercontent.com/asset?grant=opaque"
        response = b"HTTP/2 302 \r\nlocation: " + cdn + b"\r\n\r\n"
        for payload in (b"HTTP/2 200 \r\n\r\nbundle", response):
            with tempfile.TemporaryDirectory() as root, patch.object(
                    sp, "Popen", side_effect=[self.Curl(response), self.Curl(payload)]) as curl:
                path = Path(root) / "output"
                deadline = time.monotonic() + 10
                if payload == response:
                    with self.assertRaisesRegex(API["Failure"], "source"):
                        API["fetch_http"](API["GITHUB_RELEASES"] + "/assets/3", path, 64,
                                          deadline, api=True, asset=True)
                else:
                    API["fetch_http"](API["GITHUB_RELEASES"] + "/assets/3", path, 64,
                                      deadline, api=True, asset=True)
                    self.assertEqual(path.read_bytes(), b"bundle")
                request, redirected = [call.args[0] for call in curl.call_args_list]
                self.assertIn("Accept: application/octet-stream", request)
                self.assertNotIn("--header", redirected)
                self.assertNotIn(cdn.decode(), redirected)

    def test_rate_limit_wait_is_reported_without_retrying(self):
        limited = self.Curl(b"HTTP/2 429 \r\nretry-after: 80\r\n\r\n")
        with tempfile.TemporaryDirectory() as root, patch.object(sp, "Popen", return_value=limited) as curl:
            with self.assertRaises(API["RateLimit"]) as captured:
                API["fetch_http"](API["GITHUB_LATEST"], Path(root) / "output", 64,
                                  time.monotonic() + 10, api=True)
            self.assertEqual(captured.exception.seconds, 80)
            curl.assert_called_once()

    def test_bounded_body_and_status_errors_are_not_retried_as_downloads(self):
        response = b"HTTP/2 200 \r\n\r\n" + b"X" * 65
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with self.assertRaisesRegex(API["Failure"], "size"):
                self.request(response, root)
            with self.assertRaisesRegex(API["Failure"], "source"):
                self.request(b"HTTP/2 200 \r\nheader: " + b"X" * 16384 + b"\r\n\r\n", root)


if __name__ == "__main__":
    unittest.main()
