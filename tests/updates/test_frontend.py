#!/usr/bin/python3
"""All state, keys, executables and the update feed are disposable fixtures."""
import hashlib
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
             before=None):
        with sp.Popen([*PY, self.tool(running)], env=self.env, text=True, stdin=sp.PIPE,
                      stdout=sp.PIPE, stderr=sp.PIPE) as child:
            meta = self.database.stat()
            child.stdin.write(json.dumps({"op": op, "proof": proof,
                                         "library": [meta.st_dev, meta.st_ino]}) + "\n")
            child.stdin.flush()
            events = []
            for line in child.stdout:
                event=json.loads(line)
                events.append(event)
                if event["event"] == "ready":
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
        import fcntl
        self.call("install", self.call("check")["install"])
        sp.run([*PY, TOOLS / "install-armada.py", self.old.name],
               env=self.env, capture_output=True, timeout=45, check=True)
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
        self.call(running=running)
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
        self.assertNotIn("previous", self.call())
        self.offline(running.name, error="no-fallback")
        self.assertEqual(json.loads(self.state.read_bytes())["high"], 13)
        self.assertEqual(sha(self.database), self.initial)

    def test_offline_cancelled_third_version_still_allows_the_booted_predecessor(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call(running=running)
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

    def test_offline_recovery_can_withdraw_a_failed_rollback_without_executing_it(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / self.new.name
        offer = self.call(running=current)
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
        self.call(running=running)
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
        self.assertEqual(self.call()["selected"], older)
        self.offline(newer, error="no-fallback")

    def test_offline_two_unusable_releases_may_skip_to_a_booted_older_copy(self):
        self.call("install", self.call("check")["install"])
        running = self.releases / self.new.name
        self.call(running=running)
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
        self.call("install",update["install"],error="changed")
        self.call("install",self.call("check")["install"])
        prior=self.call(running=target)
        self.assertEqual(prior["previous"],self.old.name)
        selected=self.call("rollback",prior["rollback"],running=target)
        self.assertEqual(self.current.resolve(),self.old)
        self.call("rollback",selected["rollback"],running=target)
        self.assertEqual(self.current.resolve(),target)
        self.assertEqual(sha(self.database),self.initial)

    def test_booted_rollback_needs_fresh_manifest_to_select_newer_release(self):
        self.call("install", self.call("check")["install"])
        current = self.releases / "fixture-b"
        back = self.call(running=current)["rollback"]
        chosen = self.call("rollback", back, running=current)
        self.assertIn("rollback", chosen)  # still running B, can withdraw
        prior = self.call()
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
        self.call(running=current)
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

    @unittest.skipUnless(os.getenv("WD_UPDATE_BRIDGE"), "offline X11 suite only")
    def test_frontend_actor(self):
        env = dict(os.environ, WD_FRONTEND_HOME=str(self.home), WD_FRONTEND_DATA=str(self.data),
                   XDG_CONFIG_HOME=str(self.home / ".config"))
        sp.run(["cargo", "test", "--locked", "-p", "wdeck-session", "frontend_actor_bridge", "--",
                "--ignored", "--nocapture"], env=env, check=True, timeout=240)
        self.assertEqual(self.current.resolve(), self.old)
        self.assertEqual(sha(self.database), self.initial)


if __name__ == "__main__":
    unittest.main()
