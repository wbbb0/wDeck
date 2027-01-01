#!/usr/bin/python3
"""Opt-in offline acceptance test for real, native Linux wDeck bundles.

Run as a disposable numeric account in a private network namespace with only
loopback. Give --scratch a private directory owned by that account. Packages
are read-only inputs copied into the isolated test as needed. Supply two
different release trees. See
tests/updates/README.md for two-version, foreign-target and rollback checks.

    timeout -k 10s 300s python3 -I -B tests/updates/test_real_release.py A.tar.xz B.tar.xz --scratch /private/work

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
import tarfile
import tempfile
import unittest

FIXTURE = runpy.run_path(str(Path(__file__).with_name("test_frontend.py")))
TOOLS = FIXTURE["TOOLS"]
TARGETS = FIXTURE["INSTALL"]["TARGETS"]
Installer = runpy.run_path(str(TOOLS.parent / "tests/session-launch/test_install.py"))["Installer"]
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

    def __init__(self, base, next_release, scratch, old_tools):
        super().__init__()
        self.old_tools = old_tools
        self.target = TARGETS[os.uname().machine]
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
        installer = (*PY, (self.old_tools or TOOLS) / "install-armada.py")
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
                         self.target + "\n")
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

    def boot(self, release=None):
        observed = self.call(running=release)
        return self.call("activate", running=release) if "active" in observed else observed

    def install_next(self, bootstrap):
        if bootstrap:
            self.run_tool(*PY, TOOLS / "wdeck-update.py", "direct", self.feed, NEXT)
        else:
            self.call("install", self.call("check")["install"])

    def runTest(self):
        first_hash, next_hash = sha(self.base_input), sha(self.next_input)
        self.assertNotEqual(first_hash, next_hash, "the two archives are identical")
        self.install_first(first_hash)
        if self.old_tools:
            for name in ("install-armada.py", "wdeck-update.py"):
                self.assertEqual(sha(self.old / "platform/armada" / name), sha(self.old_tools / name))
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
                         (self.target, next_hash, self.schema))

        # An old updater rejects a newer manifest before it can issue an offer.
        old_api = runpy.run_path(str(self.old / "platform/armada/install-armada.py"))
        migration = manifest.get("min_updater", 1) > old_api.get("UPDATER_VERSION", 1)
        if migration:
            self.call("check", error="malformed")
            self.selection(FIRST, FIRST, None, high=11)
        else:
            offer = self.call("check")
            self.assertEqual(offer["candidate"], NEXT)
        # A compatible manifest can also describe a wider ARM file set.
        old_installer = (self.old_tools / "install-armada.py").read_text() if self.old_tools else ""
        with tarfile.open(self.next_input, "r:xz") as package:
            new_members = {item.name for item in package.getmembers()}
        bootstrap = (self.target == "armada-aarch64" and self.old_tools is not None and
                     ("ARM_HANDOFF" not in old_installer or
                      "platform/armada/manager-session.py" in new_members and "ARM_MANAGER" not in old_installer))
        if migration:
            bootstrap = True
            self.install_next(bootstrap)
        elif bootstrap:
            self.call("install", offer["install"], error="invalid")
            self.install_next(bootstrap)
        else:
            self.call("install", offer["install"], permission=False, error="cancelled")
            staged = self.selection(FIRST, FIRST, None)
            self.assertEqual(staged["prepared"]["tag"], NEXT)
        persisted_tree = (self.new.stat().st_dev, self.new.stat().st_ino, sha(self.new / "SHA256SUMS"))
        self.assertEqual(persisted_tree[-1], manifest["tree"])
        if not bootstrap:
            self.install_next(bootstrap)
        self.selection(NEXT, FIRST, None)
        # B failed before it could start. Use the independently supplied tools,
        # without executing anything from B, then repeat the normal update.
        rescue = (*PY, TOOLS / "wdeck-update.py", "recover")
        self.assertEqual(json.loads(self.run_tool(*rescue).stdout)["target"], FIRST)
        self.run_tool(*rescue, FIRST)
        self.selection(FIRST, FIRST, None)
        # Exercise signed direct installation and withdrawal on the same
        # journal before retrying through the original registered source.
        self.install_next(True)
        self.selection(NEXT, FIRST, None)
        if bootstrap:
            self.run_tool(*rescue, FIRST)
        else:
            self.call("rollback", self.call()["rollback"])
        self.selection(FIRST, FIRST, None)
        self.install_next(bootstrap)
        self.selection(NEXT, FIRST, None)
        running = self.boot(self.new)
        self.selection(NEXT, NEXT, FIRST)

        offline = self.feed.with_name("feed-offline")
        self.feed.rename(offline)
        self.call("rollback", running["rollback"], running=self.new)
        self.selection(FIRST, NEXT, FIRST)
        restarted = self.boot()
        self.assertNotIn("rollback", restarted)
        self.selection(FIRST, FIRST, NEXT)
        self.call("check", error="source")

        offline.rename(self.feed)
        self.bundle.unlink()
        if migration:
            self.call("check", error="malformed")
        else:
            error = "candidate-changed" if "active" in restarted else "changed"
            self.call("install", offer["install"], error=error)
        self.selection(FIRST, FIRST, NEXT)
        self.install_next(bootstrap)
        self.selection(NEXT, FIRST, NEXT)
        self.boot(self.new)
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


class RealRollback(Installer):
    """The target may be a fixture. Only the unmodified candidate may verify it."""

    cli_timeout = 150

    def __init__(self, scratch, candidate, identity, previous):
        super().__init__()
        self.scratch = scratch
        self.archives = {7: previous, 8: candidate}
        self.identity = identity

    def pack(self, *, library_version=1):
        archive = self.archives.get(library_version)
        if archive is not None:
            self.bundle = archive
            return sha(archive)
        self.bundle = self.home / "fixture.tar.xz"
        return super().pack(library_version=library_version)

    def runTest(self):
        root = self.home / "测试安装 A"
        entry = "bin/game.exe"
        (root / entry).parent.mkdir(parents=True)
        write_private(root / entry, b"identical fixture entry\n")
        env = {"HOME": str(self.home), "XDG_RUNTIME_DIR": str(self.runtime),
               "XDG_DATA_HOME": str(self.home / ".local/share"), "TMPDIR": str(self.home),
               "PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8"}
        proof = subprocess.run(
            [self.identity, "--ignored", "--exact", "print_rollback_origin", "--nocapture",
             "--test-threads=1"], env={**env, "WDECK_ROLLBACK_ROOT": str(root)},
            timeout=20, capture_output=True, text=True)
        self.assertEqual(proof.returncode, 0, proof.stdout + proof.stderr)
        marker = "WDECK_ROLLBACK_ORIGIN="
        line, = [line for line in proof.stdout.splitlines() if marker in line]
        origin = json.loads(line.partition(marker)[2])
        self.assertEqual(origin["inode"], root.stat().st_ino)
        binding = {"root": str(root), "entry": entry, "origin": origin}
        record = json.dumps({"install": binding})
        previous, digest, game = self._filesystem_upgrade(8, 7, game=record)
        for version in self.archives:
            release = self.root / f"releases/v{version}"
            self.assertEqual((release / "platform/armada/library-version").read_text(), f"{version}\n")
        selected = self.root / "releases/v8"
        self.assertEqual(self.current.resolve(strict=True), selected)
        save = self.root / "saves/game/save.bin"
        save.parent.mkdir(parents=True)
        write_private(save, b"saved before rollback\n")
        protected = {p: file_identity(p) for p in (save, previous, selected / "bin/wdeck-session")}

        def verify(expected):
            result = subprocess.run(
                [selected / "bin/wdeck-session", "--verify-rollback-installations"],
                input=json.dumps([binding]), text=True, timeout=20, capture_output=True, env=env)
            self.assertEqual(result.returncode, expected, result.stderr)

        verify(0)
        original = self.home / "original"
        root.rename(original)
        (root / entry).parent.mkdir(parents=True)
        shutil.copyfile(original / entry, root / entry)
        self.assertNotEqual(original.stat().st_ino, root.stat().st_ino)
        verify(1)
        unchanged = file_identity(self.library)
        rejected = self.run_cli("v7", success=False, restore=True)
        self.assertIn("a rollback installation does not match its recorded disk location", rejected.stderr)
        self.assertEqual(self.current.resolve(strict=True), selected)
        self.assertEqual(file_identity(self.library), unchanged)
        with closing(sqlite3.connect(self.library.as_uri() + "?mode=ro", uri=True)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (8,))
            self.assertEqual(db.execute("SELECT record FROM library").fetchall(), [(record,)])
            self.assertEqual(db.execute("SELECT value FROM preferences").fetchall(), [("new-theme",)])
        self.assertFalse(list(self.root.glob(".current-*")))
        self.assertFalse(list(self.root.glob("library-v8-*.sqlite")))
        root.rename(self.home / "replacement")
        original.rename(root)
        verify(0)
        self._restore_filesystem(8, 7, previous, digest, game)
        kept, = self.root.glob("library-v8-*.sqlite")
        with closing(sqlite3.connect(kept.as_uri() + "?mode=ro", uri=True)) as db:
            self.assertEqual(db.execute("SELECT record FROM library").fetchall(), [(record,)])
        for path, identity in protected.items():
            self.assertEqual(file_identity(path), identity)
        target = "supplied v7 archive" if self.archives[7] else "synthetic v7 marker"
        print(f"Rollback from real v8 to {target} on fixture databases: replacement rejected, original restored")


def inspect_pair(base, upgrade, old_tools, target):
    """Validate both archives without executing or extracting foreign binaries."""
    inspectors = [runpy.run_path(str(directory / "sign-update.py")) for directory in (old_tools, TOOLS)]
    check = unittest.TestCase()
    trees = []
    for archive, tools in ((base, old_tools), (upgrade, TOOLS)):
        new = inspectors[1]["inspect_package"](archive)
        v2 = "release-layout.json" in new[1]
        old_supports_v2 = inspectors[0]["api"]["INSTALL"].get("UPDATER_VERSION", 1) >= 2
        if v2 and not old_supports_v2:
            with check.assertRaises(SystemExit):
                inspectors[0]["inspect_package"](archive)
        else:
            check.assertEqual(inspectors[0]["inspect_package"](archive), new)
        release, hashes = new
        check.assertEqual(release["target"], target)
        for name in ("install-armada.py", "wdeck-update.py"):
            check.assertEqual(hashes["platform/armada/" + name], sha(tools / name))
        trees.append(release["tree"])
        total = largest = 0
        with tarfile.open(archive, "r|xz") as bundle:
            for member in bundle:
                if not member.isreg():
                    continue
                for inspector in (inspectors[1:] if v2 else inspectors):
                    executables = inspector["api"]["INSTALL"]["EXECUTABLES"]
                    check.assertEqual(bool(member.mode & 0o100), member.name in executables, member.name)
                check.assertFalse(member.mode & 0o022, member.name)
                total += member.size
                largest = max(largest, member.size)
        reserved = max(i["api"]["MAX_BYTES"] + i["api"]["RESERVE"] for i in inspectors)
        print(json.dumps({**release, "files": len(hashes) + 1, "largest": largest,
                          "old_format_rejected": v2 and not old_supports_v2,
                          "unpacked": total, "minimum_free": release["size"] + reserved}))
    check.assertNotEqual(*trees, "the two release trees are identical")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("upgrade", type=Path)
    parser.add_argument("--old-tools", type=Path, help="retained tools directory matching the base package")
    parser.add_argument("--inspect-only", choices=TARGETS.values(), help="static two-version package checks")
    parser.add_argument("--scratch", type=Path)
    parser.add_argument("--rollback-identity", type=Path, help="native rollback_identity test executable")
    parser.add_argument("--rollback-base", type=Path, help="real v7 target instead of the synthetic marker")
    args = parser.parse_args()
    old_tools = args.old_tools.resolve(strict=True) if args.old_tools else None
    base = args.base.resolve(strict=True)
    next_release = args.upgrade.resolve(strict=True)
    previous = args.rollback_base.resolve(strict=True) if args.rollback_base else None
    for path in (base, next_release, previous):
        if path is not None and not (path.is_file() and path.name.endswith(".tar.xz")):
            parser.error("inputs must be regular .tar.xz package files")
    if previous and not args.rollback_identity:
        parser.error("--rollback-base requires --rollback-identity")
    if args.inspect_only:
        if not old_tools or args.rollback_identity:
            parser.error("--inspect-only requires two packages and --old-tools, without rollback execution")
        inspect_pair(base, next_release, old_tools, args.inspect_only)
        return 0
    if not args.scratch:
        parser.error("--scratch is required for native execution")
    if os.getuid() == 0 or os.getuid() != os.geteuid():
        parser.error("run as a disposable non-root numeric account")
    if os.uname().machine not in TARGETS or any(name != "lo" for _, name in socket.if_nameindex()):
        parser.error("requires supported native Linux in a private network namespace with only loopback")
    scratch = args.scratch.resolve(strict=True)
    if (args.scratch != scratch or not scratch.is_dir()
            or scratch.stat().st_uid != os.getuid() or scratch.stat().st_mode & 0o077):
        parser.error("--scratch must be an absolute private directory owned by this account")
    os.umask(0o077)
    suite = unittest.TestSuite([RealRelease(base, next_release, scratch, old_tools)])
    if args.rollback_identity:
        identity = args.rollback_identity.resolve(strict=True)
        suite.addTest(RealRollback(scratch, next_release, identity, previous))
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
