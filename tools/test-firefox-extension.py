"""Offline checks for Firefox extension packaging and the release metadata gate."""

import hashlib
import io
import json
from pathlib import Path
import runpy
import stat
import subprocess
import sys
import tempfile
import unittest
import warnings
import zipfile

TOOL = Path(__file__).with_name("firefox-extension.py")
API = runpy.run_path(str(TOOL))
ASSETS = API["ASSETS"]
ADDON_ID = API["ADDON_ID"]
UPDATE = "https://distribution.example.invalid/addon/updates.json"
DOWNLOAD = "https://distribution.example.invalid/addon/wdeck-downloads-2.0.xpi"
SIGNATURE = {"META-INF/manifest.mf": b"fixture mf",
             "META-INF/mozilla.sf": b"fixture sf",
             "META-INF/mozilla.rsa": b"fixture rsa"}


class Extension(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.source = self.root / "extension"
        self.source.mkdir()
        for name in ASSETS[1:]:
            (self.source / name).write_bytes(f"{name}\r\n".encode())
        (self.source / "manifest.json").write_text(json.dumps({
            "manifest_version": 3,
            "version": "2.0",
            "browser_specific_settings": {"gecko": {"id": ADDON_ID}},
        }), encoding="utf-8")
        (self.source / "unrelated.txt").write_text("not packaged")

    def payload(self, update_url=UPDATE):
        return API["source_payload"](update_url, self.source)

    def verify(self, package, sha256=None, url=DOWNLOAD, update_url=UPDATE):
        file = self.root / "addon.xpi"
        file.write_bytes(package)
        return API["verified_release"](file, sha256 or hashlib.sha256(package).hexdigest(),
                                       url, update_url, self.source)

    def test_deterministic_and_only_declared_assets(self):
        payload = self.payload()
        package = API["build"](payload)
        self.assertEqual(package, API["build"](self.payload()))
        with zipfile.ZipFile(io.BytesIO(package)) as archive:
            self.assertEqual(archive.namelist(), list(ASSETS))
            self.assertEqual(archive.read("downloads.js"), b"downloads.js\n")
            manifest = json.loads(archive.read("manifest.json"))
            self.assertEqual(manifest["browser_specific_settings"]["gecko"]["update_url"], UPDATE)
        with self.assertRaisesRegex(ValueError, "HTTPS"):
            self.payload("http://example.invalid/updates.json")

    def test_reviewed_digest_and_asset_gate(self):
        payload = self.payload() | SIGNATURE
        package = API["build"](payload)
        digest = hashlib.sha256(package).hexdigest()
        updates, registration = self.verify(package)
        self.assertEqual(registration, {"url": DOWNLOAD, "version": "2.0", "sha256": digest})
        self.assertEqual(updates, {"addons": {ADDON_ID: {"updates": [{
            "version": "2.0", "update_link": DOWNLOAD, "update_hash": f"sha256:{digest}",
        }]}}})
        with self.assertRaisesRegex(ValueError, "does not match"):
            self.verify(package, sha256="0" * 64)
        with self.assertRaisesRegex(ValueError, "different update URL"):
            self.verify(package, update_url="https://other.example.invalid/updates.json")
        with self.assertRaisesRegex(ValueError, "HTTPS"):
            self.verify(package, url="https://user@example.invalid/addon.xpi")
        with self.assertRaisesRegex(ValueError, "lacks"):
            self.verify(API["build"](self.payload()))
        with self.assertRaisesRegex(ValueError, "differ"):
            self.verify(API["build"](payload | {"panel.js": b"unreviewed"}))
        with self.assertRaisesRegex(ValueError, "unexpected"):
            self.verify(API["build"](payload | {"../unexpected": b"x"}))

        manifest = json.loads(payload["manifest.json"])
        manifest["version"] = "1.0"
        with self.assertRaisesRegex(ValueError, "differs"):
            self.verify(API["build"](payload | {"manifest.json": json.dumps(manifest).encode()}))
        manifest["browser_specific_settings"]["gecko"]["id"] = "different@example.invalid"
        with self.assertRaisesRegex(ValueError, "unexpected extension"):
            self.verify(API["build"](payload | {"manifest.json": json.dumps(manifest).encode()}))

    def test_duplicate_and_link_members(self):
        payload = self.payload() | SIGNATURE
        package = io.BytesIO(API["build"](payload))
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)
            with zipfile.ZipFile(package, "a") as archive:
                archive.writestr("panel.js", b"duplicate")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.verify(package.getvalue())

        package = io.BytesIO()
        with zipfile.ZipFile(package, "w") as archive:
            for name, data in payload.items():
                info = zipfile.ZipInfo(name)
                if name == "panel.js":
                    info.create_system = 3
                    info.external_attr = (stat.S_IFLNK | 0o777) << 16
                archive.writestr(info, data)
        with self.assertRaisesRegex(ValueError, "regular files"):
            self.verify(package.getvalue())

    def test_real_source_cli_build_and_release_fixture(self):
        output = self.root / "unsigned.xpi"
        cmd = [sys.executable, str(TOOL)]
        subprocess.run(cmd + ["build", "--output", str(output), "--update-url", UPDATE], check=True)
        signed = self.root / "signed-fixture.xpi"
        signed.write_bytes(output.read_bytes())
        with zipfile.ZipFile(signed, "a") as archive:
            for name, data in SIGNATURE.items():
                archive.writestr(name, data)
        digest = hashlib.sha256(signed.read_bytes()).hexdigest()
        updates = self.root / "updates.json"
        registration = self.root / "release.json"
        call = cmd + ["release", "--signed", str(signed), "--sha256", digest, "--url", DOWNLOAD,
                      "--update-url", UPDATE, "--updates", str(updates)]
        subprocess.run(call, check=True)
        self.assertTrue(updates.is_file())
        self.assertFalse(registration.exists())
        subprocess.run(call + ["--registration", str(registration)], check=True)
        self.assertEqual(json.loads(registration.read_bytes())["sha256"], digest)


if __name__ == "__main__":
    unittest.main()
