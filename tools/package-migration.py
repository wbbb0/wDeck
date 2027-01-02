#!/usr/bin/python3
"""Build the separately authenticated desktop kit from trusted source, never from a package."""
import argparse
import base64
import hashlib
import io
import os
from pathlib import Path
import runpy
import tarfile
import tempfile

TOOLS = Path(__file__).resolve().parent
ISSUE = runpy.run_path(str(TOOLS / "issue-release.py"))
API = ISSUE["API"]


def desktop(folder, files):
    # gio launch may omit %k. Resolve the same fixed XDG application directory
    # on both desktops, without a shell, interpolated filenames or URLs.
    checks = {name: (len(data), API["digest"](data)) for name, data in files.items()}
    launch = (
        "import hashlib,os,pathlib,subprocess;"
        "data=pathlib.Path(os.getenv('XDG_DATA_HOME',''));"
        "base=data if data.is_absolute() else pathlib.Path.home()/'.local/share';"
        f"root=base/'applications'/'{folder}';"
        f"files={checks!r};"
        "ok=all(p.is_file() and not p.is_symlink() and p.stat().st_size==n and "
        "hashlib.sha256(p.read_bytes()).hexdigest()==digest "
        "for name,(n,digest) in files.items() for p in [root/name]);"
        "done=ok and subprocess.call(['/usr/bin/python3','-IB',root/'wdeck-migrate.py'])==0;"
        "error='无法启动迁入工具，请检查解压位置、工具包完整性和 KDialog。';"
        "done or subprocess.call((['/usr/bin/kdialog','--error'] if pathlib.Path('/usr/bin/kdialog').is_file() "
        "else ['/usr/bin/notify-send','wDeck'])+[error])"
    )
    return f"""[Desktop Entry]
Type=Application
Name=wDeck 安装与恢复 ({folder.removeprefix('wdeck-migrate-')})
Icon=system-software-update
Exec=/usr/bin/python3 -IB -c "{launch}"
Terminal=false
StartupNotify=false
Categories=System;
""".encode()


def build(directory, public, expected, output):
    if output.resolve().is_relative_to(directory.resolve()):
        raise SystemExit("Keep migration media separate from the three release assets")
    key = API["key_bytes"](API["read_regular"](public, 1024))
    document, hashes = ISSUE["verified_assets"](directory.resolve(strict=True), key)
    if document["kind"] != "wdeck-release-2" or document["tag"] != expected:
        raise SystemExit("Expected a matching signed v2 release")
    with tempfile.TemporaryDirectory() as tmp:
        pinned, stamp = API["manifest"]({"key": key, "channel": "stable"}, Path(tmp),
                                         str(directory.resolve()), expected_target=ISSUE["ARM"])
        API["require"](pinned == document, "changed")
    # Export only canonical public material, never additional input PEM blocks.
    der = bytes.fromhex(key)
    files = {"public.pem": b"-----BEGIN PUBLIC KEY-----\n" + base64.b64encode(der)
             + b"\n-----END PUBLIC KEY-----\n",
             "target.json": API["encode"](API["release"](document)),
             "identity.json": API["encode"](dict(version=1, serial=document["serial"], manifest=stamp,
                                                key=API["digest"](der)))}
    for name in ("issue-release.py", "sign-update.py", "wdeck-update.py", "install-armada.py",
                 "device-status.py", "wdeck-migrate.py", "migration-system.py"):
        files[name] = (TOOLS / name).read_bytes()
        if name in ("install-armada.py", "wdeck-update.py"):
            if API["digest"](files[name]) != hashes["platform/armada/" + name]:
                raise SystemExit("Use the trusted tools matching the release")
    folder = "wdeck-migrate-" + expected
    files["wdeck-migrate.desktop"] = desktop(folder, files)
    with tempfile.TemporaryDirectory(dir=output.parent) as temporary:
        kit = Path(temporary) / "kit.tar.xz"
        with tarfile.open(kit, "w:xz") as archive:
            directory_entry = tarfile.TarInfo(folder)
            directory_entry.type = tarfile.DIRTYPE
            directory_entry.mode = 0o700
            archive.addfile(directory_entry)
            for name, data in files.items():
                item = tarfile.TarInfo(folder + "/" + name)
                item.mode = 0o700 if name.endswith(".desktop") else 0o600
                item.size = len(data)
                archive.addfile(item, io.BytesIO(data))
        os.link(kit, output)
    print("Kit SHA256", hashlib.sha256(output.read_bytes()).hexdigest())
    print("Ed25519 DER SHA256", API["digest"](der))
    print("Target", expected)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("assets", type=Path)
    cli.add_argument("--public", type=Path, required=True)
    cli.add_argument("--expected-tag", required=True)
    cli.add_argument("--output", type=Path, required=True)
    args = cli.parse_args()
    os.umask(0o077)
    build(args.assets, args.public, args.expected_tag, args.output)
