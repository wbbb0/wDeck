#!/usr/bin/python3
"""Reserve a release serial and build verified public assets without uploading them."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import runpy
import shutil
import stat
import subprocess
import tempfile

TOOLS = Path(__file__).resolve().parent
REPO = TOOLS.parent
SIGN = runpy.run_path(str(TOOLS / "sign-update.py"))
API = SIGN["api"]
INSTALL = API["INSTALL"]
SERIAL_LIMIT = API["MAX_SERIAL"]
ARM = "armada-aarch64"


def issuer_path(path):
    path = path.resolve()
    if path.is_relative_to(REPO):
        raise SystemExit("Use an issuer directory outside the source repository")
    return path


def initialize(issuer, last):
    if not 0 <= last < SERIAL_LIMIT:
        raise SystemExit("Invalid initial release serial")
    issuer.mkdir(mode=0o700)
    API["save"](issuer / "serial.json", {"last": last})
    INSTALL["sync_dir"](issuer.parent)


def reserve(issuer):
    lock = issuer / "serial.lock"
    path = issuer / "serial.json"
    if not issuer.is_dir():
        raise SystemExit("Initialize the issuer directory first")
    INSTALL["private"](issuer)
    fd = os.open(lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "rb") as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or info.st_nlink != 1 or info.st_mode & 0o077):
            raise SystemExit("Invalid issuer lock")
        if not os.path.samestat(info, lock.lstat()):
            raise SystemExit("Issuer lock changed")
        data = API["decode"](API["read_regular"](path, 128, private=True))
        last = data.get("last")
        if set(data) != {"last"} or type(last) is not int or not 0 <= last < SERIAL_LIMIT:
            raise SystemExit("Invalid or exhausted release serial")
        serial = last + 1
        API["save"](path, {"last": serial})
        return serial


def prepare(issuer, revision, signing_key, days):
    key = signing_key.resolve(strict=True)
    if key.is_relative_to(REPO):
        raise SystemExit("Keep the signing key outside the source repository")
    if not 1 <= days <= 90:
        raise SystemExit("Invalid release validity")
    commit = subprocess.check_output(
        ["git", "-C", REPO, "rev-parse", "--verify", "--end-of-options", revision + "^{commit}"],
        text=True).strip()
    serial = reserve(issuer)
    tag = f"wd-{serial}-{commit[:12]}"
    dest = issuer / tag
    delivery = runpy.run_path(str(TOOLS / "package-delivery.py"))
    with tempfile.TemporaryDirectory(prefix=".issue-", dir=issuer) as tmp:
        stage = Path(tmp) / tag
        stage.mkdir(mode=0o700)
        bundle = stage / "delivery"
        subprocess.run(["bash", TOOLS / "verify-release", commit, "arm64", bundle, str(serial)], check=True)
        assets = stage / "assets"
        assets.mkdir(mode=0o700)
        name = tag + ".tar.xz"
        archive = assets / name
        shutil.copyfile(bundle / name, archive)
        package, files = SIGN["inspect_package"](archive)
        if package["target"] != ARM or not INSTALL["ARM_HANDOFF"] <= files.keys():
            raise SystemExit("Expected a complete Armada handoff-capable release")
        subprocess.run(["/usr/bin/python3", "-IB", TOOLS / "sign-update.py", archive, "--signing-key", key,
                        "--channel", "stable", "--serial", str(serial), "--days", str(days)], check=True)
        delivery["publish"](stage, dest)
        INSTALL["sync_dir"](issuer)
    print(f"{tag} {commit} {dest / 'assets'}")


def verify(directory, public):
    key = API["key_bytes"](API["read_regular"](public, 1024))
    with tempfile.TemporaryDirectory() as tmp:
        document, _ = API["manifest"]({"key": key, "channel": "stable"}, Path(tmp),
                                      str(directory), expected_target=ARM)
    tag = document["tag"]
    if not re.fullmatch(rf"wd-{document['serial']}-[0-9a-f]{{12}}", tag):
        raise SystemExit("Invalid public release tag")
    package = directory / (tag + ".tar.xz")
    if {path.name for path in directory.iterdir()} != {package.name, "release.json", "release.sig"}:
        raise SystemExit("Expected exactly three public release assets")
    if package.is_symlink() or not package.is_file() or package.stat().st_size != document["size"]:
        raise SystemExit("Package does not match the signed release")
    with package.open("rb") as payload:
        if hashlib.file_digest(payload, "sha256").hexdigest() != document["sha256"]:
            raise SystemExit("Package does not match the signed release")
    release, files = SIGN["inspect_package"](package)
    if any(document[key] != value for key, value in release.items()) or not INSTALL["ARM_HANDOFF"] <= files.keys():
        raise SystemExit("Package does not match the signed release")
    print(f"Verified {tag} serial {document['serial']} tree {document['tree']}")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest="action", required=True)
    init = commands.add_parser("init", help="initialize the sole issuer state from the last serial used")
    init.add_argument("issuer", type=Path)
    init.add_argument("--last", required=True, type=int)
    build = commands.add_parser("prepare", help="build and sign a stable release candidate")
    build.add_argument("issuer", type=Path)
    build.add_argument("revision")
    build.add_argument("--signing-key", required=True, type=Path)
    build.add_argument("--days", default=90, type=int)
    check = commands.add_parser("verify", help="verify the three downloaded assets without executing them")
    check.add_argument("directory", type=Path)
    check.add_argument("--public", required=True, type=Path)
    args = cli.parse_args()
    os.umask(0o077)
    if args.action == "init":
        initialize(issuer_path(args.issuer), args.last)
    elif args.action == "prepare":
        prepare(issuer_path(args.issuer), args.revision, args.signing_key, args.days)
    else:
        verify(args.directory.resolve(strict=True), args.public)


if __name__ == "__main__":
    try:
        main()
    except (API["Failure"], OSError, subprocess.SubprocessError, ValueError) as failure:
        raise SystemExit(str(failure)) from None
