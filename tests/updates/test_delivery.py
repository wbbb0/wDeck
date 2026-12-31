"""Exercise both external tool sets and no-replace publication without a build."""
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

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
                members |= INSTALL["ARM_HANDOFF"] | INSTALL["ARM_MANAGER"]
            for name in sorted(members):
                base = Path(name).name
                if base == missing:
                    continue
                if base in ("install-armada.py", "wdeck-update.py"):
                    data = (TOOLS / base).read_bytes()
                elif base in ("wdeck-login", "wdeck.desktop", "core-handoff.py"):
                    data = (TOOLS.parent / name).read_bytes()
                else:
                    data = elf if name.startswith("bin/") else layout.get(base, b"fixture")
                if base == replace:
                    data += b"different but correctly hashed"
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

    def keys(self):
        private, public = self.root / "fixture.pem", self.root / "fixture.pub"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", private], check=True)
        subprocess.run(["openssl", "pkey", "-in", private, "-pubout", "-out", public], check=True)
        return private, public

    def signed(self, private, serial, **kwargs):
        assets = self.root / f"assets {serial}"
        assets.mkdir()
        archive = assets / f"wd-{serial}-0123456789ab.tar.xz"
        self.bundle("arm64", archive, handoff=True, **kwargs)
        subprocess.run(["/usr/bin/python3", "-IB", TOOLS / "sign-update.py", archive,
                        "--signing-key", private, "--serial", str(serial), "--channel", "stable"], check=True)
        return assets

    def test_resident_comparison_reuses_old_guard_and_includes_recovery_binary(self):
        issue = runpy.run_path(str(TOOLS / "issue-release.py"))
        private, public = self.keys()
        before = self.signed(private, 1)
        after = self.signed(private, 2, replace="wdeck-home")
        issue["verify"](after, public, before)
        for old, new in [(after, before), (before, self.signed(private, 3))]:
            with self.assertRaisesRegex(SystemExit, "newer serial"):
                issue["verify"](new, public, old)
        with self.assertRaisesRegex(SystemExit, "bin/wdeck-performance-recover"):
            issue["verify"](self.signed(private, 4, replace="wdeck-performance-recover"), public, before)
        with self.assertRaisesRegex(SystemExit, "original handoff guard"):
            issue["verify"](self.signed(private, 6), public, self.signed(private, 5, replace="core-handoff.py"))
        with self.assertRaisesRegex(SystemExit, "does not match"):
            issue["verify"](self.signed(private, 7, missing="armada-oled"), public)

    def test_onboarding_pins_signed_values_and_requires_live_formal_release(self):
        issue = runpy.run_path(str(TOOLS / "issue-release.py"))
        private, public = self.keys()
        assets = self.signed(private, 23)
        other = self.signed(private, 24, replace="wdeck-home")
        document = API["decode"]((assets / "release.json").read_bytes())
        tag = document["tag"]
        release = self.root / ".local/share/wdeck/releases" / tag
        pem = public.read_bytes()
        real = subprocess.run
        calls = []

        def command(args, **opts):
            if args[0] != "/usr/bin/python3":
                return real(args, **opts)
            self.assertTrue(opts["check"])
            if "enroll" in args:
                pinned = args[args.index("--public") + 1]
                self.assertEqual(pinned.read_bytes(), pem)
                self.assertNotEqual(pinned, public)
            calls.append(args[2:])

        live = dict(release=tag, formal_library=True, schema=document["schema"])
        status = {"inspect": lambda _: live, "Refused": RuntimeError, "ERRORS": {"heartbeat": "heartbeat"}}
        api = {"TARGET": issue["ARM"], "validated": lambda path, item: (path, item),
               "evidence": lambda path: (path, API["release"](document))}
        with (patch.dict(issue["API"], api), patch.object(os, "getuid", return_value=1000),
              patch.object(os, "geteuid", return_value=1000), patch.object(Path, "home", return_value=self.root),
              patch.object(runpy, "run_path", return_value=status), patch.object(subprocess, "run", command)):
            for action in ("install", "enroll"):
                with self.assertRaisesRegex(SystemExit, "标签"):
                    issue["onboard"](action, other, public, tag)
            self.assertFalse(calls)
            issue["onboard"]("install", assets, public, tag)
            self.assertEqual(calls.pop(), [TOOLS / "install-armada.py", tag, "--archive",
                                           assets / (tag + ".tar.xz"), "--sha256", document["sha256"]])
            for wrong in (dict(release="older"), dict(formal_library=False), dict(schema=0)):
                with patch.dict(live, wrong), self.assertRaises(SystemExit):
                    issue["onboard"]("enroll", assets, public, tag)
            offline = Mock(side_effect=RuntimeError("heartbeat"))
            with patch.dict(status, {"inspect": offline}), self.assertRaisesRegex(SystemExit, "heartbeat"):
                issue["onboard"]("enroll", assets, public, tag)
            with patch.dict(issue["API"], {"evidence": lambda path: None}), self.assertRaises(SystemExit):
                issue["onboard"]("enroll", assets, public, tag)
            self.assertFalse(calls)
            issue["onboard"]("enroll", assets, public, tag)
            args = calls.pop()
            self.assertEqual(args[:3], [release / "platform/armada/wdeck-update.py", "enroll", "--public"])
            self.assertEqual(args[4:], ["--tree", document["tree"], "--serial", "23", "--channel", "stable",
                                        "--source", API["GITHUB_LATEST"]])
            (assets / "release.sig").write_bytes(bytes(64))
            with self.assertRaisesRegex(issue["API"]["Failure"], "signature"):
                issue["onboard"]("install", assets, public, tag)
            self.assertFalse(calls)

    def test_interrupted_initial_selection_reuses_only_the_original_tree_under_lock(self):
        issue = runpy.run_path(str(TOOLS / "issue-release.py"))
        private, public = self.keys()
        assets = self.signed(private, 30)
        api = issue["API"]
        doc, _ = issue["verified_assets"](assets, api["key_bytes"](public.read_bytes()))
        tag = doc["tag"]
        base = self.root / ".local/share/wdeck"
        final = base / "releases" / tag
        current = base / "current"
        main = issue["INSTALL"]["main"]
        resume = issue["resume_install"]
        argv = ["installer", tag, "--archive", str(assets / (tag + ".tar.xz")), "--sha256", doc["sha256"]]
        real = subprocess.run

        def command(args, **opts):
            if args[0] == "/usr/bin/ldd":
                return subprocess.CompletedProcess(args, 0, b"", b"")
            return real(args, **opts)

        self.addCleanup(os.umask, os.umask(0o077))
        # Exercise the real rename, verification and selection with synthetic
        # ARM binaries. Only the host architecture and ldd are substituted.
        with (patch.dict(os.environ, HOME=str(self.root), XDG_DATA_HOME=""),
              patch.object(os, "uname", return_value=Mock(machine="aarch64")),
              patch.object(subprocess, "run", command),
              patch.dict(api["validated"].__globals__, MACHINE="aarch64", TARGET=issue["ARM"],
                         NEEDED=INSTALL["required_files"](issue["ARM"]))):
            with (patch.object(sys, "argv", argv),
                  patch.dict(main.__globals__, select_release=Mock(side_effect=InterruptedError)),
                  self.assertRaises(InterruptedError)):
                main()
            inode = final.stat().st_ino
            self.assertFalse(current.is_symlink())
            with api["installation"](recovery=True), self.assertRaisesRegex(api["Failure"], "busy"):
                resume(doc)
            with self.assertRaisesRegex(api["Failure"], "incompatible"):
                resume(doc | {"tree": "0" * 64})
            for name in ("update-trust.json", "update-state.json"):
                marker = base / name
                marker.touch()
                with self.assertRaisesRegex(SystemExit, "更新记录"):
                    resume(doc)
                marker.unlink()
            select = issue["INSTALL"]["select_release"]

            def changed(*args, **kwargs):
                current.symlink_to("releases/other")
                select(*args, **kwargs)

            with patch.dict(issue["INSTALL"], select_release=changed), self.assertRaisesRegex(SystemExit, "变化"):
                resume(doc)
            self.assertEqual(os.readlink(current), "releases/other")
            current.unlink()
            self.assertFalse(current.is_symlink())
            resume(doc)
            self.assertEqual(current.resolve(strict=True), final)
            self.assertEqual(final.stat().st_ino, inode)
            before = current.lstat()
            resume(doc)
            self.assertTrue(os.path.samestat(before, current.lstat()))
            (final / "bin/wdeck-home").write_bytes(b"changed")
            with self.assertRaisesRegex(api["Failure"], "incompatible"):
                resume(doc)

    def test_public_release_preparation_and_readback_verify_same_three_assets(self):
        issue = runpy.run_path(str(TOOLS / "issue-release.py"))
        issuer = self.root / "issuer"
        issue["initialize"](issuer, 103)
        private, public = self.keys()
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
