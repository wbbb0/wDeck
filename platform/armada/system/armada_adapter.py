"""Fixed Armada helper group; shared exclusion with the vendor update worker."""
from contextlib import contextmanager
import fcntl
from functools import lru_cache
import os
from pathlib import Path
import runpy
import stat

from material import check, private_directory

HERE = Path(__file__).parent
BASE = Path("/run/wdeck-update")
UNIT = "wdeck-armada-update.service"
KEY = "system/armada-update/"
targets = {
    KEY + "update-helper": (Path("/var/usrlocal/libexec/wdeck-update"), 0o755),
    KEY + "service": (Path("/etc/systemd/system") / UNIT, 0o644),
    KEY + "policy.rules": (Path("/etc/polkit-1/rules.d/49-wdeck-update.rules"), 0o644),
}


@lru_cache(maxsize=1)
def _trusted():
    return runpy.run_path(str(HERE / "install-update-helper.py")), runpy.run_path(str(HERE / "update-helper"))


def validate(files):
    installer, _ = _trusted()
    check(files[KEY + "service"] == installer["SERVICE"] and
          files[KEY + "policy.rules"] == installer["POLICY"], "requires separate policy review")
    data = files[KEY + "update-helper"]
    check(data.startswith(b"#!/usr/bin/python3 -IBS\n"))
    compile(data, "<wDeck Armada helper>", "exec", dont_inherit=True)


def snapshot():
    installer, _ = _trusted()
    lines = installer["systemctl"]("show", UNIT, "-p", "ActiveState", "-p", "FragmentPath",
                                    "-p", "DropInPaths", "-p", "LoadState")
    state = dict(line.split("=", 1) for line in lines.decode("utf-8").splitlines())
    check(state["ActiveState"] == "inactive" and not state["DropInPaths"]
          and state["LoadState"] in ("loaded", "not-found") and not os.path.lexists(BASE / "request"),
          "busy")
    loaded = state["LoadState"] == "loaded"
    check(state["FragmentPath"] == (str(targets[KEY + "service"][0]) if loaded else ""), "conflict")
    return state


@contextmanager
def guard():
    _, helper = _trusted()
    private_directory(Path("/usr"))
    local = Path("/usr/local")
    check(local.is_symlink() and local.lstat().st_uid == 0
          and os.readlink(local) in ("../var/usrlocal", "/var/usrlocal"), "unsupported")
    for command in (helper["TOOLS"], helper["UPDATE"]):
        info = Path(command).stat()
        check(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022
              and os.access(command, os.X_OK), "unsupported")
    private_directory(BASE.parent)
    if not BASE.exists():
        BASE.mkdir(mode=0o755)
        BASE.chmod(0o755)
    private_directory(BASE)
    fd = os.open(BASE / "lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        check(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == 0
              and not info.st_mode & 0o022)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        helper["require_idle"]()
        snapshot()
        yield
    finally:
        os.close(fd)


def before_publish():
    _, helper = _trusted()
    helper["require_idle"]()
    snapshot()


def _reload(enabled):
    installer, _ = _trusted()
    installer["systemctl"]("daemon-reload")
    check((snapshot()["LoadState"] == "loaded") == enabled, "unconfirmed")


def activate(before, enabled):
    _reload(enabled)


def restore(before):
    _reload(before["LoadState"] == "loaded")
