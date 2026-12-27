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
        # The optional ARM desktop shortcut is the only tool outside the tar.
        if source.name != "desktop-shortcut.py" and hashes["platform/armada/" + dest.name] != checksum:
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
