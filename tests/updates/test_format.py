"""Disposable signed v1/v2 trees, fixed materials and bounded asset selection."""
import copy
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tarfile
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools"
SIGN = runpy.run_path(str(TOOLS / "sign-update.py"))
API = SIGN["api"]
INSTALL = API["INSTALL"]


def seal(root):
    (root / "SHA256SUMS").write_bytes(b"".join(
        f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(root).as_posix()}\n".encode()
        for p in sorted(root.rglob("*")) if p.is_file() and p.name != "SHA256SUMS"))
    (root / "SHA256SUMS").chmod(0o600)


class Format(unittest.TestCase):
    def setUp(self):
        self.addCleanup(os.umask, os.umask(0o077))
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.archive = self.base / "wd-50-0123456789ab.tar.xz"
        self.root = self.base / "tree"
        self.root.mkdir(mode=0o700)

    def tree(self, machine="x86_64", *, version=2, components=False):
        target = INSTALL["TARGETS"][machine]
        files = INSTALL["required_files"](target) - {"SHA256SUMS"}
        if machine == "aarch64":
            files |= INSTALL["ARM_HANDOFF"] | INSTALL["ARM_MANAGER"]
        if components:
            files |= INSTALL["SYSTEM_FILES"]
        for name in sorted(files):
            path = self.root / name
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            data = b"# disposable material; never executed\n"
            if name.startswith("bin/"):
                data = Path("/usr/bin/true").read_bytes()
                if machine == "aarch64":
                    data = data[:18] + (183).to_bytes(2, "little") + data[20:]
            if name == "platform/armada/build-target":
                data = (target + "\n").encode()
            if name == "platform/armada/library-version":
                data = f"{INSTALL['LIBRARY_VERSION']}\n".encode()
            path.write_bytes(data)
            path.chmod(INSTALL["file_mode"](name) & 0o700)
        if version == 2:
            INSTALL["write_layout"](self.root, target)
            (self.root / INSTALL["LAYOUT"]).chmod(0o600)
        seal(self.root)
        return target

    def pack(self, alter=None, extra=None):
        with tarfile.open(self.archive, "w:xz", format=tarfile.USTAR_FORMAT) as bundle:
            for path in sorted(self.root.rglob("*")):
                name = path.relative_to(self.root).as_posix()
                if not path.is_file():
                    continue
                data = path.read_bytes()
                entry = tarfile.TarInfo(name)
                entry.size = len(data)
                entry.mode = INSTALL["file_mode"](name)
                if alter:
                    alter(entry)
                bundle.addfile(entry, io.BytesIO(data))
            if extra:
                entry, data = extra
                bundle.addfile(entry, io.BytesIO(data))

    def inspect(self):
        return SIGN["inspect_package"](self.archive)

    def edit_layout(self, mutate):
        path = self.root / INSTALL["LAYOUT"]
        doc = json.loads(path.read_bytes())
        mutate(doc)
        path.write_bytes(INSTALL["canonical"](doc))
        seal(self.root)
        self.pack()

    def test_v1_and_v2_share_legacy_identity_and_v1_stays_signable(self):
        self.tree(version=1)
        self.pack()
        old = SIGN["make_index"](self.archive, channel="stable", serial=50, valid_days=14, now=int(time.time()))
        self.assertEqual(old["kind"], "wdeck-release-1")
        self.assertNotIn("min_updater", old)
        (self.root / "SHA256SUMS").unlink()
        INSTALL["write_layout"](self.root, API["TARGET"])
        (self.root / INSTALL["LAYOUT"]).chmod(0o600)
        seal(self.root)
        self.pack()
        new = SIGN["make_index"](self.archive, channel="stable", serial=51, valid_days=14, now=int(time.time()))
        self.assertEqual((new["kind"], new["min_updater"]), ("wdeck-release-2", 2))
        self.assertEqual(set(API["release"](new)), {"tag", "serial", "tree"})
        INSTALL["verify"](self.root, expected_tree=new["tree"], recovery_only=True)

    def test_arm_materials_are_complete_hashed_and_optional_without_activation(self):
        self.tree("aarch64", components=True)
        self.pack()
        _, hashes = self.inspect()
        layout = INSTALL["release_layout"](self.root)
        self.assertEqual({c["id"] for c in layout["components"]}, {"power", "armada-update"})
        self.assertTrue(INSTALL["SYSTEM_FILES"] <= hashes.keys())
        for component in layout["components"]:
            self.assertEqual(component["activation"], "relogin")
            self.assertTrue(component["optional"])
        state = {"power": {"digest": "f" * 64, "protocol": 1}}
        self.assertTrue(API["component_compatibility"]([None, layout, layout], state)["compatible"])
        self.assertTrue(API["component_compatibility"]([layout], {})["compatible"])
        state["power"]["protocol"] = 2
        self.assertEqual(API["component_compatibility"]([None, layout], state),
                         {"compatible": False, "incompatible": ["power"]})

    def test_build_materials_reuse_existing_helpers_and_never_execute_them(self):
        target = self.tree("aarch64", version=1)
        (self.root / "SHA256SUMS").unlink()
        delivery = runpy.run_path(str(TOOLS / "package-delivery.py"))
        helper = runpy.run_path(str(TOOLS / "install-update-helper.py"))
        delivery["materials"](self.root, target)
        self.assertEqual((self.root / "system/armada-update/service").read_bytes(), helper["SERVICE"])
        self.assertEqual((self.root / "system/armada-update/policy.rules").read_bytes(), helper["POLICY"])
        self.assertEqual((self.root / "platform/armada/desktop-shortcut.py").read_bytes(),
                         (TOOLS / "desktop-shortcut.py").read_bytes())
        power = INSTALL["SYSTEM_COMPONENTS"]["power"]
        self.assertIn("system/power/handheld.py", power)
        for name in power:
            source = self.root / "platform/armada/handheld.py" if name == "system/power/handheld.py" else (
                ROOT / "platform/armada/power" / Path(name).name)
            self.assertEqual((self.root / name).read_bytes(), source.read_bytes())
        layout = INSTALL["release_layout"](self.root)
        group = next(item for item in layout["components"] if item["id"] == "power")
        self.assertIn("system/power/handheld.py", group["files"])
        seal(self.root)
        self.pack()
        _, hashes = self.inspect()
        complete = runpy.run_path(str(TOOLS / "issue-release.py"))["complete_arm"]
        self.assertTrue(complete(hashes))
        self.assertFalse(complete(hashes.keys() - INSTALL["ARM_DESKTOP"]))
        self.assertFalse(complete(hashes.keys() | {"extra"}))
        INSTALL["verify_scripts"](self.root, INSTALL["SYSTEM_FILES"])

    def test_missing_or_mixed_component_and_undeclared_material_are_rejected(self):
        self.tree("aarch64", components=True)
        file = self.root / "system/power/lease"
        file.unlink()
        seal(self.root)
        self.pack()
        with self.assertRaises(SystemExit):
            self.inspect()
        file.write_bytes(b"changed")
        seal(self.root)
        self.pack()
        with self.assertRaises(SystemExit):
            self.inspect()

    def test_signed_metadata_rejects_versions_digests_paths_ranges_and_duplicates(self):
        self.tree()
        original = (self.root / INSTALL["LAYOUT"]).read_bytes()
        changes = [lambda d: d.update(min_updater=99), lambda d: d.update(protocol={"min": True, "max": 1}),
                   lambda d: d["files"][0].update(path="../escape"),
                   lambda d: d["files"][0].update(size=1), lambda d: d["files"][0].update(mode=493.0),
                   lambda d: d["files"].append(d["files"][0]),
                   lambda d: d["directories"].append("unowned")]
        for change in changes:
            with self.subTest(change=change):
                (self.root / INSTALL["LAYOUT"]).write_bytes(original)
                self.edit_layout(change)
                with self.assertRaises(SystemExit):
                    self.inspect()

    def test_archive_rejects_links_types_permissions_duplicate_and_abnormal_paths(self):
        self.tree()
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.FIFOTYPE, tarfile.CHRTYPE):
            entry = tarfile.TarInfo("system/power/lease")
            entry.type, entry.linkname = kind, "bin/wdeck-session"
            self.pack(extra=(entry, b""))
            with self.assertRaises(SystemExit):
                self.inspect()
        for name in ("../escape", "/absolute", "bin/../escape", "bin/wdeck-session"):
            entry = tarfile.TarInfo(name)
            entry.size = 1
            self.pack(extra=(entry, b"x"))
            with self.assertRaises(SystemExit):
                self.inspect()
        for mode in (0o4777, 0o666, 0o600):
            self.pack(alter=lambda e: setattr(e, "mode", mode))
            with self.assertRaises(SystemExit):
                self.inspect()

    def test_archive_rejects_oversized_extension_and_single_file_before_payload(self):
        self.tree()
        entry = tarfile.TarInfo("metadata")
        entry.type, entry.size = tarfile.XHDTYPE, 4097
        self.pack(extra=(entry, b"x" * 4097))
        with self.assertRaisesRegex(SystemExit, "extension"):
            self.inspect()
        self.pack()
        for limit in ({"MAX_FILE": 16}, {"MAX_TOTAL": 16}, {"MAX_FILES": 1}):
            with self.subTest(limit=limit), patch.dict(INSTALL["inspect_archive"].__globals__, limit):
                with self.assertRaises(SystemExit):
                    self.inspect()
        with patch.dict(INSTALL["inspect_archive"].__globals__, XZ_MEMORY=1024):
            with self.assertRaisesRegex(SystemExit, "memory limit"):
                self.inspect()
        self.archive.write_bytes(self.archive.read_bytes()[:-8])
        with self.assertRaises(SystemExit):
            self.inspect()

    def test_verified_tree_evidence_covers_materials_and_metadata_and_unknown_stays(self):
        self.tree()
        before = API["evidence"](self.root)
        self.assertIn(INSTALL["LAYOUT"], before)
        (self.root / INSTALL["LAYOUT"]).write_bytes(b"changed")
        self.assertNotEqual(before, API["evidence"](self.root))
        unknown = self.root / "unknown-user-file"
        unknown.write_bytes(b"preserve")
        with self.assertRaises(API["Failure"]):
            API["evidence"](self.root)
        self.assertEqual(unknown.read_bytes(), b"preserve")

    def test_extraction_enforces_tree_modes_and_recovery_rejects_tampering(self):
        self.tree()
        self.pack()
        release, _ = self.inspect()
        target = self.base / "extracted"
        target.mkdir(mode=0o700)
        with self.archive.open("rb") as stream:
            INSTALL["extract"](stream, target)
        INSTALL["verify"](target, expected_tree=release["tree"], recovery_only=True)
        subprocess.run(["python3", "-IB", TOOLS / "install-armada.py", "--verify-tree", target], check=True)
        executable = target / "bin/wdeck-home"
        executable.chmod(0o744)
        with self.assertRaisesRegex(SystemExit, "permissions"):
            INSTALL["verify"](target, expected_tree=release["tree"], recovery_only=True)
        self.assertNotEqual(subprocess.run(
            ["python3", "-IB", TOOLS / "install-armada.py", "--verify-tree", target],
            capture_output=True).returncode, 0)

    def test_signed_v2_manifest_is_verified_using_original_trust_key(self):
        self.tree()
        self.pack()
        key = self.base / "private.pem"
        public = self.base / "public.pem"
        subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
        subprocess.run(["openssl", "pkey", "-in", key, "-pubout", "-out", public], check=True)
        assets = self.base / "assets"
        assets.mkdir()
        archive = assets / self.archive.name
        shutil.copyfile(self.archive, archive)
        subprocess.run(["python3", "-IB", TOOLS / "sign-update.py", archive, "--signing-key", key,
                        "--channel", "stable", "--serial", "50"], check=True)
        scratch = self.base / "scratch"
        scratch.mkdir()
        doc, _ = API["manifest"]({"key": API["key_bytes"](public.read_bytes()), "channel": "stable"},
                                  scratch, str(assets))
        self.assertEqual(doc["kind"], "wdeck-release-2")
        (assets / "release.sig").write_bytes(bytes(64))
        scratch = self.base / "retry"
        scratch.mkdir()
        with self.assertRaisesRegex(API["Failure"], "signature"):
            API["manifest"]({"key": API["key_bytes"](public.read_bytes()), "channel": "stable"},
                              scratch, str(assets))

    def test_github_selects_exact_assets_ignores_bounded_unrelated_attachments(self):
        base = API["GITHUB_RELEASES"]
        assets = [{"name": name, "id": i, "size": size, "state": "uploaded", "url": f"{base}/assets/{i}"}
                  for i, (name, size) in enumerate([
                      ("release.json", 1024), ("release.sig", 64), ("wd-50.tar.xz", 4096),
                      ("notes.txt", 0), ("other-platform.tar.xz", 4096)], 1)]
        document = {"tag_name": "wd-50", "id": 100, "url": f"{base}/100", "draft": False,
                    "prerelease": False, "published_at": "now", "assets": assets}
        scratch = self.base / "scratch"
        scratch.mkdir()
        def github(value):
            def fetch(_url, destination, _maximum, _deadline, **_kw):
                destination.write_bytes(API["encode"](value))
            with patch.dict(API["Github"].__init__.__globals__, fetch_http=fetch):
                return API["Github"](scratch, time.monotonic() + 10)
        good = github(document)
        self.assertEqual(set(good.assets), {"release.json", "release.sig", "wd-50.tar.xz"})
        for mutate in (lambda a: a.append(a[0]), lambda a: a[3].update(id=1),
                       lambda a: a[0].update(url="https://invalid/assets/1"),
                       lambda a: a.pop(0), lambda a: a[2].update(name="other-version.tar.xz"),
                       lambda a: a.extend(copy.deepcopy(a) * 7)):
            changed = copy.deepcopy(document)
            mutate(changed["assets"])
            with self.assertRaises(API["Failure"]):
                github(changed)


if __name__ == "__main__":
    unittest.main()
