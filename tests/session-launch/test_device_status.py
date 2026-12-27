"""Offline tests for the wDeck read-only device check."""

from contextlib import closing, redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


script = Path(__file__).resolve().parents[2] / "tools/device-status.py"
status = SimpleNamespace(**runpy.run_path(str(script)))
globals_ = status.inspect.__globals__


class DeviceStatus(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()

    def sample(self):
        return dict.fromkeys(status.FIELDS) | dict(release="wd-fixture", pid=10, start_ticks=100,
                                                  heartbeat_before=5, heartbeat_after=6,
                                                  formal_library=True, previous_present=True)

    def test_catalog_reads_only_counts_and_the_named_setting(self):
        path = self.root / "library #1.sqlite"
        with closing(sqlite3.connect(path)) as db:
            db.executescript("""
                PRAGMA user_version=8;
                CREATE TABLE library(record);
                INSERT INTO library VALUES ('private-record'), ('another-record');
                CREATE TABLE preferences(name, value);
                INSERT INTO preferences VALUES ('debug_dark_on_usb','true'), ('private-setting','23');
                CREATE TABLE workflow_tasks(data);
                INSERT INTO workflow_tasks VALUES ('{"step":"Source","source":"private"}'),
                    ('{"step":"Source","existing":{"path":"private"}}'),
                    ('{"step":"Source","relocation":{"path":"private"}}'),
                    ('{"step":"Creating"}');
            """)
        expected = dict(schema=8, games=2, import_drafts=1, debug_dark_on_usb=True)
        self.assertEqual(status.read_library(path), expected)
        self.assertEqual(list(self.root.iterdir()), [path])
        self.assertEqual(status.read_library(self.root / "missing.sqlite"), dict.fromkeys(expected))

    def test_wal_sidecars_are_not_created(self):
        path = self.root / "library.sqlite"
        with closing(sqlite3.connect(path)) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=WAL").fetchone(), ("wal",))
            db.execute("CREATE TABLE library(record)")
        self.assertEqual(list(self.root.iterdir()), [path])
        self.assertEqual(status.read_library(path),
                         dict(schema=None, games=None, import_drafts=None, debug_dark_on_usb=None))
        self.assertEqual(list(self.root.iterdir()), [path])

    def test_open_database_is_identified_by_its_kernel_file_identity(self):
        data = self.root / "custom" / "wdeck"
        data.mkdir(parents=True)
        library = data / "library.sqlite"
        library.touch()
        fd = self.root / "proc" / "fd"
        fd.mkdir(parents=True)
        (fd / "4").touch()
        args = (fd.parent, self.root, {"XDG_DATA_HOME": str(data.parent)}, library.stat().st_uid)
        with self.assertRaisesRegex(status.Refused, "library"):
            status.formal_library(*args)
        original_stat = Path.stat

        def proc_stat(path, *args, **kwargs):
            # Linux follows the symbolic FD entry to the open inode.
            if path == fd / "4":
                raise PermissionError
            return original_stat(library if path == fd / "5" else path, *args, **kwargs)

        (fd / "5").touch()
        with patch.object(Path, "stat", proc_stat):
            self.assertEqual(status.formal_library(*args)[0], library)

    def test_heartbeat_selects_the_managed_session_even_when_a_helper_is_active(self):
        live = self.root / "10"
        helper = self.root / "20"
        env = {"WDECK_MANAGED": "1", "WDECK_HEARTBEAT": str(self.root / "wdeck/heartbeat")}
        with patch.dict(os.environ, XDG_RUNTIME_DIR=str(self.root)), patch.dict(
                globals_, beat=lambda *_: (10, 2), process_env=lambda *_: env,
                process_stat=lambda proc, uid: {live: 100, helper: 200}[proc]):
            self.assertEqual(status.find_session(self.root, 7), (live, 100, env))
            env["WDECK_TRIAL"] = "1"
            with self.assertRaisesRegex(status.Refused, "session"):
                status.find_session(self.root, 7)

    def test_probe_rechecks_pid_start_current_and_library_after_heartbeat(self):
        proc = self.root / "10"
        env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.root),
               "WDECK_HEARTBEAT": str(self.root / "wdeck/heartbeat")}
        current = ("wd-fixture", (2, 3))
        library = (self.root / "library.sqlite", (4, 5))
        mocks = dict(find_session=lambda *_: (proc, 100, env), process_env=lambda *_: env,
                     process_stat=lambda *_: 100, installed=lambda *_: current,
                     formal_library=lambda *_: library, read_library=lambda *_: {"games": 2})
        for changed in (None, "process_stat", "installed", "formal_library", "pid"):
            with self.subTest(changed=changed), patch.dict(globals_, mocks), \
                    patch.object(os, "geteuid", return_value=7, create=True), \
                    patch.dict(globals_, beat=lambda *_: beats.pop(0)), \
                    patch.object(status.time, "sleep"):
                beats = [(10, 5), (20 if changed == "pid" else 10, 6)]
                if changed == "pid":
                    with self.assertRaisesRegex(status.Refused, "changed"):
                        status.inspect(None, self.root, self.root)
                elif changed:
                    answers = iter((None,) if changed == "process_stat" else (mocks[changed](), None))
                    with patch.dict(globals_, {changed: lambda *_: next(answers)}), \
                            self.assertRaisesRegex(status.Refused, "changed"):
                        status.inspect(None, self.root, self.root)
                else:
                    report = status.inspect(None, self.root, self.root)
                    self.assertEqual(report["start_ticks"], 100)
                    self.assertEqual((report["heartbeat_before"], report["heartbeat_after"]), (5, 6))
                    self.assertTrue(report["formal_library"])
                    self.assertIsNone(report["main_actual_brightness"])
        with patch.dict(globals_, mocks | {"beat": lambda *_: (10, 5)}), \
                patch.object(os, "geteuid", return_value=7, create=True), \
                patch.object(status.time, "monotonic", side_effect=[0, 8]), \
                self.assertRaisesRegex(status.Refused, "heartbeat"):
            status.inspect(None, self.root, self.root)

    def test_fixed_ssh_command_and_aggregate_status(self):
        known = self.root / "known hosts"
        known.touch()
        sample = json.dumps(self.sample()).encode()
        success = SimpleNamespace(returncode=0, stdout=sample)
        bad = SimpleNamespace(returncode=1, stdout=b"/device/private-user-path")
        output = io.StringIO()
        with patch.object(subprocess, "run", return_value=success) as run, redirect_stdout(output):
            self.assertEqual(status.main(["user@fixture", "--known-hosts", str(known), "--json",
                                          "--expect", "wd-fixture", "--previous", "wd-prior"]), 0)
            command = run.call_args.args[0]
            self.assertEqual(command[-5:], ["--", "user@fixture", "python3", "-IB", "-"])
            self.assertIn("BatchMode=yes", command)
            self.assertIn("StrictHostKeyChecking=yes", command)
            self.assertIn(f'UserKnownHostsFile="{known.as_posix()}"', command)
            self.assertEqual(run.call_args.kwargs["stderr"], subprocess.DEVNULL)
            payload = run.call_args.kwargs["input"]
            self.assertTrue(payload.endswith(b"serve('wd-prior')\n"))
            compile(payload, "<ssh stdin>", "exec")
        self.assertEqual(json.loads(output.getvalue())[0]["device"], "fixture")
        output = io.StringIO()
        with patch.object(subprocess, "run", side_effect=[success, bad]), redirect_stdout(output):
            self.assertEqual(status.main(["first", "second", "--json", "--expect", "wd-other"]), 1)
        self.assertEqual([item["error"] for item in json.loads(output.getvalue())], ["expected", "ssh"])
        self.assertNotIn("private-user", output.getvalue())

    def test_remote_values_are_filtered(self):
        for payload in (b'{"error":"/private/path"}', b'{"path":"/private/path"}',
                        json.dumps(self.sample() | {"release": "../private"}).encode(),
                        json.dumps(self.sample() | {"pid": True}).encode(),
                        json.dumps(self.sample() | {"heartbeat_after": 5}).encode()):
            with self.subTest(payload=payload), self.assertRaisesRegex(status.Refused, "response"):
                status.decode(payload)


if __name__ == "__main__":
    unittest.main()
