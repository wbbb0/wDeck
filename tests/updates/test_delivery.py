"""Exercise both external tool sets and no-replace publication without a build."""
import io
import os
from pathlib import Path
import runpy
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[2] / "tools"
DELIVERY = runpy.run_path(str(TOOLS / "package-delivery.py"))
API = DELIVERY["SIGN"]["api"]
INSTALL = API["INSTALL"]


class Delivery(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.output = self.root / "delivery"

    def bundle(self, arch, archive, *, replace=None, missing=None, handoff=False):
        machine = DELIVERY["ARCH"][arch]
        target = API["TARGETS"][machine]
        elf = b"\x7fELF\x02\x01" + bytes(12) + INSTALL["ELF_MACHINES"][machine].to_bytes(2, "little")
        layout = {"build-target": (target + "\n").encode(),
                  "library-version": f"{API['SCHEMA']}\n".encode()}
        hashes = []
        with tarfile.open(archive, "w:xz") as tar:
            def add(name, data):
                entry = tarfile.TarInfo(name)
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))

            members = INSTALL["required_files"](target) - {"SHA256SUMS"}
            if handoff:
                members |= INSTALL["ARM_HANDOFF"]
            for name in sorted(members):
                base = Path(name).name
                if base == missing:
                    continue
                if base in ("install-armada.py", "wdeck-update.py"):
                    data = (TOOLS / base).read_bytes()
                elif base in ("wdeck-login", "wdeck.desktop"):
                    data = (TOOLS.parent / name).read_bytes()
                else:
                    data = elf if name.startswith("bin/") else layout.get(base, b"fixture")
                if base == replace:
                    data = b"different but correctly hashed"
                add(name, data)
                hashes.append(f"{API['digest'](data)}  {name}\n")
            add("SHA256SUMS", "".join(hashes).encode())

    def build(self, arch="arm64", tag="test-42", *, after=None, **kwargs):
        real = subprocess.run

        def command(args, **opts):
            if args[0] != "bash":
                return real(args, **opts)
            self.assertEqual(args[1:3], [TOOLS / "package-linux", arch])
            self.bundle(arch, args[-1], **kwargs)
            if after:
                after()

        with patch.object(subprocess, "run", command):
            DELIVERY["build"](arch, tag, self.output)

    def test_each_platform_has_the_correct_external_tools_and_relative_manifest(self):
        for arch in DELIVERY["ARCH"]:
            with self.subTest(arch=arch):
                self.output = self.root / ("directory with spaces " + arch)
                self.build(arch)
                extra = ({"wdeck-login", "wdeck.desktop"} if arch == "x86_64"
                         else {"desktop-shortcut.py"})
                expected = extra | {"install-armada.py", "test-42.tar.xz", "wdeck-update.py"}
                self.assertEqual({p.name for p in self.output.iterdir()}, expected | {"SHA256SUMS"})
                names = {row.split("  ")[1] for row in (self.output / "SHA256SUMS").read_text().splitlines()}
                self.assertEqual(names, expected)
                subprocess.run(["sha256sum", "--check", "--strict", "--quiet", "SHA256SUMS"],
                               cwd=self.output, check=True)

    def test_reject_before_building(self):
        with patch.object(subprocess, "run") as runner:
            for tag in ("", ".hidden", "too/long", "a" * 81, "../escape", "v1\n"):
                with self.assertRaises(SystemExit):
                    DELIVERY["build"]("arm64", tag, self.output)
            self.output.symlink_to("absent")
            with self.assertRaises(SystemExit):
                DELIVERY["build"]("arm64", "safe", self.output)
            self.assertEqual(os.readlink(self.output), "absent")
            runner.assert_not_called()

    def test_changing_a_parent_symlink_cannot_redirect_publication(self):
        original, other = self.root / "original", self.root / "other"
        original.mkdir()
        other.mkdir()
        alias = self.root / "current"
        alias.symlink_to(original)
        self.output = alias / "artifacts"

        def redirect():
            alias.unlink()
            alias.symlink_to(other)

        self.build(after=redirect)
        self.assertTrue((original / "artifacts/SHA256SUMS").is_file())
        self.assertEqual(list(other.iterdir()), [])

    def test_output_appearing_during_build_is_never_replaced(self):
        for create in (self.output.mkdir, lambda: self.output.symlink_to("absent")):
            with self.assertRaises(FileExistsError):
                self.build(after=create)
            self.assertEqual(list(self.root.iterdir()), [self.output])
            if self.output.is_symlink():
                self.assertEqual(os.readlink(self.output), "absent")
            else:
                self.output.rmdir()

    def test_partial_build_missing_or_unpaired_tools_never_publish(self):
        for change in (dict(replace="install-armada.py"), dict(replace="wdeck-update.py"),
                       dict(missing="install-armada.py"), dict(arch="x86_64", replace="wdeck-login")):
            with self.subTest(change=change), self.assertRaises(SystemExit):
                self.build(**change)
            self.assertEqual(list(self.root.iterdir()), [])
        with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(2, "build")):
            with self.assertRaises(subprocess.CalledProcessError):
                DELIVERY["build"]("arm64", "safe", self.output)
        self.assertEqual(list(self.root.iterdir()), [])


    def test_public_release_preparation_and_readback_verify_same_three_assets(self):
        issue = runpy.run_path(str(TOOLS / "issue-release.py"))
        issuer = self.root / "issuer"
        issue["initialize"](issuer, 103)
        private, public = self.root / "fixture.pem", self.root / "fixture.pub"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", private], check=True)
        subprocess.run(["openssl", "pkey", "-in", private, "-pubout", "-out", public], check=True)
        commit = "0123456789abcdef0123456789abcdef01234567"
        real = subprocess.run

        def build(args, **opts):
            if args[0] != "bash":
                return real(args, **opts)
            self.assertEqual(args[1:4], [TOOLS / "verify-release", commit, "arm64"])
            directory, serial = args[4:]
            directory.mkdir()
            self.bundle("arm64", directory / f"wd-{serial}-{commit[:12]}.tar.xz", handoff=True)

        with patch.object(subprocess, "check_output", return_value=commit + "\n"):
            with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(2, "verify-release")):
                with self.assertRaises(subprocess.CalledProcessError):
                    issue["prepare"](issuer, "candidate", private, 14)
            with patch.object(subprocess, "run", build):
                issue["prepare"](issuer, "candidate", private, 14)
        tag = f"wd-105-{commit[:12]}"
        assets = issuer / tag / "assets"
        self.assertEqual({p.name for p in assets.iterdir()}, {f"{tag}.tar.xz", "release.json", "release.sig"})
        issue["verify"](assets, public)
        archive = assets / f"{tag}.tar.xz"
        with archive.open("ab") as file:
            file.write(b"changed after upload")
        with self.assertRaisesRegex(SystemExit, "does not match"):
            issue["verify"](assets, public)


if __name__ == "__main__":
    unittest.main()
