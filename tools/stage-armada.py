#!/usr/bin/env python3
"""Upload one verified ARM64 delivery. No installation or session changes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import secrets
import stat
import subprocess
import sys


TOOLS = ("desktop-shortcut.py", "install-armada.py", "wdeck-update.py")
MANIFEST = "SHA256SUMS"
DIRECTORY = re.compile(r"wdeck-stage-[a-f0-9]{24}")
DIGEST = re.compile(r"[0-9a-f]{64}")
ARCHIVE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}\.tar\.xz")


def verify(directory, digest):
    manifest = directory / MANIFEST
    info = manifest.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_size > 4096:
        raise ValueError("Invalid manifest")
    data = manifest.read_bytes()
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError("Manifest digest mismatch")
    files = {}
    for line in data.decode("ascii").splitlines():
        expected, _, name = line.partition("  ")
        if not DIGEST.fullmatch(expected) or name in files or not (name in TOOLS or ARCHIVE.fullmatch(name)):
            raise ValueError("Invalid manifest entry")
        files[name] = expected
    if len(files) != len(TOOLS) + 1 or not set(TOOLS) <= files.keys():
        raise ValueError("Expected one ARM64 delivery")
    if {p.name for p in directory.iterdir()} != {MANIFEST, *files}:
        raise ValueError("Delivery contains missing or extra files")
    for name, expected in files.items():
        path = directory / name
        if not stat.S_ISREG(path.lstat().st_mode):
            raise ValueError("Expected regular files")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                raise ValueError("Delivery file digest mismatch")
    return next(name for name in files if name not in TOOLS)


def receive(action, digest, archive, name, expected):
    # Called by a short-lived interpreter over SSH. Keep uploads outside releases.
    base = Path.home() / ".local/share"
    if not DIRECTORY.fullmatch(name) or not ARCHIVE.fullmatch(archive):
        raise ValueError("Invalid staging request")
    directory = base / name
    if action == "prepare":
        directory.mkdir(mode=0o700, parents=True)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("Expected a private directory")
    identity = [info.st_dev, info.st_ino]
    if action == "prepare":
        print(json.dumps(identity))
        return
    if identity != expected:
        raise ValueError("Staging directory changed")
    if action == "verify":
        if verify(directory, digest) != archive or not os.path.samestat(info, directory.lstat()):
            raise ValueError("Unexpected delivery")
        print("verified")
    elif action == "discard":
        fd = os.open(directory, os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            names = os.listdir(fd)
            if not os.path.samestat(info, os.fstat(fd)) or not set(names) <= {*TOOLS, MANIFEST, archive}:
                raise ValueError("Unexpected staging contents")
            for filename in names:
                os.unlink(filename, dir_fd=fd)
            if not os.path.samestat(info, directory.lstat()):
                raise ValueError("Staging directory changed")
            directory.rmdir()
        finally:
            os.close(fd)
        print("removed")


def upload(host, directory, digest, options):
    archive = verify(directory, digest)
    code = "__name__ = 'wdeck_stage'\n" + Path(__file__).read_text(encoding="utf-8")

    name = "wdeck-stage-" + secrets.token_hex(12)
    relative = ".local/share/" + name

    def remote(action, expected=None):
        payload = f"{code}\nreceive({action!r}, {digest!r}, {archive!r}, {name!r}, {expected!r})\n"
        result = subprocess.run(["ssh", "-T", *options, "--", host, "python3", "-IB", "-"],
                                input=payload.encode(), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                timeout=45, check=True)
        return result.stdout.decode("ascii").strip()

    try:
        identity = json.loads(remote("prepare"))
        if (not isinstance(identity, list) or len(identity) != 2
                or not all(type(n) is int and n >= 0 for n in identity)):
            raise ValueError("Invalid staging receipt")
    except (OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt):
        print(f"无法确认是否创建了 ~/{relative}", file=sys.stderr)
        raise
    user, sep, address = host.rpartition("@")
    scp_host = f"{user}{sep}[{address}]" if ":" in address else host
    try:
        subprocess.run(["scp", "-q", *options, "--", MANIFEST, *TOOLS, archive, f"{scp_host}:{relative}/"],
                       cwd=directory, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=300, check=True)
        if remote("verify", identity) != "verified":
            raise ValueError("Remote verification failed")
    except (OSError, ValueError, subprocess.SubprocessError, KeyboardInterrupt):
        try:
            if remote("discard", identity) != "removed":
                raise ValueError("No cleanup receipt")
        except (OSError, ValueError, subprocess.SubprocessError):
            print(f"未确认清理本次上传目录，请核对 ~/{relative}", file=sys.stderr)
        raise
    return relative


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("host")
    cli.add_argument("directory", type=Path)
    cli.add_argument("--manifest-sha256", type=str.lower, required=True)
    cli.add_argument("--known-hosts", type=Path)
    args = cli.parse_args(argv)
    if sys.version_info < (3, 11):
        cli.error("Python 3.11 or newer is required")
    if not DIGEST.fullmatch(args.manifest_sha256):
        cli.error("provide a trusted SHA-256 for SHA256SUMS")
    ssh = runpy.run_path(str(Path(__file__).with_name("device-status.py")))
    known = ssh["validate_hosts"](cli, [args.host], args.known_hosts)
    try:
        print(upload(args.host, args.directory, args.manifest_sha256, ssh["ssh_options"](known)))
    except KeyboardInterrupt:
        return 130
    except (OSError, ValueError, subprocess.SubprocessError):
        print("交付目录校验或上传失败。请核对摘要、文件和 SSH 连接。", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
