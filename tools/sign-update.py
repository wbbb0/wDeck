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


def make_index(archive, *, channel, serial, valid_days, now):
    size = archive.stat().st_size
    tag = archive.name.removesuffix(".tar.xz")
    if (archive.name != tag + ".tar.xz" or not api["valid_name"](tag)
            or not api["valid_name"](channel) or not api["valid_number"](serial)
            or not api["valid_number"](size, api["MAX_BYTES"]) or not 1 <= valid_days <= 90):
        raise SystemExit("Invalid release, serial, channel or validity")
    with archive.open("rb") as stream:
        package = hashlib.file_digest(stream, "sha256").hexdigest()
        stream.seek(0)
        with tarfile.open(fileobj=stream, mode="r:xz") as bundle:
            names = [entry.name for entry in bundle if not entry.isdir()]
            if set(names) != api["NEEDED"] or len(names) != len(set(names)):
                raise SystemExit("Incomplete or unexpected release files")

            def small(name):
                member = bundle.getmember(name)
                if not member.isreg() or not 0 < member.size <= 16384:
                    raise SystemExit("Invalid package marker")
                return bundle.extractfile(member).read()

            tree = api["digest"](small("SHA256SUMS"))
            target = small("platform/armada/build-target").decode("ascii").strip()
            schema = int(small("platform/armada/library-version"))
            if target not in api["TARGETS"].values() or schema != api["SCHEMA"]:
                raise SystemExit("Unsupported release")
    return {"kind": "wdeck-release-1", "tag": tag, "serial": serial, "size": size, "target": target,
            "tree": tree, "sha256": package, "schema": schema, "channel": channel,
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
