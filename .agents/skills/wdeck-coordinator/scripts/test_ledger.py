"""Run with python -IB test_ledger.py. All writes go to temporary fixtures."""
import concurrent.futures
import importlib.util
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("ledger.py").resolve()
spec = importlib.util.spec_from_file_location("ledger", SCRIPT)
ledger = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ledger)


class LedgerTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.path = self.root / "账本 #1.sqlite3"
        self.now = 1_800_000_000
        self.call("init")

    def call(self, *args, actor=None):
        return ledger.run(self.path, ledger.parse(args), self.now, actor=actor)

    def product(self, *args):
        return self.call(*args, actor="product")

    def executor(self, *args):
        return self.call(*args, actor="executor")

    def test_binding_is_additive_and_role_writes_are_separate(self):
        job = self.call("begin", "job", "executor", "plan", "op", "main")
        self.call("pin", "handoff", "new", "existing")
        self.assertEqual(self.call("roles"), {"rev": "new"})
        with self.assertRaises(ValueError):
            self.call("queue")
        with self.assertRaises(ValueError):
            self.call("bind", "new", "same", "same")
        roles = self.call("bind", "new", "product", "executor")
        with self.assertRaises(ValueError):
            self.call("bind", "new", "wrong", "duplicate")
        self.product("pin", "product", "new", "decisions")
        for args in [("begin", "b", "product", "p", "op", "ui"),
                     ("ack", "job", "executor", job["rev"], "wrong"),
                     ("pin", "handoff", "new", "wrong"), ("gc", "--apply"), ("park",)]:
            with self.assertRaises(ValueError):
                self.product(*args)
        with self.assertRaises(ValueError):
            self.executor("pin", "product", "new", "wrong")
        with self.assertRaises(ValueError):
            self.executor("submit", "r", "wrong")
        rev = self.product("submit", "r", "scope")["rev"]
        with self.assertRaises(ValueError):
            self.product("bind", roles["rev"], "other", "next")
        self.call("bind", roles["rev"], "product", "next", actor="next")
        with self.assertRaises(ValueError):
            self.executor("report", "r", rev, "claimed", "late")
        with self.assertRaises(ValueError):
            self.executor("pin", "decisions", "new", "late")
        with self.assertRaises(ValueError):
            self.call("begin", "new", "next", "p", "op", "ui", actor="other")
        self.call("report", "r", rev, "claimed", "ok", actor="next")
        self.assertEqual(self.call("get", "job")["rev"], job["rev"])
        self.assertEqual(self.call("list")["held"], {"main": "job"})
        self.assertEqual(self.call("read", "handoff")["body"], "existing")
        self.assertEqual(self.call("read", "product")["body"], "decisions")
        roles = self.call("roles")
        rebound = self.call("bind", roles["rev"], "other", "next", actor="next")
        self.assertFalse(rebound["parked"])
        self.assertFalse(self.call("submit", "second", "work", actor="other")["wake"])
        adopted = self.call("adopt", "job", "executor", job["rev"], "next", "stopped", actor="next")
        self.assertEqual(adopted["owner"], "next")

    def test_claim_change_block_resume_and_close(self):
        self.call("bind", "new", "product", "executor")
        first = self.product("submit", "r", "version one")
        self.assertTrue(first["wake"])
        with self.assertRaises(sqlite3.IntegrityError):
            self.product("submit", "r", "duplicate")

        def claim(i):
            try:
                return self.executor("report", "r", first["rev"], "claimed", str(i))
            except ValueError as error:
                self.assertIn("stale", str(error))
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            winners = [w for w in pool.map(claim, range(4)) if w]
        self.assertEqual(len(winners), 1)
        rev = winners[0]["rev"]
        for args in [("priority", "r", rev, "5"), ("withdraw", "r", rev, "late"),
                     ("report", "r", rev, "running", "wrong actor")]:
            with self.assertRaises(ValueError):
                self.product(*args)
        running = self.executor("report", "r", rev, "running", "job1")
        pending = self.product("change", "r", running["rev"], "pause")
        self.assertFalse(pending["wake"])
        pending = self.product("change", "r", pending["rev"], "no deploy")
        self.assertEqual(pending["changes"], "pause\nno deploy")
        self.assertEqual(pending["scope"], first["scope"])
        for old in (running, pending):
            with self.assertRaises(ValueError):
                self.executor("report", "r", old["rev"], "done", "ignored")
        blocked = self.executor("report", "r", pending["rev"], "blocked", "stopped",
                                "--ack", "version two")
        self.executor("park")
        reply = self.product("change", "r", blocked["rev"], "resume tests only")
        self.assertTrue(reply["wake"])
        with self.assertRaises(ValueError):
            self.executor("park")
        current = self.executor("report", "r", reply["rev"], "running", "testing",
                                "--ack", "tests only")
        finished = self.executor("report", "r", current["rev"], "done", "passed")
        self.assertEqual(finished["original"], "version one")
        self.assertEqual(finished["scope"], "tests only")
        self.assertEqual(self.call("queue")["requests"], [])
        self.assertEqual(self.call("queue", "--history")["requests"][0]["id"], "r")
        with self.assertRaises(ValueError):
            self.product("change", "r", finished["rev"], "late")

    def test_park_races_submit(self):
        self.call("bind", "new", "product", "executor")
        rev = self.product("submit", "a", "one")["rev"]
        rev = self.executor("report", "a", rev, "claimed", "accepted")["rev"]
        self.executor("report", "a", rev, "cancelled", "stopped")
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            park = pool.submit(self.executor, "park")
            new = pool.submit(self.product, "submit", "b", "two").result()
            if new["wake"]:
                self.assertTrue(park.result()["parked"])
            else:
                with self.assertRaisesRegex(ValueError, "recheck queue"):
                    park.result()
        self.assertEqual(self.call("queue")["requests"][0]["id"], "b")

    def test_priority_paging_limits_and_expiry(self):
        self.call("bind", "new", "product", "executor")
        with self.assertRaises(ValueError):
            self.product("submit", "long", "字" * 1366)
        entries = [self.product("submit", str(i), "测试") for i in range(ledger.QUEUE_LIMIT)]
        with self.assertRaises(ValueError):
            self.product("submit", "extra", "full")
        self.product("priority", "17", entries[17]["rev"], "5")
        self.assertEqual([r["id"] for r in self.call("queue")["requests"][:3]], ["17", "0", "1"])
        self.assertEqual(self.call("queue", "--page", "1")["requests"][0]["id"], "15")
        self.product("withdraw", "1", entries[1]["rev"], "changed mind")
        self.now += 31 * ledger.DAY
        self.product("submit", "extra", "new")
        self.assertEqual(self.call("queue", "--history")["requests"], [])
        self.assertEqual(self.call("request", "0")["state"], "queued")

    def test_concurrent_exclusion(self):
        def claim(i):
            try:
                return self.call("begin", str(i), "main", "A", "op", "odin3")["id"]
            except ValueError as error:
                self.assertIn("held by", str(error))
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            winners = [w for w in pool.map(claim, range(8)) if w]
        self.assertEqual(len(winners), 1)
        with self.assertRaises(ValueError):
            self.call("begin", "b", "o", "B", "op2", "input", "odin3")
        self.assertEqual(self.call("list")["held"], {"odin3": winners[0]})
        with self.assertRaises(ValueError):
            self.call("get", "b")

    def test_active_pages_and_independent_devices(self):
        for scope in sorted(ledger.SCOPES):
            self.call("begin", scope, "one", "plan", "OP", scope)
        first = self.call("list")
        last = self.call("list", "--page", "1")
        self.assertTrue(first["has_more"])
        self.assertFalse(last["has_more"])
        self.assertEqual(set(first["held"]), ledger.SCOPES)
        self.assertEqual({x["id"] for x in first["jobs"] + last["jobs"]}, ledger.SCOPES)
        with self.assertRaisesRegex(ValueError, "one job per device"):
            self.call("begin", "batch", "o", "plan", "op", "odin3", "pocket-ds")

    def test_disconnect_takeover_and_delayed_result(self):
        old = self.call("begin", "a", "one", "plan", "install", "odin3")["rev"]
        self.now += 40 * ledger.DAY
        self.assertEqual(self.call("list")["stale"], ["a"])
        self.assertEqual(self.call("gc", "--apply")["jobs"], [])
        new = self.call("adopt", "a", "one", old, "two", "old writer stopped")
        self.assertEqual(new["intent"], "install")
        for command in [("ack", "a", "one", old, "late"),
                        ("ack", "a", "one", new["rev"], "wrong owner"),
                        ("prepare", "a", "two", new["rev"], "install again"),
                        ("close", "a", "two", new["rev"], "done", "early")]:
            with self.assertRaises(ValueError):
                self.call(*command)
        ready = self.call("ack", "a", "two", new["rev"], "installed")
        with self.assertRaises(ValueError):
            self.call("note", "a", "two", new["rev"], "late")
        pending = self.call("prepare", "a", "two", ready["rev"], "switch")
        self.assertNotIn("receipt", pending)
        self.assertEqual(pending["previous_receipt"], "installed")
        ready = self.call("ack", "a", "two", pending["rev"], "running")
        self.call("close", "a", "two", ready["rev"], "done", "running X fallback Y")
        self.assertFalse(self.call("list")["held"])
        with self.assertRaises(sqlite3.IntegrityError):
            self.call("begin", "a", "two", "plan", "duplicate", "odin3")
        self.now += 31 * ledger.DAY
        self.assertEqual(self.call("gc")["jobs"], ["a"])
        self.assertEqual(self.call("get", "a")["state"], "done")
        self.call("gc", "--apply")
        self.assertEqual(self.call("read", "device.odin3")["body"], "running X fallback Y")

    def test_retention_and_size(self):
        self.call("begin", "live", "owner", "p", "op", "ui")
        for name in ("handoff", "session.ui", "session.input"):
            self.call("pin", name, "new", "summary")
        self.now += 40 * ledger.DAY
        db = sqlite3.connect(self.path)
        try:
            with db:
                db.executemany("""INSERT INTO job(id,owner,rev,updated,state,plan,intent,resources,closed_order)
                    VALUES(?,'test','rev',?,'done','p','i','ui',?)""",
                               ((str(i), self.now, i + 1) for i in range(10000)))
            self.assertEqual(len(self.call("gc")["jobs"]), ledger.BATCH)
            self.call("pin", "decisions", "new", "d")
            self.assertEqual(db.execute("SELECT count(*) FROM job").fetchone()[0],
                             10001 - ledger.BATCH)
            while self.call("gc", "--apply")["jobs"]:
                pass
            self.assertEqual(db.execute("SELECT count(*) FROM job").fetchone()[0], ledger.KEEP + 1)
            self.assertEqual(len(self.call("list", "--history")["jobs"]), 16)
            self.assertTrue(self.call("list", "--history")["has_more"])
            self.assertFalse(self.call("list", "--history", "--page", "15")["has_more"])
            self.assertEqual(self.call("get", "9999")["state"], "done")
            for key in ("0000", "0001"):
                rev = self.call("begin", key, "owner", "p", "op", "main")["rev"]
                rev = self.call("ack", key, "owner", rev, "verified")["rev"]
                self.call("close", key, "owner", rev, "done", "receipt")
                self.assertEqual(self.call("get", key)["note"], "receipt")
                self.now -= 100
            self.assertEqual(self.call("get", "live")["state"], "pending")
            self.assertEqual(self.call("list")["pins"], ["decisions", "handoff", "session.ui"])
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchone()[0], "ok")
        finally:
            db.close()
        with self.assertRaises(ValueError):
            self.call("begin", "x", "owner", "长" * 513, "op", "main")
        with self.assertRaises(ValueError):
            self.call("pin", "handoff", "stale", "bad")
        self.assertEqual(self.call("read", "handoff")["body"], "summary")

    def test_missing_corrupt_and_unsupported(self):
        with self.assertRaises(FileExistsError):
            self.call("init")
        self.path = self.root / "missing"
        with self.assertRaises(ValueError):
            self.call("list")
        self.assertFalse(self.path.exists())
        self.path.write_bytes(b"broken")
        with self.assertRaises(sqlite3.DatabaseError):
            self.call("gc", "--apply")
        self.assertEqual(self.path.read_bytes(), b"broken")
        self.path = self.root / "unknown"
        self.path.touch()
        with self.assertRaises(ValueError):
            self.call("list")

    def test_linked_worktree_cli(self):
        repo = self.root / "first"
        other = self.root / "other"
        repo.mkdir()

        def run(cwd, *cmd):
            return subprocess.check_output(cmd, cwd=cwd, encoding="utf8").strip()

        def cli(cwd, *args):
            raw = run(cwd, sys.executable, "-IB", SCRIPT, *args)
            self.assertTrue(raw.isascii())
            return json.loads(raw)

        run(repo, "git", "init", "-q")
        run(repo, "git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
            "-c", "commit.gpgsign=false", "commit", "-qm", "base", "--allow-empty")
        run(repo, "git", "worktree", "add", "-q", "--detach", other)
        cli(repo, "init")
        cli(other, "begin", "task", "owner", "掌机部署 ⏳", "OP", "main")
        self.assertEqual(cli(repo, "get", "task")["plan"], "掌机部署 ⏳")
        self.assertEqual(cli(repo, "list")["held"], {"main": "task"})
        cli(repo, "bind", "new", "p", "e")
        output = subprocess.check_output(
            [sys.executable, "-IB", SCRIPT, "submit", "r", "需求"], cwd=other,
            env=dict(os.environ, CODEX_THREAD_ID="p"))
        self.assertTrue(json.loads(output)["wake"])
        self.assertEqual(cli(repo, "request", "r")["scope"], "需求")


if __name__ == "__main__":
    unittest.main()
