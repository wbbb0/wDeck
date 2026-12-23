#!/usr/bin/python3
"""Install a verified local bundle without starting it, or select an earlier release."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import uuid

FILES = {
    "bin/wdeck-" + n for n in
    "session home switcher shell import files metadata-worker workflow-metadata performance-recover rar-worker".split()
}
FILES |= {"platform/armada/" + f for f in "arm entry supervise controller.sh controller.py notifications.py devices.json".split()}
FILES |= {"bin/libunrar.so", "licenses/UnRAR.txt", "SHA256SUMS"}
OPTIONAL = {"platform/armada/buttons.py"}
DIRS = {"bin", "licenses", "platform", "platform/armada"}

def check(condition, reason):
    if not condition:
        raise SystemExit(reason)

def private(path):
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    s = path.lstat()
    check(stat.S_ISDIR(s.st_mode) and s.st_uid == os.getuid() and s.st_mode & 0o077 == 0,
          "invalid or non-private wDeck directory")

def extract(stream, root):
    names = set()
    total = 0
    with tarfile.open(fileobj=stream, mode="r:xz") as bundle:
        for m in bundle:
            if m.isdir() and m.name in DIRS:
                continue
            total += m.size
            check(m.isreg() and not m.issparse() and m.name in FILES | OPTIONAL and m.name not in names and
                  0 < m.size <= 64*1024**2 and total <= 256*1024**2, "unexpected release contents")
            dst = root / m.name
            dst.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            with bundle.extractfile(m) as source, dst.open("xb") as out:
                shutil.copyfileobj(source, out)
                check(out.tell() == m.size, "partial file")
            if m.name.startswith("bin/") or dst.name in ("arm", "entry", "supervise"):
                dst.chmod(0o700)
            names.add(m.name)
    check(FILES <= names, "incomplete bundle")

def verify(root):
    seen = {"SHA256SUMS"}
    for line in (root / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        digest, name = line.split("  ", 1)
        check(name in (FILES | OPTIONAL) - seen, "bad manifest")
        seen.add(name)
        path = root / name
        check(path.is_file() and path.resolve() == path, "unexpected path")
        with path.open("rb") as f:
            check(hashlib.file_digest(f, "sha256").hexdigest() == digest, "release hash mismatch")
    check(FILES <= seen and seen == {str(p.relative_to(root)) for p in root.rglob("*") if not p.is_dir()},
          "unexpected files")
    if os.uname().machine == "aarch64":
        for f in (root/"bin").iterdir():
            result = subprocess.run(["ldd", f], env={"LC_ALL": "C", "PATH": "/usr/bin:/bin"},
                                    capture_output=True, check=True, timeout=8)
            check(b"not found" not in result.stdout + result.stderr, "missing dynamic library for " + f.name)
    for name in ("arm", "supervise", "entry", "controller.sh"):
        subprocess.run(["/usr/bin/bash", "-n", root/"platform/armada"/name], check=True, timeout=8)

def main():
    os.umask(0o077)
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("tag")
    cli.add_argument("--archive", type=Path)
    cli.add_argument("--sha256")
    opt = cli.parse_args()
    check(bool(opt.archive) == bool(opt.sha256), "provide both archive and SHA256, or neither for rollback")
    check(re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9_.-]{0,79}", opt.tag), "invalid tag")
    base = Path.home().resolve()/".local/share/wdeck"
    releases = base / "releases"
    private(base)
    private(releases)
    check(base.resolve() == base and releases.resolve() == releases, "unexpected install path")
    final = releases / opt.tag
    current = base / "current"
    with os.fdopen(os.open(base/"install.lock", os.O_CREAT|os.O_RDWR|os.O_NOFOLLOW, 0o600), "r+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        check(current.is_symlink() or not current.exists(), "current is not a symlink")
        if opt.archive:
            check(not final.exists() and not final.is_symlink(), "release already exists")
            with opt.archive.open("rb") as stream:
                check(hashlib.file_digest(stream, "sha256").hexdigest() == opt.sha256.lower(), "archive SHA256 mismatch")
                stream.seek(0)
                with tempfile.TemporaryDirectory(dir=releases, prefix=".stage-") as temp:
                    fresh = Path(temp) / "release"
                    fresh.mkdir()
                    extract(stream, fresh)
                    verify(fresh)
                    fresh.rename(final)
        else:
            check(final.resolve() == final and final.is_dir(), "unknown version")
            verify(final)
        pending = base / (".current-" + uuid.uuid4().hex)
        pending.symlink_to(final.relative_to(base))
        try:
            pending.replace(current)
        finally:
            pending.unlink(missing_ok=True)
        print("Selected", final.name, "for the next manual start")

if __name__ == "__main__":
    main()
