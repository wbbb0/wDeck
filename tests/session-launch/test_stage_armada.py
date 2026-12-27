"""Delivery transport tests. No network, actual installer or user library."""

from contextlib import redirect_stderr, redirect_stdout
import hashlib
import io
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

script = Path(__file__).resolve().parents[2] / "tools/stage-armada.py"
stage = runpy.run_path(str(script))


class StageArmada(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.delivery = self.root / "package with spaces"
        self.delivery.mkdir()
        self.archive = "wd-0123456789ab.tar.xz"
        self.names = [*stage["TOOLS"], self.archive]
        self.manifest = self.delivery / "SHA256SUMS"
        for name in self.names:
            (self.delivery / name).write_bytes(name.encode())
        self.lines = [hashlib.sha256(n.encode()).hexdigest() + "  " + n + "\n" for n in self.names]
        self.digest = self.write_manifest(self.lines)
        self.home = self.root / "device"
        self.home.mkdir()
        self.known = self.root / "known hosts"
        self.known.touch()

    def write_manifest(self, lines):
        self.manifest.write_bytes("".join(lines).encode())
        return hashlib.sha256(self.manifest.read_bytes()).hexdigest()

    def invoke(self, host, run, digest=None):
        output = io.StringIO()
        errors = io.StringIO()
        with patch.object(subprocess, "run", side_effect=run), redirect_stdout(output), redirect_stderr(errors):
            code = stage["main"]([host, str(self.delivery), "--known-hosts", str(self.known),
                                  "--manifest-sha256", digest or self.digest])
        return code, output.getvalue().strip(), errors.getvalue()

    def test_exact_manifest_and_local_files_required_before_connecting(self):
        def offline(*args, **kwargs):
            self.fail("connected for invalid delivery")

        for lines in (self.lines[:-1], self.lines + self.lines[:1],
                      [*self.lines[:-1], self.lines[-1].replace("wd-", "../wd-")],
                      [*self.lines[:-1], self.lines[-1].replace(".xz", ".zip")],
                      [*self.lines[1:], self.lines[-1].replace("wd-", "other-")]):
            self.assertEqual(self.invoke("test", offline, self.write_manifest(lines))[:2], (1, ""))
        self.write_manifest(self.lines)
        self.assertEqual(self.invoke("test", offline, "a"*64)[:2], (1, ""))
        extra = self.delivery / "notes"
        extra.touch()
        self.assertEqual(self.invoke("test", offline)[:2], (1, ""))
        extra.unlink()
        (self.delivery / self.archive).write_bytes(b"incomplete")
        self.assertEqual(self.invoke("test", offline)[:2], (1, ""))

    def test_fixed_ssh_target_and_failed_receipts(self):
        events = []

        def transport(args, **opts):
            events.append(args[0])
            for option in ("BatchMode=yes", "StrictHostKeyChecking=yes",
                           f'UserKnownHostsFile="{self.known.resolve().as_posix()}"'):
                self.assertIn(option, args)
            if args[0] == "scp":
                self.assertNotIn("-T", args)
                self.assertEqual(opts["cwd"], self.delivery)
                self.assertEqual(args[-6:-1], ["SHA256SUMS", *self.names])
                self.assertRegex(args[-1], r"^test@\[::1\]:\.local/share/wdeck-stage-[a-f0-9]{24}/$")
                raise subprocess.TimeoutExpired(args, 300)
            self.assertEqual(args[-5:], ["--", "test@::1", "python3", "-IB", "-"])
            compile(opts["input"], "<stdin>", "exec")
            return subprocess.CompletedProcess(args, 0, b"[1,2]\n" if len(events) == 1 else b"")

        code, path, errors = self.invoke("test@::1", transport)
        self.assertEqual((code, path, events), (1, "", ["ssh", "scp", "ssh"]))
        self.assertIn("未确认清理", errors)
        for receipt in (b"noise", b"true", b"[0]", b"[true,1]", b'["unexpected", "data"]'):
            def invalid(*args, **kwargs):
                events.append("bad")
                return subprocess.CompletedProcess(args, 0, receipt)
            events.clear()
            code, path, errors = self.invoke("test", invalid)
            self.assertEqual((code, path, events), (1, "", ["bad"]))
            self.assertIn("无法确认是否创建", errors)

    @unittest.skipUnless(sys.platform == "linux", "Linux remote filesystem semantics")
    def test_replacement_during_verification_does_not_return_a_receipt(self):
        name = "wdeck-stage-" + "a" * 24
        folder = self.home / ".local/share" / name
        folder.mkdir(mode=0o700, parents=True)
        info = folder.stat()

        def replace(directory, digest):
            directory.rename(self.root / "detached")
            directory.mkdir(mode=0o700)
            return self.archive

        receiver = stage["receive"]
        output = io.StringIO()
        with patch.object(Path, "home", return_value=self.home), redirect_stdout(output), \
                patch.dict(receiver.__globals__, verify=replace), self.assertRaises(ValueError):
            receiver("verify", self.digest, self.archive, name, [info.st_dev, info.st_ino])
        self.assertEqual(output.getvalue(), "")

    @unittest.skipUnless(sys.platform == "linux", "Linux remote filesystem semantics")
    def test_receiver_and_interruption(self):
        real_run = subprocess.run

        def transport(args, **opts):
            if args[0] == "ssh":
                return real_run([sys.executable, "-IB", "-"], env={**os.environ, "HOME": str(self.home)}, **opts)
            dest = self.home / args[-1].split(":", 1)[1]
            for name in args[-6:-1]:
                shutil.copyfile(opts["cwd"] / name, dest / name)
                if case == "disconnect":
                    raise subprocess.CalledProcessError(1, args)
            if case == "corrupt":
                (dest / self.archive).write_bytes(b"damaged")
            if case == "unexpected":
                (dest / "keep").touch()
            if case == "replaced":
                dest.rename(self.root / "original")
                dest.mkdir(mode=0o700)
                (dest / self.archive).write_bytes(b"other")
            return subprocess.CompletedProcess(args, 0)

        base = self.home / ".local/share"
        for case in ("disconnect", "corrupt", "unexpected", "replaced", "normal"):
            with self.subTest(case=case):
                before = set(base.glob("wdeck-stage-*"))
                code, path, errors = self.invoke("user@test", transport)
                after = set(base.glob("wdeck-stage-*")) - before
                if case == "normal":
                    self.assertEqual((code, errors), (0, ""))
                    self.assertEqual(after, {self.home / path})
                    self.assertEqual(stage["verify"](self.home / path, self.digest), self.archive)
                    self.assertEqual((self.home / path).stat().st_mode & 0o777, 0o700)
                else:
                    self.assertEqual((code, path), (1, ""))
                    if case in ("disconnect", "corrupt"):
                        self.assertEqual(after, set())
                        self.assertNotIn("未确认清理", errors)
                    else:
                        self.assertIn("未确认清理", errors)
                        self.assertEqual(len(after), 1)
                        folder = after.pop()
                        if case == "unexpected":
                            self.assertTrue((folder / "keep").exists())
                        else:
                            self.assertEqual((folder / self.archive).read_bytes(), b"other")
        self.assertFalse((base / "wdeck").exists())


if __name__ == "__main__":
    unittest.main()
