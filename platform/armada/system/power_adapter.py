"""Fixed power group. Only System1 calls this module, never a user-provided script."""
from configparser import ConfigParser
from contextlib import contextmanager
from functools import lru_cache
import hashlib
import os
from pathlib import Path
import re
import runpy
import socket
import struct
from types import SimpleNamespace

from armada_adapter import guard as update_guard
from material import check, private_directory, read_file

HERE = Path(__file__).parent
DATA = Path("/var/usrlocal/libexec/wdeck-armada-power")
HELPER = DATA.parent / "wdeck-power-session"
DROP = Path("/etc/systemd/system/armada-powerd.service.d/50-wdeck-fan.conf")
DAEMON = Path("/usr/libexec/armada/armada-powerd")
FACTORY_DIGEST = "aaabfa35b90ac325838c59118e41fb43294f197201cec1477d1429e589e30129"
DROP_TEMPLATE = "2f987d452399f7ab7c7005454e41107fed0bdbfecfe7c7bb28c326a4b125fd6b"
PWM = Path("/sys/devices/platform/pwm-fan/hwmon")
THERMAL = Path("/sys/class/thermal")
KEY = "system/power/"
PROTOCOL = b"# wDeck System1 power lease"
# Publish the pinned launcher and internal-only lease before their dependencies.
# Rollback to an unpinned legacy group publishes in the opposite order.
targets = {KEY + "fan-service": (DATA / "fan-service", 0o644), KEY + "lease": (HELPER, 0o755)}
targets.update({KEY + name: (DATA / name, 0o644) for name in (
    "profiles.py", "handheld.py", "cpu.py", "fan_policy.py", "fan_hardware.py", "fan_adapter.py")})
targets[KEY + DROP.name] = DROP, 0o644


@lru_cache(maxsize=1)
def _lease():
    # Also needed before first install and during recovery of a mixed tree.
    # Never import modules from the tree currently being replaced.
    return SimpleNamespace(**runpy.run_path(str(HERE / "power-lease")))


def digest(data):
    return hashlib.sha256(data).hexdigest()


def managed(files):
    return PROTOCOL in files.get(KEY + "lease", b"").splitlines()


def validate(files):
    check(files.keys() == targets.keys(), "incomplete power group")
    launcher = files[KEY + "fan-service"]
    pin = digest(launcher).encode("ascii")
    drop = files[KEY + DROP.name]
    check(drop.count(pin) == 1 and digest(drop.replace(pin, b"@SHA256@")) == DROP_TEMPLATE,
          "unrecognized fan unit")
    check(f'DIGEST = "{FACTORY_DIGEST}"'.encode() in launcher.splitlines()
          and files[KEY + "lease"].startswith(b"#!/usr/bin/python3 -IBS\n"), "unsupported")
    if managed(files):
        keys = sorted(files.keys() - {KEY + "fan-service", KEY + DROP.name})
        group = digest(b"".join(hashlib.sha256(files[key]).digest() for key in keys))
        check(f'GROUP = "{group}"'.encode() in launcher.splitlines(), "incomplete fan installation")
    for key, data in files.items():
        if key != KEY + DROP.name:
            compile(data, key, "exec", dont_inherit=True)


def _process(uid, pid, executable):
    proc = Path("/proc") / str(pid)
    fields = (proc / "stat").read_bytes().rsplit(b") ", 1)[1].split()
    check(proc.stat().st_uid == uid and fields[0] not in (b"X", b"Z")
          and os.path.samefile(proc / "exe", executable), "process changed")
    group = (proc / "cgroup").read_text().strip()
    check(re.fullmatch(rf"0::/user\.slice/user-{uid}\.slice/user@{uid}\.service/"
                       r"(?:[^/\n]+\.slice/)*gamescope-session-plus@steam\.service", group),
          "wrong session service")
    return int(fields[1]), group


def _caller(uid, caller, owner):
    # supervise invokes busctl with exec in a command substitution. In the
    # normal path its sibling is the long-lived, direct parent of each core.
    parent, group = _process(uid, caller, "/usr/bin/busctl")
    check(_process(uid, parent, "/usr/bin/bash")[1] == group, "supervisor changed")
    if owner != parent:
        check(_process(uid, owner, "/usr/bin/python3") == (parent, group), "wrong owner")


def request(action, uid, caller_pid, owner_pid, start):
    check(action in ("acquire", "release"))
    lease = _lease()
    owner = lease.owner_from_args(str(uid), str(owner_pid), str(start))
    with lease.owner_event(owner) as event:
        _caller(uid, caller_pid, owner_pid)
        lease.prepare_state()
        if action == "release":
            # Never depend on an active login, update availability or working
            # sensors to return an existing lease. ExecStopPost is independent.
            lease.release(owner)
            return 1
        try:
            with update_guard():
                _caller(uid, caller_pid, owner_pid)
                check(not event.poll(0), "owner changed")
                lease.acquire(owner)
        except Exception:
            # A non-zero exit may follow an accepted systemd job. A prior
            # unconfirmed restoration must not be mistaken for a clean denial.
            with lease.request_lock():
                _idle(lease)
            return 2
    return 1


def _idle(lease):
    lease.require_host_mounts()
    check(not lease.service_busy() and not lease.overlay_mounts() and
          not any(os.path.lexists(lease.STATE / name) for name in
                  ("lease", "lease.new", "profiles.conf", "fan-active")), "power recovery pending")


@contextmanager
def guard():
    lease = _lease()
    with update_guard():
        lease.prepare_state()
        # Same inode as the installed legacy lease, including during rollback.
        with lease.request_lock():
            _idle(lease)
            yield


def before_publish(before=None):
    # A timed-out systemctl client can leave a live job. In particular do not
    # restore files under a daemon which is still starting or stopping.
    lease = _lease()
    _idle(lease)
    state = lease.properties(lease.run(lease.SYSTEMCTL, "show", "--all", lease.DAEMON,
                                       "-pJob", "-pControlPID", "-pMainPID", "-pActiveState", "-pSubState"))
    running = state["ActiveState"] == "active" and state["SubState"] == "running"
    stopped = (state["ActiveState"], state["SubState"]) in {("inactive", "dead"), ("failed", "failed")}
    check(state["Job"] in ("", "0") and state["ControlPID"] == "0"
          and ((running and int(state["MainPID"]) > 0) or (stopped and state["MainPID"] == "0")),
          "power service transition pending")
    if before is not None:
        _confirm_repair(before)
    return int(state["MainPID"])


def _desktop(lease):
    login = "/usr/bin/loginctl"
    seat = lease.run(login, "show-seat", "seat0", "-p", "ActiveSession", "--value", timeout=1).strip()
    check(re.fullmatch(r"[A-Za-z0-9_-]{1,64}", seat), "no active seat")
    props = lease.properties(lease.run(login, "show-session", seat, "-p", "Desktop",
                                      "-p", "Type", "-p", "Active", "-p", "Remote", "-p", "Seat",
                                      timeout=1))
    check(props["Type"] == "wayland" and props["Active"] == "yes" and props["Seat"] == "seat0"
          and props["Remote"] == "no" and props["Desktop"].lower() in
          {"kde", "plasma", "plasma-mobile", "armada-plasma", "armada-plasma-mobile"},
          "complete power migration from the desktop")


def can_apply():
    try:
        _desktop(_lease())
        return True
    except Exception:
        return False


def _config(lease):
    private_directory(DAEMON.parent)
    lease.regular_file(DAEMON)
    check(digest(DAEMON.read_bytes()) == FACTORY_DIGEST, "unsupported power daemon")
    cfg = ConfigParser(interpolation=None)
    hashes = []
    for path in (lease.FACTORY, lease.OVERRIDE):
        private_directory(path.parent)
        check(lease.regular_file(path).st_size <= lease.CONFIG_LIMIT, "unexpected power settings")
        data = path.read_bytes()
        cfg.read_string(data.decode("utf-8"))
        hashes.append(digest(data))
    check(cfg.getint("fan", "max_pwm") == 255 and cfg.getint("fan", "pwm_quantum") == 8
          and cfg.getint("suspend", "fan_low_pwm") == 51
          and cfg.getint("suspend", "fan_safe_pwm") == 128
          and cfg.getint("suspend", "fan_safe_above") == 55, "unverified fan protection")
    return hashes


def _feedback():
    hwmon, = PWM.glob("hwmon[0-9]*")
    check(hwmon.resolve(strict=True) == hwmon and (hwmon / "name").read_text().strip() == "pwmfan"
          and (hwmon / "pwm1_enable").read_text().strip() == "3", "unverified fan")
    pwm = int((hwmon / "pwm1").read_text())
    check(0 < pwm <= 255, "automatic fan output unconfirmed")
    rpm = hwmon / "fan1_input"
    if os.path.lexists(rpm):
        check(int(rpm.read_text()) > 0, "fan rotation unconfirmed")
    kinds = []
    for zone in THERMAL.glob("thermal_zone[0-9]*"):
        kind = (zone / "type").read_text().strip().lower()
        check(kind and not any((link / "type").read_text().strip() == "pwm-fan"
                               for link in zone.iterdir() if re.fullmatch(r"cdev[0-9]+", link.name)),
              "thermal binding changed")
        if kind.startswith(("cpu", "gpu", "video", "mem")):
            check(1000 <= int((zone / "temp").read_text()) <= 150000, "invalid thermal reading")
            kinds.append(kind)
    check(len(kinds) >= 3 and all(any(k.startswith(group) for k in kinds)
                                  for group in ("cpu", "gpu")), "partial thermal coverage")
    return os.path.lexists(rpm)


def _fan(pid, enabled, managed):
    lease = _lease()
    if not enabled:
        check(not os.path.lexists(lease.FUSE), "fan fallback latched")
        return
    lease.active_fan(pid)
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as connection:
        connection.settimeout(1)
        connection.connect(f"\0wdeck-armada-fan-v1-{pid}")
        peer, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        check(peer == pid and uid == 0, "wrong power daemon")
        if managed:
            connection.sendall(b"V1")
            check(connection.recv(8) == b"V1", "fan protocol unavailable")


def _unit(lease, enabled):
    names = ("ActiveState SubState User MainPID Job FragmentPath DropInPaths NeedDaemonReload "
             "WatchdogUSec Restart ExecStart ExecStopPost").split()
    fields = lease.properties(lease.run(lease.SYSTEMCTL, "show", "--all", lease.DAEMON,
                                        *["-p" + name for name in names]))
    check(fields["FragmentPath"] == "/usr/lib/systemd/system/" + lease.DAEMON
          and fields["User"] in ("", "root") and fields["ActiveState"] == "active"
          and fields["SubState"] == "running" and fields["Job"] in ("", "0")
          and fields["NeedDaemonReload"] == "no" and fields["WatchdogUSec"] == "15s"
          and fields["Restart"] in ("always", "on-failure"), "unexpected power service")
    drops = set(fields["DropInPaths"].split())
    drops.discard("/usr/lib/systemd/system/service.d/10-timeout-abort.conf")
    check(drops == ({str(DROP)} if enabled else set()), "unrecognized power override")
    command = "/usr/bin/python3 -IB -c " if enabled else str(DAEMON) + " ;"
    check(fields["ExecStart"].count("argv[]=") == 1 and "argv[]=" + command in fields["ExecStart"]
          and fields["ExecStopPost"].count("argv[]=") == 1
          and f"argv[]={DAEMON} --fan-safe ;" in fields["ExecStopPost"], "unverified power commands")
    pid = lease.daemon_pid()
    check(str(pid) == fields["MainPID"], "power process changed")
    _daemon_identity(pid)
    bus = lease.run("/usr/bin/busctl", "--system", "call", "org.freedesktop.DBus",
                    "/org/freedesktop/DBus", "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID", "s", "org.armada.Power")
    check(bus.strip() == f"u {pid}", "power bus owner changed")
    return pid


def _daemon_identity(pid):
    proc = Path("/proc") / str(pid)
    check(proc.stat().st_uid == 0 and os.path.samefile(proc / "exe", "/usr/bin/python3"),
          "unverified daemon process")


def _health(enabled, *, repair=False):
    lease = _lease()
    _idle(lease)
    config = _config(lease)
    pid = _unit(lease, enabled)
    # A missing lease executable must not downgrade a managed fan probe to
    # the compatibility handshake used only for verified legacy installations.
    managed = enabled and (repair or PROTOCOL in (read_file(HELPER, 0o755) or b"").splitlines())
    _fan(pid, enabled, managed)
    status = lease.status()
    check(status["fan_mode"] == "managed" and status["suspended"].lower() == "false",
          "automatic fan mode unconfirmed")
    rpm = _feedback()
    check(pid == lease.daemon_pid() and config == _config(lease), "power environment changed")
    return dict(enabled=enabled, managed=managed, config=config, status=status, rpm=rpm, pid=pid)


def snapshot(*, repair=False):
    # No publication between the release and reacquire of two cores.
    _desktop(_lease())
    enabled = os.path.lexists(DROP)
    if repair and enabled:
        # Restoring a missing dependency does not change the active group.
        # Never restart a healthy daemon into an incomplete tree on rollback.
        return dict(live_repair=_health(True, repair=True))
    return _health(enabled)


def _confirm_repair(before):
    if "live_repair" not in before:
        return False
    check(_health(True, repair=True) == before["live_repair"], "power service changed during repair")
    return True


def _reload(before, enabled, restoring):
    lease = _lease()
    previous_pid = before_publish()
    check(before["config"] == _config(lease), "power settings changed")
    lease.run(lease.SYSTEMCTL, "daemon-reload", timeout=15)
    lease.run(lease.SYSTEMCTL, "restart", lease.DAEMON, timeout=25)
    after = _health(enabled)
    check(after["pid"] != previous_pid and after["config"] == before["config"]
          and after["status"] == before["status"]
          and after["rpm"] == before["rpm"] and (not restoring or after["managed"] == before["managed"]),
          "power restoration unconfirmed")


def activate(before, enabled):
    if not _confirm_repair(before):
        _reload(before, enabled, False)


def restore(before):
    if not _confirm_repair(before):
        _reload(before, before["enabled"], True)
