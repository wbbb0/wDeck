#!/usr/bin/python3
"""Opt-in offline acceptance test for real, same-schema x86_64 wDeck bundles.

Run as a disposable numeric account in a private network namespace with only
loopback. Give --scratch a private directory owned by that account. Packages
are read-only inputs copied into the isolated test as needed. The optional
second package defaults to a second label for the first archive.

    timeout -k 10s 300s python3 -I -B tests/updates/test_real_release.py A.tar.xz [B.tar.xz] --scratch /private/work

Run the script from the source version that supplies install-armada.py and
sign-update.py for the packages. A temporary SQLite fixture and a scratch
Ed25519 key are created inside the disposable tree. The signed updater from
each installed release handles its own startup confirmation. Full frontend
login and graphics are outside this check.

Wrong ELF/architecture and incompatible schema are also covered by
test_install.py::test_platform_manifest_and_legacy_rollbacks and
test_frontend.py::test_wrong_architecture_and_schema_guard.
"""

import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import runpy
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import unittest

FIXTURE = runpy.run_path(str(Path(__file__).with_name("test_frontend.py")))
TOOLS = FIXTURE["TOOLS"]
PY = FIXTURE["PY"]
sha = FIXTURE["sha"]
write_private = FIXTURE["write_private"]
FIRST, NEXT = "real-release-a", "real-release-b"


def file_identity(path):
    info = path.stat()
    return info.st_dev, info.st_ino, sha(path)


class RealRelease(unittest.TestCase):
    call = FIXTURE["Frontend"].call
    tool = FIXTURE["Frontend"].tool
    enroll = FIXTURE["Frontend"].enroll

    def __init__(self, base, next_release, scratch):
        super().__init__()
        self.base_input = base
        self.next_input = next_release
        self.scratch = scratch

    def setUp(self):
        case = self.enterContext(tempfile.TemporaryDirectory(prefix="wdeck-real-", dir=self.scratch))
        root = Path(case)
        self.home = root / "home"
        self.data = root / "data"
        self.feed = root / "feed"
        config, cache, runtime, tmp = (root / p for p in ("config", "cache", "runtime", "tmp"))
        for folder in (self.home, self.data, self.feed, config, cache, runtime, tmp):
            folder.mkdir(mode=0o700)
        self.env = {
            "HOME": str(self.home), "XDG_DATA_HOME": str(self.data), "XDG_CONFIG_HOME": str(config),
            "XDG_CACHE_HOME": str(cache), "XDG_RUNTIME_DIR": str(runtime), "TMPDIR": str(tmp),
            "PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8",
        }
        self.base = self.home / ".local/share/wdeck"
        self.releases = self.base / "releases"
        self.current = self.base / "current"
        self.state = self.base / "update-state.json"
        self.old = self.releases / FIRST
        self.new = self.releases / NEXT
        self.database = self.data / "wdeck/library.sqlite"
        self.saved_game = self.database.parent / "saves/fixture/save.bin"
        self.private = root / "test-publisher.pem"
        self.public = root / "test-publisher.pub"
        self.bundle = self.feed / (NEXT + ".tar.xz")

    def run_tool(self, *args, check=True):
        result = subprocess.run(args, env=self.env, capture_output=True, text=True, timeout=150)
        if check and result.returncode:
            self.fail(f"{Path(args[0]).name} exited {result.returncode}\n"
                      f"{result.stdout[-3000:]}{result.stderr[-3000:]}")
        return result

    def install_first(self, digest):
        installer = (*PY, TOOLS / "install-armada.py")
        malformed = self.home / "not-a-package.tar.xz"
        write_private(malformed, b"This disposable file is not an XZ package.\n")
        bad = self.run_tool(*installer, "malformed", "--archive", malformed,
                            "--sha256", sha(malformed), check=False)
        self.assertNotEqual(bad.returncode, 0)
        self.assertFalse(self.current.is_symlink())
        self.assertFalse((self.releases / "malformed").exists())
        self.run_tool(*installer, FIRST, "--archive", self.base_input, "--sha256", digest)
        self.assertEqual(self.current.resolve(strict=True), self.old)
        self.assertEqual((self.old / "platform/armada/build-target").read_text(),
                         "gamescope-x86_64\n")
        self.assertEqual(list(self.releases.iterdir()), [self.old])

    def create_library(self):
        self.saved_game.parent.mkdir(parents=True, mode=0o700)
        write_private(self.saved_game, b"isolated save bytes\n")
        self.schema = int((self.old / "platform/armada/library-version").read_text())
        with closing(sqlite3.connect(self.database)) as db:
            db.execute(f"PRAGMA user_version={self.schema}")
            db.execute("CREATE TABLE fixture (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
            db.execute("INSERT INTO fixture VALUES (27, '离线回退夹具')")
            db.commit()
        self.database.chmod(0o600)
        self.protected = {p: file_identity(p) for p in (self.database, self.saved_game)}

    def selection(self, selected, active, previous, high=12):
        self.assertEqual(self.current.readlink(), Path("releases") / selected)
        self.assertEqual(self.current.resolve(strict=True), self.releases / selected)
        state = json.loads(self.state.read_bytes())
        tag = lambda entry: entry["tag"] if entry else None
        self.assertEqual([tag(state[name]) for name in ("current", "active", "previous")],
                         [selected, active, previous])
        self.assertEqual(state["high"], high)
        for path, original in self.protected.items():
            self.assertEqual(file_identity(path), original)
        for suffix in ("-wal", "-shm", "-journal"):
            self.assertFalse(self.database.with_name(self.database.name + suffix).exists())
        return state

    def runTest(self):
        first_hash, next_hash = sha(self.base_input), sha(self.next_input)
        self.install_first(first_hash)
        self.create_library()
        self.run_tool("/usr/bin/openssl", "genpkey", "-algorithm", "ED25519", "-out", self.private)
        self.run_tool("/usr/bin/openssl", "pkey", "-in", self.private, "-pubout", "-out", self.public)
        self.enroll()
        self.selection(FIRST, FIRST, None, high=11)
        shutil.copyfile(self.next_input, self.bundle)
        self.run_tool(*PY, TOOLS / "sign-update.py", self.bundle, "--channel", "stable",
                      "--serial", "12", "--signing-key", self.private)
        self.private.unlink()
        manifest = json.loads((self.feed / "release.json").read_bytes())
        self.assertEqual((manifest["target"], manifest["sha256"], manifest["schema"]),
                         ("gamescope-x86_64", next_hash, self.schema))

        offer = self.call("check")
        self.assertEqual(offer["candidate"], NEXT)
        self.call("install", offer["install"], permission=False, error="cancelled")
        staged = self.selection(FIRST, FIRST, None)
        self.assertEqual(staged["prepared"]["tag"], NEXT)
        persisted_tree = (self.new.stat().st_dev, self.new.stat().st_ino, sha(self.new / "SHA256SUMS"))
        self.assertEqual(persisted_tree[-1], manifest["tree"])
        self.call("install", self.call("check")["install"])
        self.selection(NEXT, FIRST, None)
        # B failed before it could start. Use the independently supplied tools,
        # without executing anything from B, then repeat the normal update.
        rescue = (*PY, TOOLS / "wdeck-update.py", "recover")
        self.assertEqual(json.loads(self.run_tool(*rescue).stdout)["target"], FIRST)
        self.run_tool(*rescue, FIRST)
        self.selection(FIRST, FIRST, None)
        self.call("install", self.call("check")["install"])
        self.selection(NEXT, FIRST, None)
        running = self.call(running=self.new)
        self.selection(NEXT, NEXT, FIRST)

        offline = self.feed.with_name("feed-offline")
        self.feed.rename(offline)
        self.call("rollback", running["rollback"], running=self.new)
        self.selection(FIRST, NEXT, FIRST)
        restarted = self.call()
        self.assertNotIn("rollback", restarted)
        self.selection(FIRST, FIRST, NEXT)
        self.call("check", error="source")

        offline.rename(self.feed)
        self.bundle.unlink()
        self.call("install", offer["install"], error="changed")
        self.selection(FIRST, FIRST, NEXT)
        self.call("install", self.call("check")["install"])
        self.selection(NEXT, FIRST, NEXT)
        self.call(running=self.new)
        self.selection(NEXT, NEXT, FIRST)
        self.assertEqual(
            (self.new.stat().st_dev, self.new.stat().st_ino, sha(self.new / "SHA256SUMS")),
            persisted_tree,
        )
        with closing(sqlite3.connect(self.database.as_uri() + "?mode=ro", uri=True)) as db:
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchall(), [("ok",)])
            self.assertEqual(db.execute("SELECT * FROM fixture").fetchall(), [(27, "离线回退夹具")])
        self.assertEqual((sha(self.base_input), sha(self.next_input)), (first_hash, next_hash))
        self.assertFalse((self.base / "update-work.json").exists())
        self.assertEqual(set(self.releases.iterdir()), {self.old, self.new})
        print(f"Packages verified: {first_hash} -> {next_hash}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("upgrade", nargs="?", type=Path)
    parser.add_argument("--scratch", type=Path, required=True)
    args = parser.parse_args()
    if os.getuid() == 0 or os.getuid() != os.geteuid():
        parser.error("run as a disposable non-root numeric account")
    if os.uname().machine != "x86_64" or any(name != "lo" for _, name in socket.if_nameindex()):
        parser.error("requires x86_64 Linux in a private network namespace with only loopback")
    scratch = args.scratch.resolve(strict=True)
    if (args.scratch != scratch or not scratch.is_dir()
            or scratch.stat().st_uid != os.getuid() or scratch.stat().st_mode & 0o077):
        parser.error("--scratch must be an absolute private directory owned by this account")
    base = args.base.resolve(strict=True)
    next_release = args.upgrade.resolve(strict=True) if args.upgrade else base
    if not all(p.is_file() and p.name.endswith(".tar.xz") for p in (base, next_release)):
        parser.error("inputs must be regular .tar.xz package files")
    os.umask(0o077)
    suite = unittest.TestSuite([RealRelease(base, next_release, scratch)])
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
