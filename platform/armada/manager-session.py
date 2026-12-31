#!/usr/bin/python3
"""Pause Armada's user manager once per login, with independent recovery."""
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import select
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time

UNIT = "steamos-manager.service"
BUS = "com.steampowered.SteamOSManager1"
ONESHOTS = ("armada-steam-default-session.service", "steamos-manager-session-cleanup.service")
INTERFACE = BUS + ".PerformanceProfile1"
PROPERTIES = ("Id LoadState ActiveState SubState UnitFileState FragmentPath DropInPaths Type "
              "BusName ExecStart MainPID ControlGroup Job InvocationID CanStart CanStop InactiveEnterTimestampMonotonic").split()
CONFIG = "Id LoadState UnitFileState FragmentPath Type BusName CanStart CanStop".split()


class Pending(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise Pending(reason)


def run(*args, timeout=5):
    return subprocess.run(args, check=True, text=True, capture_output=True, timeout=timeout,
                          env={"PATH": "/usr/bin:/bin", "LC_ALL": "C",
                               "XDG_RUNTIME_DIR": os.environ["XDG_RUNTIME_DIR"]}).stdout.strip()


def ctl(*args, timeout=5):
    return run("/usr/bin/systemctl", "--user", "--no-ask-password", *args, timeout=timeout)


def fields(unit, names=PROPERTIES):
    pairs = [line.split("=", 1) for line in ctl("show", unit, *["--property=" + n for n in names]).splitlines()]
    require(all(len(pair) == 2 for pair in pairs) and len(pairs) == len(names), "incomplete unit properties")
    result = dict(pairs)
    require(set(result) == set(names), "duplicate or missing unit properties")
    return result


def start_time(pid):
    require(Path(f"/proc/{pid}").stat().st_uid == os.getuid(), "process belongs to another user")
    values = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    require(values[0] != "Z", "process has exited")
    return int(values[19])


def live(owner):
    try:
        return start_time(owner[0]) == owner[1]
    except (OSError, Pending):
        return False


def bus_call(*args, system=False):
    return run("/usr/bin/busctl", "--system" if system else "--user", "--timeout=3", *args)


def manager_owner():
    name = json.loads(bus_call("call", "org.freedesktop.DBus", "/org/freedesktop/DBus",
                              "org.freedesktop.DBus", "GetNameOwner", "s", BUS)[2:])
    require(re.fullmatch(r":[0-9]+\.[0-9]+", name), "invalid manager owner")
    pid = bus_call("call", "org.freedesktop.DBus", "/org/freedesktop/DBus",
                   "org.freedesktop.DBus", "GetConnectionUnixProcessID", "s", name)
    require(re.fullmatch(r"u [1-9][0-9]*", pid), "invalid manager PID")
    return name, int(pid[2:])


def native_profiles():
    args = ("call", "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "GetNameOwner", "s", "org.armada.Power")
    owner = bus_call(*args, system=True)
    require(owner.startswith('s ":'), "native power endpoint is unavailable")
    name = json.loads(owner[2:])
    available = bus_call("get-property", name, "/org/armada/Power", INTERFACE,
                         "AvailablePerformanceProfiles", system=True)
    current = bus_call("get-property", name, "/org/armada/Power", INTERFACE, "PerformanceProfile", system=True)
    require(available.startswith('as 3 ') and set(re.findall(r'"([A-Za-z]+)"', available)) ==
            {"Eco", "Balanced", "Performance"} and current in ('s "Eco"', 's "Balanced"', 's "Performance"'),
            "native profiles are unavailable")
    require(owner == bus_call(*args, system=True), "native power owner changed")


def trusted(path, uid):
    require(path.is_absolute(), "unexpected manager unit path")
    while True:
        info = path.lstat()
        require(not stat.S_ISLNK(info.st_mode) and info.st_uid in {0, uid} and not info.st_mode & 0o022,
                "manager configuration path is not trusted")
        if path == path.parent:
            break
        path = path.parent


def configuration(value):
    require(value["Id"] == UNIT and value["LoadState"] == "loaded" and
            value["UnitFileState"] == "enabled" and value["Type"] == "notify-reload" and
            value["BusName"] == BUS and value["CanStart"] == value["CanStop"] == "yes" and
            value["FragmentPath"] == "/usr/lib/systemd/user/" + UNIT and
            value["ExecStart"].count("path=") == 1 and
            "path=/usr/lib/steamos-manager ;" in value["ExecStart"] and
            "argv[]=/usr/lib/steamos-manager ;" in value["ExecStart"], "manager configuration is not supported")
    trusted(Path(value["FragmentPath"]), 0)
    hashes = []
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    allowed = {Path("/usr/lib/systemd/user/service.d/10-timeout-abort.conf"): 0,
               runtime / "systemd/user.control/steamos-manager.service.d/50-CPUWeight.conf": os.getuid(),
               runtime / "systemd/user.control/steamos-manager.service.d/50-IOWeight.conf": os.getuid()}
    for text in value["DropInPaths"].split():
        path = Path(text)
        require(path in allowed, "unrecognized manager override")
        trusted(path, allowed[path])
        data = path.read_bytes()
        require(len(data) <= 4096, "manager override is too large")
        if allowed[path] != 0:
            key = "CPUWeight" if path.name == "50-CPUWeight.conf" else "IOWeight"
            lines = [line.strip() for line in data.decode().splitlines() if line.strip() and not line.lstrip().startswith("#")]
            require(len(lines) == 2 and lines[0] == "[Service]" and re.fullmatch(key + r"=[0-9]{1,5}", lines[1]),
                    "unexpected manager resource override")
        if allowed[path] == 0:
            hashes.append(hashlib.sha256(data).hexdigest())
    return hashlib.sha256(json.dumps([*[value[name] for name in CONFIG],
                                     value["ExecStart"].split(" ; start_time=", 1)[0], *hashes]).encode()).hexdigest()


def no_job(value):
    return value in {"", "0"}


def active(value):
    require(value["ActiveState"] == "active" and value["SubState"] == "running" and no_job(value["Job"]),
            "manager is not stably active")
    name, pid = manager_owner()
    require(str(pid) == value["MainPID"] and value["ControlGroup"] ==
            f"/user.slice/user-{os.getuid()}.slice/user@{os.getuid()}.service/app.slice/{UNIT}",
            "manager process is not owned by its user unit")
    started = start_time(pid)
    require(Path(f"/proc/{pid}/exe").resolve() == Path("/usr/lib/steamos-manager") and
            Path(f"/proc/{pid}/cgroup").read_text().strip() == "0::" + value["ControlGroup"],
            "manager executable or cgroup changed")
    return name, pid, started, value["InvocationID"]


def candidate():
    for unit in ONESHOTS:
        value = fields(unit, ("LoadState", "ActiveState", "SubState", "Result", "ExecMainStatus",
                              "ExecMainStartTimestampMonotonic", "Job"))
        require(value["LoadState"] == "loaded" and value["ActiveState"] in {"active", "inactive"} and
                value["SubState"] in {"exited", "dead"} and value["Result"] == "success" and
                value["ExecMainStatus"] == "0" and int(value["ExecMainStartTimestampMonotonic"]) > 0 and
                no_job(value["Job"]), "login cleanup is incomplete")
    journal = Path(os.environ["XDG_RUNTIME_DIR"]) / "wdeck/performance.json"
    require(not journal.exists() and not journal.is_symlink(), "performance recovery is pending")
    native_profiles()
    value = fields(UNIT)
    proof = configuration(value)
    identity = active(value)
    require(fields(UNIT) == value and active(value) == identity, "manager changed before pause")
    return value, proof, identity


def directory():
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    require(runtime.is_absolute() and runtime.resolve() == runtime, "invalid runtime directory")
    for path in (runtime, runtime / "wdeck", runtime / "wdeck/manager-session"):
        if path != runtime:
            path.mkdir(mode=0o700, exist_ok=True)
        info = path.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077,
                "manager recovery directory is not private")
    return runtime / "wdeck/manager-session"


@contextmanager
def locked(root):
    fd = os.open(root / "lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1 and
                not info.st_mode & 0o077, "invalid manager recovery lock")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def read_record(root, name="lease"):
    try:
        fd = os.open(root / name, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return None
    with os.fdopen(fd) as source:
        info = os.fstat(source.fileno())
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1 and
                not info.st_mode & 0o077 and info.st_size <= 4096, "invalid manager recovery record")
        value = json.load(source)
    require(set(value) == {"owner", "configuration", "invocation", "inactive"} and
            isinstance(value["owner"], list) and len(value["owner"]) == 2 and
            all(type(part) is int and part > 0 for part in value["owner"]) and
            re.fullmatch(r"[0-9a-f]{64}", value["configuration"]) and
            isinstance(value["invocation"], str) and isinstance(value["inactive"], str), "invalid manager recovery record")
    return value


def save(root, value, name="lease"):
    with tempfile.NamedTemporaryFile(mode="w", dir=root, prefix="lease.", delete=False) as output:
        temporary = Path(output.name)
        json.dump(value, output)
        output.flush()
        os.fsync(output.fileno())
    temporary.replace(root / name)


def restore(root, owner):
    saved = read_record(root)
    if saved is None:
        return
    require(saved["owner"] == list(owner), "another supervisor owns manager recovery")
    value = fields(UNIT)
    until = time.monotonic() + 50
    while not no_job(value["Job"]):
        require(time.monotonic() < until, "manager job is still pending")
        time.sleep(0.5)
        value = fields(UNIT)
    try:
        proof = configuration(value)
    except Pending:
        # An explicit configuration/enablement change supersedes our old request.
        print("wDeck manager: configuration changed; leaving the user's service choice", file=sys.stderr)
    else:
        if proof != saved["configuration"] or (value["InvocationID"] and value["InvocationID"] != saved["invocation"] and
                                                value["ActiveState"] == "inactive"):
            print("wDeck manager: another invocation superseded the pause", file=sys.stderr)
        elif value["ActiveState"] in {"inactive", "failed"}:
            if (value["ActiveState"] == "inactive" and saved["inactive"] not in
                    {"", "0", value["InactiveEnterTimestampMonotonic"]} and value["InactiveEnterTimestampMonotonic"] != "0"):
                print("wDeck manager: later service stop superseded the pause", file=sys.stderr)
            else:
                ctl("start", UNIT, timeout=50)
                value = fields(UNIT)
                identity = active(value)
                require(fields(UNIT) == value and active(value) == identity, "manager recovery changed")
        else:
            identity = active(value)  # D-Bus/Steam reactivation is retained without restart.
            require(fields(UNIT) == value and active(value) == identity, "manager reactivation changed")
    (root / "lease").unlink()


def notify():
    address = os.environ.get("NOTIFY_SOCKET")
    require(address, "independent service notification channel is missing")
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as channel:
        channel.connect("\0" + address[1:] if address.startswith("@") else address)
        channel.sendall(b"READY=1")


@contextmanager
def owner_event(owner):
    require(live(owner), "supervisor identity changed")
    fd = os.pidfd_open(owner[0])
    try:
        require(live(owner) and not select.select([fd], [], [], 0)[0], "supervisor exited")
        require(Path("/proc/self/cgroup").read_text() != Path(f"/proc/{owner[0]}/cgroup").read_text(),
                "recovery service shares the supervisor group")
        yield fd
    finally:
        os.close(fd)


def watch(root, owner):
    for kind in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGUSR1):
        signal.signal(kind, lambda *_: None)
    with locked(root):
        saved = read_record(root)
        if saved is not None:
            require(saved["owner"] == list(owner), "another manager recovery is pending")
            notify()
            restore(root, owner)
            return
        attempted = read_record(root, "attempt")
        if attempted is not None:
            if attempted["owner"] == list(owner):
                notify()
                return  # Successful recovery followed by a worker fault cannot pause twice.
            require(not live(attempted["owner"]), "another login already paused the manager")
        with owner_event(owner) as pidfd:
            read_fd, write_fd = os.pipe2(os.O_NONBLOCK | os.O_CLOEXEC)
            old = signal.set_wakeup_fd(write_fd)
            try:
                try:
                    value, proof, identity = candidate()
                except (Pending, OSError, ValueError, subprocess.SubprocessError) as error:
                    print(f"wDeck manager pause skipped: {error}", file=sys.stderr)
                    notify()
                    return
                require(not select.select([pidfd, read_fd], [], [], 0)[0] and
                        fields(UNIT) == value and active(value) == identity, "manager or supervisor changed before stop")
                record = {"owner": list(owner), "configuration": proof,
                          "invocation": value["InvocationID"], "inactive": ""}
                save(root, record)
                save(root, record, "attempt")
                try:
                    # The durable intent and pidfd exist before the single stop request.
                    ctl("stop", UNIT, timeout=50)
                    stopped = fields(UNIT)
                    if stopped["ActiveState"] == "inactive" and no_job(stopped["Job"]):
                        saved = read_record(root)
                        saved["inactive"] = stopped["InactiveEnterTimestampMonotonic"]
                        save(root, saved)
                    notify()
                    select.select([pidfd, read_fd], [], [])
                finally:
                    restore(root, owner)
            finally:
                signal.set_wakeup_fd(old)
                os.close(read_fd)
                os.close(write_fd)


def unit(owner):
    return "wdeck-manager-" + "-".join(map(str, owner)) + ".service"


def launch(owner, *, recovering=False):
    name = unit(owner).replace(".service", "-recovery.service") if recovering else unit(owner)
    extra = ("--no-block",) if recovering else ()
    run("/usr/bin/systemd-run", "--user", "--quiet", "--collect", *extra, "--unit=" + name,
        "--property=Type=notify", "--property=NotifyAccess=main", "--property=Slice=background.slice",
        "--property=UMask=0077", "--property=Restart=on-failure", "--property=RestartSec=5s",
        "--property=StartLimitBurst=3", "--property=StartLimitIntervalSec=300",
        "--property=TimeoutStartSec=65s", "--property=TimeoutStopSec=55s", "--property=KillMode=mixed",
        "--setenv=XDG_RUNTIME_DIR=" + os.environ["XDG_RUNTIME_DIR"],
        "--", "/usr/bin/python3", "-I", "-B", str(Path(__file__).resolve()), "recover" if recovering else "watch", *map(str, owner), timeout=5 if recovering else 70)
    return name


def release(root, owner):
    saved = read_record(root)
    if saved is None:
        return
    require(saved["owner"] == list(owner) or not live(saved["owner"]), "another live supervisor owns manager recovery")
    # A request never starts an acquisition again. If the old guard has exhausted
    # its retries, an explicit return/new login gets a separate recovery-only unit.
    name = unit(saved["owner"])
    worker = fields(name, ("MainPID", "ActiveState"))
    recovering = False
    if worker["MainPID"] == "0" and worker["ActiveState"] in {"inactive", "failed"}:
        recovering = True
        name = launch(tuple(saved["owner"]), recovering=True)
        until = time.monotonic() + 2
        while True:
            if read_record(root) is None:
                return
            worker = fields(name, ("MainPID", "ActiveState"))
            if worker["MainPID"] != "0" or time.monotonic() >= until:
                break
            time.sleep(0.05)
    require(worker["MainPID"].isdigit() and int(worker["MainPID"]) > 0, "manager recovery worker is unavailable")
    pid = int(worker["MainPID"])
    try:
        started = start_time(pid)
        with os.fdopen(os.pidfd_open(pid), "rb") as event:
            require(start_time(pid) == started, "manager recovery worker changed")
            if not recovering:
                ctl("kill", "--kill-whom=main", "--signal=SIGUSR1", name)
            require(select.select([event], [], [], 12)[0], "manager recovery is still running")
    except (OSError, Pending, subprocess.CalledProcessError):
        if read_record(root) is not None:
            raise
    require(read_record(root) is None, "manager recovery remains pending")


def main(args):
    os.umask(0o077)
    require(len(args) == 3 and args[0] in {"acquire", "release", "watch", "recover"} and
            all(re.fullmatch(r"[1-9][0-9]{0,18}", part) for part in args[1:]), "invalid manager operation")
    owner = tuple(map(int, args[1:]))
    root = directory()
    if args[0] == "recover":
        for kind in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGUSR1):
            signal.signal(kind, lambda *_: None)
        with locked(root):
            restore(root, owner)
            notify()
    elif args[0] == "watch":
        try:
            watch(root, owner)
        except (Pending, OSError, ValueError, subprocess.SubprocessError):
            if read_record(root) is not None:
                raise
            notify()
            print("wDeck manager pause skipped before stop intent", file=sys.stderr)
    elif args[0] == "release":
        release(root, owner)
    else:
        require(os.environ.get("WDECK_PLATFORM") == "armada-aarch64" and
                os.environ.get("WDECK_MANAGED") == "1" and os.environ.get("WDECK_TRIAL") != "1" and
                os.environ.get("WDECK_RUN_DIR"), "not a formal Armada login")
        import runpy
        runpy.run_path(str(Path(__file__).with_name("handheld.py")))["detect"]()
        release(root, owner)
        require(live(owner), "supervisor has exited")
        launch(owner)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (Pending, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"wDeck manager coordination: {error}", file=sys.stderr)
        sys.exit(1)
