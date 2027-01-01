#!/usr/bin/python3
"""Assemble a new, unsigned installation directory from a frozen Linux checkout."""
import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile

TOOLS = Path(__file__).resolve().parent
SIGN = runpy.run_path(str(TOOLS / "sign-update.py"))
ARCH = {"arm64": "aarch64", "x86_64": "x86_64"}

def materials(stage, target, version="2"):
    """Build-time sources only. Installed tools never install these materials."""
    installer = SIGN["api"]["INSTALL"]
    if version not in ("1", "2"):
        raise SystemExit("Unsupported release format")
    expected = installer["required_files"](target)
    if target == "armada-aarch64":
        expected |= installer["ARM_HANDOFF"] | installer["ARM_MANAGER"]
        if version == "2":
            for name in installer["ARM_DESKTOP"]:
                shutil.copyfile(TOOLS / Path(name).name, stage / name)
            expected |= installer["ARM_DESKTOP"]
            for name in installer["SYSTEM_COMPONENTS"]["power"]:
                dest = stage / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                source = (stage / "platform/armada/handheld.py" if dest.name == "handheld.py"
                          else TOOLS.parent / "platform/armada/power" / dest.name)
                shutil.copyfile(source, dest)
            helper = runpy.run_path(str(TOOLS / "install-update-helper.py"))
            sources = {"update-helper": (TOOLS.parent / "platform/armada/update-helper").read_bytes(),
                       "service": helper["SERVICE"], "policy.rules": helper["POLICY"]}
            for name, data in sources.items():
                dest = stage / "system/armada-update" / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(data)
            expected |= installer["SYSTEM_FILES"]
    if version == "2":
        installer["write_layout"](stage, target)
        expected |= {installer["LAYOUT"]}
    actual = {p.relative_to(stage).as_posix() for p in stage.rglob("*") if p.is_file()} | {"SHA256SUMS"}
    if actual != expected:
        raise SystemExit(f"Package layout differs from installer: {sorted(actual ^ expected)}")
    for name in actual - {"SHA256SUMS"}:
        (stage / name).chmod(installer["file_mode"](name))


def assemble(archive, arch):
    # Use the same archive, platform and ELF checks as the signing tool.
    release, hashes = SIGN["inspect_package"](archive)
    if release["target"] != SIGN["api"]["TARGETS"][ARCH[arch]]:
        raise SystemExit("Unexpected release target")
    selected = [TOOLS / "install-armada.py", TOOLS / "wdeck-update.py"]
    if arch == "arm64":
        selected.append(TOOLS / "desktop-shortcut.py")
    else:
        platform = TOOLS.parent / "platform/armada"
        selected.extend([platform / "wdeck-login", platform / "wdeck.desktop"])
    checksums = {archive.name: release["sha256"]}
    for source in selected:
        dest = archive.parent / source.name
        shutil.copyfile(source, dest)
        dest.chmod(0o755 if dest.name == "wdeck-login" else 0o644)
        with dest.open("rb") as file:
            checksum = hashlib.file_digest(file, "sha256").hexdigest()
        # Legacy ARM packages shipped the desktop shortcut separately.
        embedded = hashes.get("platform/armada/" + dest.name)
        if (embedded is not None or source.name != "desktop-shortcut.py") and embedded != checksum:
            raise SystemExit(f"Different inside and outside the release: {dest.name}")
        checksums[dest.name] = checksum
    manifest = archive.parent / "SHA256SUMS"
    manifest.write_text("".join(f"{digest}  {name}\n" for name, digest in sorted(checksums.items())),
                        encoding="ascii")
    subprocess.run(["sha256sum", "--check", "--strict", manifest.name],
                   cwd=archive.parent, check=True)
    return hashlib.sha256(manifest.read_bytes()).hexdigest()


def publish(stage, output):
    # Same-parent, no-replace directory publication, including empty directories
    # and dangling symlinks created during a build.
    rename = ctypes.CDLL(None, use_errno=True).renameat2
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    if rename(-100, os.fsencode(stage), -100, os.fsencode(output), 1) != 0:  # AT_FDCWD, RENAME_NOREPLACE
        raise OSError(ctypes.get_errno(), "Cannot publish new delivery directory", str(output))


def build(arch, tag, output):
    if not SIGN["api"]["valid_name"](tag) or not output.name or output.name == "..":
        raise SystemExit("Invalid release tag or destination")
    output = output.parent.resolve() / output.name
    if os.path.lexists(output):
        raise SystemExit("The delivery directory already exists")
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".delivery-", dir=output.parent) as temp:
        stage = Path(temp) / "files"
        stage.mkdir(mode=0o700)
        archive = stage / f"{tag}.tar.xz"
        subprocess.run(["bash", TOOLS / "package-linux", arch, archive], check=True)
        digest = assemble(archive, arch)
        publish(stage, output)
    print(f"{digest}  {output / 'SHA256SUMS'}")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("arch", choices=ARCH)
    cli.add_argument("tag")
    cli.add_argument("output", type=Path)
    args = cli.parse_args()
    os.umask(0o077)
    build(args.arch, args.tag, args.output)
