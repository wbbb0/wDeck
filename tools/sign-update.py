#!/usr/bin/python3
"""Produce a signed, short-lived wDeck release index for a private channel.

The release key belongs to the publisher. Nothing is generated or uploaded here.
"""
import argparse
import hashlib
import os
from pathlib import Path
import runpy
import subprocess
import tarfile
import tempfile
import time

api = runpy.run_path(str(Path(__file__).resolve().with_name("wdeck-update.py")))


def inspect_package(archive):
    size = archive.stat().st_size
    tag = archive.name.removesuffix(".tar.xz")
    if (archive.name != tag + ".tar.xz" or not api["valid_name"](tag)
            or not api["valid_number"](size, api["MAX_BYTES"])):
        raise SystemExit("Invalid release archive")
    with archive.open("rb") as stream:
        package = hashlib.file_digest(stream, "sha256").hexdigest()
        stream.seek(0)
        # Read compressed payloads once, in order. Repeated backwards seeks on
        # XZ archives otherwise decompress large binaries for each ELF check.
        install = api["INSTALL"]
        markers = {"SHA256SUMS", "platform/armada/build-target", "platform/armada/library-version"}
        values, hashes, headers = {}, {}, {}
        total = 0
        with tarfile.open(fileobj=stream, mode="r|xz") as bundle:
            for entry in bundle:
                name = entry.name
                if entry.isdir() and name in install["DIRS"]:
                    continue
                total += entry.size
                if (not entry.isreg() or entry.issparse() or name not in install["ALLOWED"]
                        or name in hashes or not 0 < entry.size <= 64 * 1024**2 or total > api["MAX_BYTES"]):
                    raise SystemExit("Invalid package entry")
                if name in markers and entry.size > 16384:
                    raise SystemExit("Invalid package marker")
                with bundle.extractfile(entry) as data:
                    if name in markers:
                        values[name] = data.read()
                        hashes[name] = api["digest"](values[name])
                    else:
                        header = data.read(20)
                        if name.startswith("bin/"):
                            headers[name] = header
                        digest = hashlib.sha256(header)
                        while chunk := data.read(512 * 1024):
                            digest.update(chunk)
                        hashes[name] = digest.hexdigest()
        if values.keys() != markers:
            raise SystemExit("Missing package marker")
        tree = hashes.pop("SHA256SUMS")
        if sorted(values["SHA256SUMS"].splitlines()) != sorted(
                f"{sha}  {name}".encode() for name, sha in hashes.items()):
            raise SystemExit("Package hashes do not match the release tree")
        marker = values["platform/armada/build-target"]
        target = marker.decode("ascii").strip()
        schema = api["SCHEMA"]
        if (target not in api["TARGETS"].values()
                or values["platform/armada/library-version"] != f"{schema}\n".encode()):
            raise SystemExit("Unsupported release")
        machine = next(arch for arch, platform in api["TARGETS"].items() if platform == target)
        install["compatible"](set(hashes) | {"SHA256SUMS"}, marker, machine)
        for header in headers.values():
            install["check_elf"](header, machine)
    return ({"tag": tag, "size": size, "target": target, "tree": tree, "sha256": package,
             "schema": schema}, hashes)


def make_index(archive, *, channel, serial, valid_days, now):
    if (not api["valid_name"](channel) or not api["valid_number"](serial)
            or not 1 <= valid_days <= 90):
        raise SystemExit("Invalid serial, channel or validity")
    release, _ = inspect_package(archive)
    return {"kind": "wdeck-release-1", **release, "serial": serial, "channel": channel,
            "issued": now, "expires": now + valid_days * 86400}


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
