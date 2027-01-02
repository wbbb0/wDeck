#!/usr/bin/python3
"""Create independently signed administrator media from an audited checkout."""
import argparse
import base64
import hashlib
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import zlib

TOOLS = Path(__file__).resolve().parent
ARMADA = TOOLS.parent / "platform/armada"
ISSUE = runpy.run_path(str(TOOLS / "issue-release.py"))
API = ISSUE["API"]
INSTALL = API["INSTALL"]
TEMPLATE = ARMADA / "admin/wdeck-admin"
ADMIN = runpy.run_path(str(TEMPLATE))


def legacy_digest(name, directory):
    """Read independent previous release materials, never an installed service tree."""
    members = sorted(INSTALL["SYSTEM_COMPONENTS"][name])
    if {path.name for path in directory.iterdir()} != {Path(key).name for key in members}:
        raise SystemExit("Incomplete previous group")
    records = []
    for key in members:
        data = API["read_regular"](directory / Path(key).name, 128 * 1024)
        records.append(dict(path=key, mode=INSTALL["file_mode"](key), size=len(data),
                            sha256=API["digest"](data)))
    return INSTALL["component_digest"](records)


def build(assets, public, tag, signing_key, output, legacy):
    assets = assets.resolve(strict=True)
    key = API["key_bytes"](API["read_regular"](public, 1024))
    document, hashes = ISSUE["verified_assets"](assets, key)
    if document["kind"] != "wdeck-release-2" or document["tag"] != tag:
        raise SystemExit("Expected a matching signed Armada v2 release")
    if output.resolve().is_relative_to(assets) or signing_key.resolve().is_relative_to(TOOLS.parent):
        raise SystemExit("Keep administrator media and private keys separate")
    admin_key = subprocess.check_output(
        ["/usr/bin/openssl", "pkey", "-in", signing_key, "-pubout"], env=API["SYS"])
    if API["key_bytes"](admin_key) == key:
        raise SystemExit("Use a separate administrator signing key")
    files = {name: (ARMADA / "system" / name).read_bytes() for name in ADMIN["MODULES"]}
    files.update({name: (TOOLS / name).read_bytes() for name in ADMIN["TOOLS"]})
    files.update({"handheld.py": (ARMADA / "handheld.py").read_bytes(),
                  "update-helper": (ARMADA / "update-helper").read_bytes(),
                  "power-lease": (ARMADA / "power/lease").read_bytes()})
    # No executable is taken from the signed archive. Even files shared by
    # both tracks have to match the independently audited source exactly.
    for name, path in ADMIN["SHARED"].items():
        if API["digest"](files[name]) != hashes[path]:
            raise SystemExit("Checkout differs from release: " + name)
    helper = runpy.run_path(str(TOOLS / "install-update-helper.py"))
    for name, value in (("service", helper["SERVICE"]), ("policy.rules", helper["POLICY"])):
        if API["digest"](value) != hashes["system/armada-update/" + name]:
            raise SystemExit("Installer differs from release: " + name)
    files["action"] = (ARMADA / "system/org.wdeck.system.policy.in").read_bytes()
    files["admin_install.py"] = (ARMADA / "admin/admin_install.py").read_bytes()
    files["release.json"] = API["read_regular"](assets / "release.json", API["MAX_MANIFEST"])
    files["release.sig"] = API["read_regular"](assets / "release.sig", 64)
    if API["decode"](files["release.json"]) != document:
        raise SystemExit("Release changed")
    trust = dict(key=key, channel="stable", target=ISSUE["ARM"], source=API["GITHUB_RELEASES"],
                 legacy={name: legacy_digest(name, path) for name, path in legacy.items()})
    files["trust.json"] = API["encode"](trust)
    raw = API["encode"]({k: base64.b64encode(v).decode("ascii") for k, v in files.items()})
    source = TEMPLATE.read_bytes()
    assert source.count(b"MEDIA = None") == 1
    script = source.replace(b"MEDIA = None", b"MEDIA = " + repr(base64.b64encode(zlib.compress(raw))).encode())
    compile(script, "wdeck-admin", "exec")
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        stage = Path(temp) / "media"
        stage.mkdir(mode=0o700)
        tool = stage / "wdeck-admin"
        tool.write_bytes(script)
        command = ["/usr/bin/openssl", "pkeyutl", "-sign", "-rawin", "-inkey", signing_key,
                   "-in", tool, "-out", stage / "wdeck-admin.sig"]
        subprocess.run(command, env=API["SYS"], check=True)
        if (stage / "wdeck-admin.sig").stat().st_size != 64:
            raise SystemExit("Expected an Ed25519 signature")
        runpy.run_path(str(TOOLS / "package-delivery.py"))["publish"](stage, output)
    print("Administrator public DER SHA256", hashlib.sha256(bytes.fromhex(API["key_bytes"](admin_key))).hexdigest())
    print("Administrator tool SHA256", API["digest"](script))
    print("Target", tag, API["digest"](files["release.json"]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("assets", type=Path)
    parser.add_argument("--public", type=Path, required=True)
    parser.add_argument("--expected-tag", required=True)
    parser.add_argument("--admin-signing-key", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    for component in INSTALL["SYSTEM_COMPONENTS"]:
        parser.add_argument("--legacy-" + component, type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    previous = {name: path for name in INSTALL["SYSTEM_COMPONENTS"]
                if (path := getattr(args, "legacy_" + name.replace("-", "_")))}
    build(args.assets, args.public, args.expected_tag, args.admin_signing_key, args.output, previous)
