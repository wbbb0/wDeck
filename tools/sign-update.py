#!/usr/bin/python3
"""Produce a signed, short-lived wDeck release index.

The release key belongs to the publisher. Nothing is generated or uploaded here.
"""
import argparse
import hashlib
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import time

api = runpy.run_path(str(Path(__file__).resolve().with_name("wdeck-update.py")))


def delivery_files(target, version):
    """Exact publisher output. Recovery accepts additional historical layouts."""
    install = api["INSTALL"]
    if version not in ("1", "2"):
        raise SystemExit("Unsupported release format")
    files = install["required_files"](target)
    if target == install["TARGETS"]["aarch64"]:
        files |= install["ARM_HANDOFF"] | install["ARM_MANAGER"]
        if version == "2":
            files |= install["ARM_DESKTOP"] | install["SYSTEM_FILES"]
    if version == "2":
        files.add(install["LAYOUT"])
    return files


def inspect_package(archive):
    size = archive.stat().st_size
    tag = archive.name.removesuffix(".tar.xz")
    if (archive.name != tag + ".tar.xz" or not api["valid_name"](tag)
            or not api["valid_number"](size, api["MAX_BYTES"])):
        raise SystemExit("Invalid release archive")
    with archive.open("rb") as stream:
        package = hashlib.file_digest(stream, "sha256").hexdigest()
        stream.seek(0)
        install = api["INSTALL"]
        values, records, _ = install["inspect_archive"](stream)
        markers = {"SHA256SUMS", "platform/armada/build-target", "platform/armada/library-version"}
        if not markers <= values.keys():
            raise SystemExit("Missing package marker")
        tree = records["SHA256SUMS"]["sha256"]
        hashes = {name: item["sha256"] for name, item in records.items() if name != "SHA256SUMS"}
        target = values["platform/armada/build-target"].decode("ascii").strip()
        schema = api["SCHEMA"]
        if values["platform/armada/library-version"] != f"{schema}\n".encode():
            raise SystemExit("Unsupported release")
    return ({"tag": tag, "size": size, "target": target, "tree": tree, "sha256": package,
             "schema": schema}, hashes)


def make_index(archive, *, channel, serial, valid_days, now):
    if (not api["valid_name"](channel) or not api["valid_number"](serial)
            or not 1 <= valid_days <= 90):
        raise SystemExit("Invalid serial, channel or validity")
    release, files = inspect_package(archive)
    version = 2 if api["INSTALL"]["LAYOUT"] in files else 1
    index = {"kind": f"wdeck-release-{version}", **release, "serial": serial, "channel": channel,
             "issued": now, "expires": now + valid_days * 86400}
    if version == 2:
        index["min_updater"] = api["INSTALL"]["UPDATER_VERSION"]
    return index


def main():
    cli = argparse.ArgumentParser()
    cli.add_argument("package", type=Path)
    cli.add_argument("--signing-key", type=Path, required=True)
    cli.add_argument("--serial", type=int, required=True)
    cli.add_argument("--channel", required=True)
    cli.add_argument("--days", type=int, default=14)
    args = cli.parse_args()
    os.umask(0o077)
    index = make_index(args.package, channel=args.channel, serial=args.serial,
                       valid_days=args.days, now=int(time.time()))
    directory = args.package.parent
    if args.signing_key.resolve().is_relative_to(directory.resolve()):
        raise SystemExit("Keep the private key outside the published directory")
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        doc = Path(tmp) / "release.json"
        sig = Path(tmp) / "release.sig"
        doc.write_bytes(api["encode"](index))
        subprocess.run(["/usr/bin/openssl", "pkeyutl", "-sign", "-rawin", "-inkey", args.signing_key,
                        "-in", doc, "-out", sig], env=api["SYS"], check=True)
        if sig.stat().st_size != 64:
            raise SystemExit("Requires an Ed25519 release key")
        sig.replace(directory / sig.name)
        doc.replace(directory / doc.name)
    print(index["tag"], index["target"], index["serial"], index["tree"])


if __name__ == "__main__":
    main()
