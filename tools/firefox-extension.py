#!/usr/bin/env python3
"""Build or prepare a self-distributed Firefox XPI offline."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import tempfile
from urllib.parse import urlsplit
import zipfile

EXTENSION = (Path(__file__).resolve().parents[1] / "apps/session/src/downloads/firefox/extension")
ADDON_ID = "downloads@wdeck.local"
ASSETS = (
    "manifest.json",
    "background.js",
    "downloads.js",
    "capture.js",
    "panel.html",
    "panel.css",
    "panel.js",
)
JAR_SIGNATURE = {"META-INF/manifest.mf", "META-INF/mozilla.sf", "META-INF/mozilla.rsa"}
COSE_SIGNATURE = {"META-INF/cose.manifest", "META-INF/cose.sig"}
SIGNATURE = JAR_SIGNATURE | COSE_SIGNATURE
MAX_XPI = 8 * 1024 * 1024
MAX_ENTRY = 1024 * 1024


def check(condition, message):
    if not condition:
        raise ValueError(message)


def https(value, extension):
    check(isinstance(value, str) and 0 < len(value) <= 2048, "expected a public HTTPS URL")
    check(all(33 <= ord(char) <= 126 for char in value) and "\\" not in value,
          "expected a public HTTPS URL")
    parsed = urlsplit(value)
    check(value.startswith("https://") and parsed.hostname and not parsed.username
          and "@" not in parsed.netloc and parsed.port != 0 and "?" not in value and "#" not in value
          and parsed.path.endswith(extension), f"expected an HTTPS {extension} URL")
    return value


def read_json(data):
    def members(items):
        value = {}
        for key, item in items:
            check(key not in value, "duplicate JSON member")
            value[key] = item
        return value
    return json.loads(data, object_pairs_hook=members)


def canonical_json(value):
    return (json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n").encode()


def gecko(manifest):
    metadata = manifest["browser_specific_settings"]["gecko"]
    version = manifest["version"]
    check(metadata["id"] == ADDON_ID and manifest["manifest_version"] == 3
          and isinstance(version, str) and re.fullmatch(r"[0-9]+(?:\.[0-9]+){1,3}", version),
          "unexpected extension ID, version or manifest generation")
    return metadata


def source_payload(update_url=None, source=EXTENSION):
    payload = {name: (source / name).read_text(encoding="utf-8").encode() for name in ASSETS}
    manifest = read_json(payload["manifest.json"])
    metadata = gecko(manifest)
    if update_url is not None:
        metadata["update_url"] = https(update_url, ".json")
    if "update_url" in metadata:
        https(metadata["update_url"], ".json")
    payload["manifest.json"] = canonical_json(manifest)
    return payload


def build(payload):
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_STORED) as archive:
        for name, data in payload.items():
            info = zipfile.ZipInfo(name, (1980, 1, 1, 0, 0, 0))
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | 0o644) << 16
            archive.writestr(info, data)
    return output.getvalue()


def verified_release(path, expected_sha256, url, update_url=None, source=EXTENSION):
    check(re.fullmatch(r"[0-9a-f]{64}", expected_sha256), "supply an independently verified SHA-256")
    with path.open("rb") as stream:
        package = stream.read(MAX_XPI + 1)
    check(len(package) <= MAX_XPI, "XPI exceeds the size limit")
    check(hashlib.sha256(package).hexdigest() == expected_sha256, "XPI SHA-256 does not match")
    with zipfile.ZipFile(io.BytesIO(package)) as archive:
        entries = archive.infolist()
        names = {info.filename for info in entries}
        assets = set(ASSETS)
        check(len(names) == len(entries) and assets <= names
              and names <= assets | SIGNATURE | {"META-INF/"},
              "XPI has unexpected or duplicate members")
        signatures = names & SIGNATURE
        check(JAR_SIGNATURE <= signatures or COSE_SIGNATURE <= signatures, "XPI lacks Mozilla signing metadata")
        check(not (signatures & JAR_SIGNATURE) or JAR_SIGNATURE <= signatures, "XPI has incomplete JAR metadata")
        check(not (signatures & COSE_SIGNATURE) or COSE_SIGNATURE <= signatures, "XPI has incomplete COSE metadata")
        for info in entries:
            kind = stat.S_IFMT(info.external_attr >> 16)
            check(info.orig_filename == info.filename and not info.flag_bits & 1, "invalid XPI member")
            if info.filename == "META-INF/":
                check(info.file_size == 0 and kind in (0, stat.S_IFDIR), "invalid XPI signature directory")
            else:
                check(0 < info.file_size <= MAX_ENTRY and kind in (0, stat.S_IFREG),
                      "XPI members must be bounded regular files")
        manifest = read_json(archive.read("manifest.json"))
        metadata = gecko(manifest)
        signed_update_url = https(metadata.get("update_url"), ".json")
        if update_url is not None:
            check(signed_update_url == https(update_url, ".json"), "XPI uses a different update URL")
        expected = source_payload(signed_update_url, source)
        check(manifest == read_json(expected["manifest.json"]), "XPI manifest differs from the source")
        for name in ASSETS[1:]:
            check(archive.read(name) == expected[name], "XPI assets differ from the source")
        for name in signatures:
            archive.read(name)  # Verify the ZIP member checksum. Firefox verifies the signature.

    url = https(url, ".xpi")
    release = {"url": url, "version": manifest["version"], "sha256": expected_sha256}
    update = {"version": release["version"], "update_link": url, "update_hash": f"sha256:{expected_sha256}"}
    return {"addons": {ADDON_ID: {"updates": [update]}}}, release


def output(path, data):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staged:
        staging = Path(staged.name)
        try:
            staged.write(data)
            staged.flush()
            os.fsync(staged.fileno())
            staged.close()
            os.replace(staging, path)
        finally:
            staging.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)

    unsigned = commands.add_parser("build", help="build a deterministic unsigned XPI")
    unsigned.add_argument("--output", required=True, type=Path)
    unsigned.add_argument("--update-url", help="HTTPS update manifest URL for self-distribution")

    release = commands.add_parser("release", help="generate metadata for a previously verified Firefox-signed XPI")
    release.add_argument("--signed", required=True, type=Path)
    release.add_argument("--sha256", required=True, help="independently verified signed XPI SHA-256")
    release.add_argument("--url", required=True, help="public HTTPS XPI URL")
    release.add_argument("--update-url", help="expected HTTPS update manifest URL inside the signed XPI")
    release.add_argument("--updates", required=True, type=Path)
    release.add_argument("--registration", type=Path, help="optional output path for wDeck's installation metadata")

    args = parser.parse_args()
    try:
        if args.command == "build":
            check(args.output.suffix == ".xpi", "output must be an .xpi file")
            output(args.output, build(source_payload(args.update_url)))
        else:
            paths = [args.signed, args.updates]
            if args.registration is not None:
                paths.append(args.registration)
            check(len({path.resolve() for path in paths}) == len(paths), "use distinct input and output files")
            updates, registration = verified_release(args.signed, args.sha256, args.url, args.update_url)
            output(args.updates, canonical_json(updates))
            if args.registration is not None:
                output(args.registration, canonical_json(registration))
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, zipfile.BadZipFile) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")


if __name__ == "__main__":
    main()
