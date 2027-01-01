#!/usr/bin/python3
"""Prepare, verify or install an Armada release from a trusted checkout."""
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
REQUIRED = (INSTALL["required_files"](ARM) | INSTALL["ARM_HANDOFF"] | INSTALL["ARM_MANAGER"]) - {"SHA256SUMS"}

def complete_arm(files):
    names = set(files)
    if INSTALL["LAYOUT"] in names:
        return names == REQUIRED | INSTALL["SYSTEM_FILES"] | {INSTALL["LAYOUT"]}
    return names in (REQUIRED, REQUIRED - INSTALL["ARM_MANAGER"])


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
        if package["target"] != ARM or not complete_arm(files) or not INSTALL["ARM_MANAGER"] <= files.keys():
            raise SystemExit("Expected a complete Armada handoff-capable release")
        subprocess.run(["/usr/bin/python3", "-IB", TOOLS / "sign-update.py", archive, "--signing-key", key,
                        "--channel", "stable", "--serial", str(serial), "--days", str(days)], check=True)
        delivery["publish"](stage, dest)
        INSTALL["sync_dir"](issuer)
    print(f"{tag} {commit} {dest / 'assets'}")


def verified_assets(directory, key):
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
    if (any(document[k] != value for k, value in release.items()) or not complete_arm(files)
            or (INSTALL["LAYOUT"] in files) != (document["kind"] == "wdeck-release-2")):
        raise SystemExit("Package does not match the signed release")
    return document, files


def verify(directory, public, resident_from=None):
    key = API["key_bytes"](API["read_regular"](public, 1024))
    document, files = verified_assets(directory, key)
    tag = document["tag"]
    if resident_from is not None:
        before, old = verified_assets(resident_from, key)
        if before["serial"] >= document["serial"] or before["tree"] == document["tree"]:
            raise SystemExit("Expected a newer serial and a different release tree")
        guard = "platform/armada/core-handoff.py"
        if API["digest"]((REPO / guard).read_bytes()) != old[guard]:
            raise SystemExit("Use the trusted checkout matching the original handoff guard")
        resident = runpy.run_path(str(REPO / guard))["RESIDENT"]
        changed = sorted(name for name in resident if name not in old or old[name] != files.get(name))
        if changed:
            raise SystemExit("Changed resident files: " + ", ".join(changed))
        print(f"Matching {len(resident)} resident files from {before['tag']}")
    print(f"Verified {tag} serial {document['serial']} tree {document['tree']}")


def resume_install(document):
    # The installer can be interrupted after publishing the directory but
    # before selecting it. Never replace that directory or its startup policy.
    with API["installation"](recovery=True) as base:
        journal = API["Journal"](base)
        release = journal.releases / document["tag"]

        def selection():
            if os.path.lexists(journal.file) or os.path.lexists(journal.config):
                raise SystemExit("设备已有更新记录，请使用签名更新或继续原登记")
            return journal.selection_link() if os.path.lexists(base / "current") else None

        original = selection()
        snapshot = API["validated"](release, API["release"](document))

        def recheck():
            if (release.resolve(strict=True) != release or API["evidence"](release) != snapshot
                    or selection() != original):
                raise SystemExit("核验期间安装目录或启动选择已变化")

        recheck()
        if original is None or original[0] != release.name:
            INSTALL["select_release"](release, base, False, before_switch=recheck)


def onboard(action, directory, public, expected_tag):
    if API["TARGET"] != ARM or not os.getuid() or os.getuid() != os.geteuid() or os.getenv("WDECK_TRIAL") == "1":
        raise SystemExit("请使用 Armada 掌机的普通登录用户")
    pem = API["read_regular"](public, 1024)
    doc, files = verified_assets(directory, API["key_bytes"](pem))
    tag = doc["tag"]
    if tag != expected_tag:
        raise SystemExit("签名版本与预期发行标签不一致")
    installer = TOOLS / "install-armada.py"
    if API["digest"](installer.read_bytes()) != files["platform/armada/install-armada.py"]:
        raise SystemExit("请使用本次发行对应的可信安装工具")
    python = ["/usr/bin/python3", "-IB"]
    release = Path.home().resolve() / ".local/share/wdeck/releases" / tag
    if action == "install":
        if os.path.lexists(release):
            resume_install(doc)
        else:
            subprocess.run([*python, installer, tag, "--archive", directory / (tag + ".tar.xz"),
                            "--sha256", doc["sha256"]], check=True)
        print("请正常进入 wDeck，保持主页打开，再执行 enroll。")
        return
    # Check the program actually using the formal database. A selected
    # directory alone may be waiting for the next login.
    status = runpy.run_path(str(TOOLS / "device-status.py"))
    snapshot = API["validated"](release, API["release"](doc))
    try:
        live = status["inspect"](None)
    except status["Refused"] as error:
        raise SystemExit(status["ERRORS"].get(str(error), "请先正常进入 wDeck")) from None
    if (live["release"] != tag or not live["formal_library"] or live["schema"] != doc["schema"]
            or API["evidence"](release) != snapshot):
        raise SystemExit("运行版本、正式库或安装文件与发行记录不一致")
    with tempfile.TemporaryDirectory() as tmp:
        # Enroll the same public bytes used for verification, even if the
        # external key file was replaced during the heartbeat check.
        pinned = Path(tmp) / "public.pem"
        pinned.write_bytes(pem)
        subprocess.run([*python, release / "platform/armada/wdeck-update.py", "enroll",
                        "--public", pinned, "--tree", doc["tree"], "--serial", str(doc["serial"]),
                        "--channel", "stable", "--source", API["GITHUB_LATEST"]], check=True)
    print("登记完成。之后请在更新中心检查更新。")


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
    for name, description in (("verify", "verify the three downloaded assets without executing them"),
                              ("install", "install a verified release before initial enrollment"),
                              ("enroll", "enroll the running release for future stable updates")):
        check = commands.add_parser(name, help=description)
        check.add_argument("directory", type=Path)
        check.add_argument("--public", required=True, type=Path, help="independently trusted public PEM")
        if name == "verify":
            check.add_argument("--resident-from", type=Path, help="prior signed assets for immediate switching")
        else:
            check.add_argument("--expected-tag", required=True, help="independently confirmed release tag")
    args = cli.parse_args()
    os.umask(0o077)
    if args.action == "init":
        initialize(issuer_path(args.issuer), args.last)
    elif args.action == "prepare":
        prepare(issuer_path(args.issuer), args.revision, args.signing_key, args.days)
    elif args.action == "verify":
        prior = args.resident_from.resolve(strict=True) if args.resident_from else None
        verify(args.directory.resolve(strict=True), args.public, prior)
    else:
        onboard(args.action, args.directory.resolve(strict=True), args.public, args.expected_tag)


if __name__ == "__main__":
    try:
        main()
    except (API["Failure"], OSError, subprocess.SubprocessError, ValueError) as failure:
        raise SystemExit(str(failure)) from None
