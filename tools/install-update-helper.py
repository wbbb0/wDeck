#!/usr/bin/python3 -IBS
"""Administrator-only installation. Never run by the regular bundle installer."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile

HELPER = Path("/usr/local/libexec/wdeck-update")
UNIT = Path("/etc/systemd/system/wdeck-armada-update.service")
RULE = Path("/etc/polkit-1/rules.d/49-wdeck-update.rules")
RUNTIME = Path("/run/wdeck-update")
SERVICE = b"""[Unit]
Description=wDeck Armada system update
ConditionPathExists=/run/wdeck-update/request

[Service]
Type=exec
UMask=0077
ExecStart=/usr/bin/systemd-inhibit --what=sleep:shutdown --mode=block --who=wDeck --why=Armada-update /usr/local/libexec/wdeck-update --worker
ExecStopPost=/usr/local/libexec/wdeck-update --finish
TimeoutStopSec=infinity
StandardOutput=null
StandardError=null
"""

# The allow rule applies only to this fixed executable. The helper checks the
# active seat again and accepts no command, file name or registry from callers.
POLICY = b"""polkit.addRule(function(action, subject) {
    if (action.id !== "org.freedesktop.policykit.exec") return;
    var program = action.lookup("program");
    if (program !== "/usr/local/libexec/wdeck-update") return;
    return subject.user === "armada" && subject.local && subject.active
        ? polkit.Result.YES : polkit.Result.NO;
});
"""


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def directory(path):
    s = path.lstat()
    check(stat.S_ISDIR(s.st_mode) and s.st_uid == 0 and not s.st_mode & 0o022,
          "untrusted directory " + str(path))


def prepare():
    # Fedora Atomic uses /usr/local -> ../var/usrlocal. Permit that one
    # root-owned link, never an arbitrary resolved destination.
    for base in (Path("/"), Path("/usr"), Path("/run"), Path("/etc"), Path("/etc/systemd"),
                 UNIT.parent, Path("/etc/polkit-1"), RULE.parent):
        directory(base)
    local = HELPER.parent.parent
    if local.is_symlink():
        check(local.lstat().st_uid == 0 and os.readlink(local) in ("../var/usrlocal", "/var/usrlocal"),
              "unexpected /usr/local link")
        directory(Path("/var"))
        local = Path("/var/usrlocal")
    directory(local)
    HELPER.parent.mkdir(mode=0o755, exist_ok=True)
    directory(HELPER.parent)
    RUNTIME.mkdir(mode=0o755, exist_ok=True)
    directory(RUNTIME)


def read_source(source, expected):
    with source.open("rb") as f:
        data = f.read(128 * 1024)
    check(len(data) < 128 * 1024 and data.startswith(b"#!/usr/bin/python3 -IBS\n")
          and hashlib.sha256(data).hexdigest() == expected, "helper digest or format mismatch")
    compile(data, "<wDeck update helper>", "exec")
    return data


def stamp(info):
    return info.st_dev, info.st_ino, info.st_mtime_ns


def existing(path, mode):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    except OSError as error:
        raise RuntimeError("cannot verify " + str(path)) from error
    with os.fdopen(fd, "rb") as stream:
        s = os.fstat(fd)
        check(stat.S_ISREG(s.st_mode) and s.st_nlink == 1 and s.st_uid == 0 and
              stat.S_IMODE(s.st_mode) == mode and s.st_size <= 128 * 1024,
              "refusing to replace unexpected file " + str(path))
        data = stream.read(128 * 1024 + 1)
        check(len(data) == s.st_size and stamp(s) == stamp(path.lstat()), "file changed " + str(path))
        return data, stamp(s)


def put(path, previous, data, mode):
    check(existing(path, mode) == previous, "file changed " + str(path))
    if data is None:
        # Never unlink a name another administrator may have replaced. Move
        # it aside first and verify the actual object before deleting it.
        folder = Path(tempfile.mkdtemp(dir=path.parent, prefix=".wdeck-"))
        moved = folder / path.name
        try:
            path.rename(moved)
            try:
                check(existing(moved, mode) == previous, "file changed " + str(path))
            except Exception:
                # If the name is occupied again, retain both versions.
                os.link(moved, path, follow_symlinks=False)
                moved.unlink()
                raise
            moved.unlink()
        finally:
            if not os.path.lexists(moved):
                folder.rmdir()
        return None
    check(previous is None, "refusing replacement " + str(path))
    with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".wdeck-", delete=False) as temp:
        tmp = Path(temp.name)
        try:
            temp.write(data)
            temp.flush()
            os.fchmod(temp.fileno(), mode)
            os.fsync(temp.fileno())
            info = os.fstat(temp.fileno())
            os.link(tmp, path)
            return data, stamp(info)
        finally:
            tmp.unlink(missing_ok=True)


def systemctl(*args):
    return subprocess.run(["/usr/bin/systemctl", *args], check=True, cwd="/", timeout=15,
                          stdout=subprocess.PIPE, env={"PATH": "/usr/sbin:/usr/bin"}).stdout.strip()


def require_maintenance(api, unit=None, base=None):
    unit = UNIT if unit is None else unit
    base = RUNTIME if base is None else base
    raw = systemctl("show", "--all", unit.name, "-pActiveState", "-pSubState", "-pJob",
                    "-pControlPID", "-pMainPID", "-pLoadState", "-pFragmentPath", "-pDropInPaths")
    try:
        state = api["unique_fields"]([line.split("=", 1) for line in raw.decode().splitlines()])
        check(state.get("LoadState") in ("loaded", "not-found")
              and api["trusted_dropins"](state.get("DropInPaths"))
              and state.get("FragmentPath") == (str(unit) if state["LoadState"] == "loaded" else ""),
              "unexpected update service")
        api["require_maintenance"](state, base)
        return state
    except (api["Refused"], ValueError):
        raise RuntimeError("update service busy or unconfirmed") from None


def change(install, helper, api):
    # Removal needs the same reviewed source and digest. A different existing
    # version must be explicitly removed with its original installer first.
    files = [(HELPER, helper, 0o755), (UNIT, SERVICE, 0o644), (RULE, POLICY, 0o644)]
    if not install:
        files.reverse()  # revoke access before removing executable code
    expected = {}
    for path, data, mode in files:
        previous = existing(path, mode)
        check(previous is None or previous[0] == data, "file changed or different version " + str(path))
        expected[path] = previous

    def verify():
        for path, _, mode in files:
            check(existing(path, mode) == expected[path], "file changed " + str(path))

    require_maintenance(api)
    verify()
    done = []
    reloading = False
    try:
        for path, data, mode in files:
            previous = expected[path]
            if (previous is not None) != install:
                expected[path] = put(path, previous, data if install else None, mode)
                done.append((path, previous, mode))
        if done:
            require_maintenance(api)
            verify()
        reloading = True
        systemctl("daemon-reload")
        state = require_maintenance(api)
        check((state["LoadState"] == "loaded") == install, "update service reload unconfirmed")
        verify()
    except Exception:
        if not done:
            raise
        # A job may have appeared during reload. Never undo files underneath
        # a newly active service or an unrecognized override.
        try:
            require_maintenance(api)
        except Exception as error:
            raise RuntimeError("rollback blocked, check update service and files") from error
        conflicts = []
        for path, previous, mode in reversed(done):
            try:
                put(path, expected[path], previous[0] if previous else None, mode)
            except (OSError, RuntimeError):
                conflicts.append(str(path))
        check(not conflicts, "incomplete rollback, check " + ", ".join(conflicts))
        if reloading:
            systemctl("daemon-reload")
        raise


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("operation", choices=("install", "uninstall"))
    cli.add_argument("source", type=Path, help="reviewed platform/armada/update-helper")
    cli.add_argument("--sha256", required=True, help="trusted digest of the helper source")
    args = cli.parse_args()
    check(os.geteuid() == 0, "run this separate installer as administrator")
    data = read_source(args.source, args.sha256)
    os.umask(0o022)
    prepare()
    os.umask(0o077)
    with (RUNTIME / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        # Use only the bytes already verified against the administrator's
        # digest. The installed copy may be missing or have been modified.
        api = {"__name__": "update_helper"}
        exec(compile(data, "<wDeck update helper>", "exec"), api)
        change(args.operation == "install", data, api)
    print("wDeck update helper " + args.operation + " complete")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        raise SystemExit(str(error)) from None
