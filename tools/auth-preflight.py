#!/usr/bin/python3
"""Collect non-sensitive seat and API diagnostics. Never use this as authorization."""
import ctypes
import errno
import json
import os
from pathlib import Path
import subprocess


def read(*args):
    try:
        result = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=4, check=True,
                                env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"}, text=True)
    except (OSError, subprocess.SubprocessError):
        return None
    return result.stdout.strip()


def library(name):
    try:
        ctypes.CDLL(name)
    except OSError:
        return False
    return True


def login_session(pid):
    try:
        system = ctypes.CDLL("libsystemd.so.0")
        value = ctypes.c_char_p()
        code = system.sd_pid_get_session(pid, ctypes.byref(value))
        if code < 0:
            return None if code == -errno.ENODATA else "unknown"
        try:
            return value.value.decode("ascii")
        finally:
            ctypes.CDLL(None).free(value)
    except (OSError, AttributeError, UnicodeError):
        return "unknown"


def seat():
    active = read("loginctl", "show-seat", "seat0", "-p", "ActiveSession", "--value")
    if not active or not active.isalnum():
        return None, {}
    props = read("loginctl", "show-session", active, "-p", "User", "-p", "Desktop",
                 "-p", "Active", "-p", "Remote", "-p", "Seat", "-p", "LockedHint",
                 "-p", "Type")
    return active, dict(line.split("=", 1) for line in (props or "").splitlines() if "=" in line)


def processes():
    matches = {}
    for directory in Path("/proc").iterdir():
        if not directory.name.isdecimal():
            continue
        try:
            if directory.stat().st_uid != os.getuid():
                continue
            name = (directory / "exe").readlink().name
        except OSError:
            continue
        if name in {"wdeck-session", "wdeck-home", "wdeck-shell", "Xwayland", "gamescope",
                    "polkit-kde-authentication-agent-1", "polkit-gnome-authentication-agent-1",
                    "lxqt-policykit-agent", "mate-polkit", "polkit-mate-authentication-agent-1"}:
            matches.setdefault(name, []).append(directory)
    return matches


def core_info(cores, active):
    if len(cores) != 1:
        return {"instances": len(cores)}
    core = cores[0]
    try:
        start = (core / "stat").read_bytes().rsplit(b")", 1)[1].split()[19]
        scope = (core / "cgroup").read_text().strip().split("/")
        session = login_session(int(core.name))
        if (core / "stat").read_bytes().rsplit(b")", 1)[1].split()[19] != start:
            return {"changed": True}
    except (OSError, IndexError):
        return {"changed": True}
    return {"instances": 1, "core_scope": f"wdeck-core-{core.name}.scope" in scope,
            "user_manager": f"user@{os.getuid()}.service" in scope,
            "pid_session": "unknown" if session == "unknown" else
                           "none" if session is None else
                           "active" if active == session else "other"}


def main():
    if os.getuid() == 0 or os.getuid() != os.geteuid():
        raise SystemExit("Run as the ordinary user of the graphical session.")
    active, properties = seat()
    running = processes()
    known_agents = sum(len(v) for k, v in running.items() if "polkit" in k or "policykit" in k)
    authority = read("busctl", "--system", "--auto-start=no", "get-property",
                     "org.freedesktop.PolicyKit1", "/org/freedesktop/PolicyKit1/Authority",
                     "org.freedesktop.PolicyKit1.Authority", "BackendVersion")
    bindings = read("/usr/bin/python3", "-IB", "-c",
                    "import gi; gi.require_version('Polkit', '1.0'); "
                    "gi.require_version('PolkitAgent', '1.0'); "
                    "from gi.repository import Polkit, PolkitAgent; "
                    "print(int(bool(PolkitAgent.Listener and PolkitAgent.Session)))")
    print(json.dumps({
        "seat_read": bool(properties),
        "same_local_active_unlocked": bool(properties) and all(properties.get(k) == v for k, v in {
            "Seat": "seat0", "Active": "yes", "User": str(os.getuid()),
            "Remote": "no", "LockedHint": "no"}.items()),
        "gamescope_login": properties.get("Desktop") == "gamescope",
        "wayland_login": properties.get("Type") == "wayland",
        "core": core_info(running.get("wdeck-session", []), active),
        "gamescope": len(running.get("gamescope", [])),
        "xwayland": len(running.get("Xwayland", [])),
        "home_and_shell": bool(running.get("wdeck-home") and running.get("wdeck-shell")),
        "known_agent_processes": known_agents,
        "authority_version": authority if authority and len(authority) < 64 else None,
        "agent_library": library("libpolkit-agent-1.so.0"),
        "gobject_library": library("libpolkit-gobject-1.so.0"),
        "python_agent_api": bindings == "1",
    }, sort_keys=True))


if __name__ == "__main__":
    main()
