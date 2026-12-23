#!/usr/bin/env python3
"""Install or roll back in a private HOME using synthetic package contents."""
import hashlib
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import unittest

INSTALL = Path(__file__).resolve().parents[2] / "tools/install-armada.py"
SPEC = runpy.run_path(str(INSTALL))

class Installer(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.root = self.home / ".local/share/wdeck"
        self.current = self.root / "current"
        self.bundle = self.home / "fixture.tar.xz"

    def pack(self, omit=None, extra=None, forged=False):
        names = (SPEC["FILES"] | SPEC["OPTIONAL"]) - {"SHA256SUMS", omit}
        binary = Path("/usr/bin/true").read_bytes()
        manifest = []
        with tarfile.open(self.bundle, "w:xz", preset=1) as archive:
            def add(name, data):
                info = tarfile.TarInfo(name)
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
            for name in sorted(names):
                data = binary if name.startswith("bin/") else b"#!/bin/sh\nexit 0\n"
                add(name, data)
                manifest.append(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
            if forged:
                manifest[0] = "0"*64 + manifest[0][64:]
            add("SHA256SUMS", "".join(manifest).encode("ascii"))
            if extra:
                archive.addfile(extra)
        return hashlib.sha256(self.bundle.read_bytes()).hexdigest()

    def run_cli(self, tag, sha=None, success=True):
        cmd = [sys.executable, "-I", "-B", str(INSTALL), tag]
        if sha is not None:
            cmd += ["--archive", str(self.bundle), "--sha256", sha]
        result = subprocess.run(cmd, env={**os.environ, "HOME": str(self.home)},
                                text=True, capture_output=True, timeout=30)
        self.assertEqual(success, result.returncode == 0, result.stderr[-500:])
        return result

    def two_releases(self):
        sha = self.pack()
        self.run_cli("one", sha)
        self.run_cli("two", sha)
        self.assertEqual(self.current.readlink(), Path("releases/two"))
        return self.root / "releases/one"

    def test_install_select_and_reselect_without_touching_user_data(self):
        old = self.two_releases()
        db = self.root / "library.sqlite"
        db.write_bytes(b"independent")
        self.run_cli("one")
        self.assertTrue((old / "bin/wdeck-home").stat().st_mode & 0o100)
        self.assertEqual(self.current.resolve(), old)
        self.run_cli("one", self.pack(), success=False)
        self.run_cli("missing", success=False)
        self.run_cli("../elsewhere", success=False)
        self.assertEqual(self.current.resolve(), old)
        self.assertEqual(db.read_bytes(), b"independent")
        self.assertEqual(list(self.root.glob(".current-*")), [])

    def test_failed_install_leaves_old_version_and_no_staging(self):
        sha = self.pack()
        self.run_cli("keep", sha)
        link = tarfile.TarInfo("bin/not-allowed")
        link.type = tarfile.SYMTYPE
        link.linkname = "/etc/passwd"
        self.run_cli("bad", "0" * 64, success=False)
        for opts in (dict(forged=True), dict(omit="bin/wdeck-session"),
                     dict(extra=link), dict(extra=tarfile.TarInfo("../unwanted"))):
            self.run_cli("bad", self.pack(**opts), success=False)
            self.assertEqual(self.current.readlink(), Path("releases/keep"))
            self.assertEqual([p.name for p in (self.root / "releases").iterdir()], ["keep"])
            self.assertFalse((self.home / "unwanted").exists())

    def test_rollback_checks_execution_and_ownership_before_changing_current(self):
        old = self.two_releases()
        exe = old / "bin/wdeck-home"
        for mode in (0o600, 0o720, 0o707):
            exe.chmod(mode)
            self.run_cli("one", success=False)
            self.assertEqual(self.current.readlink(), Path("releases/two"))
        exe.chmod(0o700)
        old.chmod(0o755)
        self.run_cli("one", success=False)
        self.assertEqual(self.current.readlink(), Path("releases/two"))
        old.chmod(0o700)
        self.run_cli("one")

    def test_rollback_rejects_linked_extra_or_modified_files(self):
        old = self.two_releases()
        extra = old / "unexpected"
        extra.mkdir()
        self.run_cli("one", success=False)
        extra.rmdir()
        manifest = old / "SHA256SUMS"
        copy = self.home / "outside"
        manifest.rename(copy)
        manifest.symlink_to(copy)
        self.run_cli("one", success=False)
        manifest.unlink()
        manifest.hardlink_to(copy)
        self.run_cli("one", success=False)
        manifest.unlink()
        copy.rename(manifest)
        (old / "bin/wdeck-home").write_bytes(b"changed")
        self.run_cli("one", success=False)
        self.assertEqual(self.current.readlink(), Path("releases/two"))

if __name__ == "__main__":
    unittest.main()
