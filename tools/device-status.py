#!/usr/bin/env python3
"""Check a running wDeck installation over SSH without changing device settings."""

import argparse
from contextlib import closing
import ipaddress
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import subprocess
import sys
import time


TAG = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}")
HOST = re.compile(r"(?:[A-Za-z0-9_][A-Za-z0-9_.-]*@)?([A-Za-z0-9:][A-Za-z0-9_.:-]{0,252})")
ERRORS = {
    "session": "无法确认当前正式会话",
    "release": "运行程序与当前安装不符",
    "heartbeat": "同一进程的心跳未递增或已失效",
    "library": "无法确认进程打开了正式库",
    "changed": "检查期间会话、版本或正式库已更换",
    "probe": "设备只读检查失败",
    "ssh": "SSH 验证或远程命令失败",
    "timeout": "SSH 检查超时",
    "response": "设备返回了无效的检查结果",
    "expected": "运行版本与预期不符",
    "previous": "找不到指定版本的安装入口",
}
FIELDS = {
    "release": str,
    "pid": int,
    "start_ticks": int,
    "heartbeat_before": int,
    "heartbeat_after": int,
    "formal_library": bool,
    "schema": int,
    "games": int,
    "import_drafts": int,
    "debug_dark_on_usb": bool,
    "usb_online": bool,
    "main_actual_brightness": int,
    "main_max_brightness": int,
    "previous_present": bool,
}
REQUIRED = {"release", "pid", "start_ticks", "heartbeat_before", "heartbeat_after", "formal_library"}


class Refused(Exception):
    pass


def require(condition, code):
    if not condition:
        raise Refused(code)


def process_stat(proc, uid):
    require(proc.stat().st_uid == uid, "session")
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    require(fields[0] not in ("Z", "X", "x"), "session")
    return int(fields[19])


def process_env(proc):
    keys = {b"HOME", b"XDG_DATA_HOME", b"XDG_RUNTIME_DIR", b"WDECK_MANAGED",
            b"WDECK_TRIAL", b"WDECK_HEARTBEAT", b"WDECK_RELEASE_DIR"}
    with (proc / "environ").open("rb") as stream:
        data = stream.read(256 * 1024 + 1)
    require(len(data) <= 256 * 1024, "session")
    return {key.decode(): os.fsdecode(value) for item in data.split(b"\0")
            for key, _, value in [item.partition(b"=")] if key in keys}


def find_session(proc_root, uid):
    # The supervisor also runs short-lived checks with the same executable
    # and environment. Only the main process owns the live heartbeat.
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{uid}")
    require(runtime.is_absolute(), "session")
    heartbeat = runtime / "wdeck/heartbeat"
    pid, _ = beat(heartbeat, uid)
    proc = proc_root / str(pid)
    start = process_stat(proc, uid)
    env = process_env(proc)
    require(env.get("WDECK_MANAGED") == "1" and env.get("WDECK_TRIAL") != "1"
            and env.get("WDECK_HEARTBEAT") == str(heartbeat), "session")
    return proc, start, env


def executable(release, uid):
    entry = release / "bin/wdeck-session"
    info = entry.lstat()
    require(entry.resolve(strict=True) == entry and stat.S_ISREG(info.st_mode)
            and info.st_uid == uid and info.st_mode & 0o111, "release")
    return entry, info


def installed(proc, env, base, uid):
    try:
        current = base / "current"
        release = current.resolve(strict=True)
        require(current.is_symlink() and release.parent == base / "releases"
                and TAG.fullmatch(release.name) and env.get("WDECK_RELEASE_DIR") == str(release), "release")
        entry, info = executable(release, uid)
        image = proc / "exe"
        require(Path(os.readlink(image)) == entry and os.path.samestat(info, image.stat()), "release")
        return release.name, (info.st_dev, info.st_ino)
    except OSError:
        raise Refused("release") from None


def formal_library(proc, home, env, uid):
    try:
        base = Path(env.get("XDG_DATA_HOME", ""))
        data = ((base if base.is_absolute() else home / ".local/share") / "wdeck").resolve(strict=True)
        path = data / "library.sqlite"
        info = path.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_uid == uid and info.st_nlink == 1, "library")
        for fd in (proc / "fd").iterdir():
            try:
                if os.path.samestat(info, fd.stat()):
                    return path, (info.st_dev, info.st_ino)
            except OSError:
                continue
    except OSError:
        pass
    raise Refused("library")


def beat(path, uid):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            require(stat.S_ISREG(info.st_mode) and info.st_uid == uid and not info.st_mode & 0o022
                    and 0 < info.st_size <= 64 and -1 <= time.time() - info.st_mtime < 65, "heartbeat")
            raw = stream.read(65)
        match = re.fullmatch(rb"([0-9]+) ([0-9]+)\n", raw)
        require(match and int(match[1]) > 0 and int(match[2]) > 0, "heartbeat")
        return int(match[1]), int(match[2])
    except OSError:
        raise Refused("heartbeat") from None


def read_library(path):
    data = dict(schema=None, games=None, import_drafts=None, debug_dark_on_usb=None)
    try:
        with path.open("rb") as stream:
            wal = stream.read(20)[18:] == b"\x02\x02"
        # A read-only SQLite connection may create missing WAL sidecars.
        if wal and not all(path.with_name(path.name + ext).is_file() for ext in ("-wal", "-shm")):
            return data
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.3)) as db:
            db.execute("PRAGMA query_only=ON")
            db.execute("PRAGMA trusted_schema=OFF")
            db.execute("BEGIN")
            deadline = time.monotonic() + 0.8
            db.set_progress_handler(lambda: time.monotonic() >= deadline, 1000)
            for key, query in (
                ("schema", "PRAGMA user_version"),
                ("games", "SELECT count(*) FROM library"),
                ("import_drafts", "SELECT count(*) FROM workflow_tasks WHERE "
                 "json_extract(data,'$.step')='Source' AND json_extract(data,'$.existing') IS NULL "
                 "AND json_extract(data,'$.relocation') IS NULL"),
                ("debug_dark_on_usb", "SELECT value FROM preferences WHERE name='debug_dark_on_usb'"),
            ):
                try:
                    row = db.execute(query).fetchone()
                    if key == "debug_dark_on_usb":
                        value = json.loads(row[0]) if row else False
                        data[key] = value if type(value) is bool else None
                    elif row and type(row[0]) is int and row[0] >= 0:
                        data[key] = row[0]
                except (sqlite3.Error, ValueError, TypeError):
                    continue
    except (OSError, sqlite3.Error):
        pass
    return data


def sysfs_number(path):
    try:
        with path.open("rb") as stream:
            raw = stream.read(32).strip()
        return int(raw) if raw.isdigit() else None
    except OSError:
        return None


def inspect(previous, proc_root=Path("/proc"), sys_root=Path("/sys")):
    uid = os.geteuid()
    proc, start, env = find_session(proc_root, uid)
    pid = int(proc.name)
    home = Path(env.get("HOME", ""))
    runtime = Path(env.get("XDG_RUNTIME_DIR", ""))
    require(home.is_absolute() and runtime.is_absolute(), "session")
    home = home.resolve(strict=True)
    base = home / ".local/share/wdeck"
    heartbeat = runtime / "wdeck/heartbeat"
    require(env.get("WDECK_HEARTBEAT") == str(heartbeat), "heartbeat")
    release = installed(proc, env, base, uid)
    library = formal_library(proc, home, env, uid)
    owner, before = beat(heartbeat, uid)
    require(owner == pid, "changed")
    after = before
    deadline = time.monotonic() + 8.0  # The session normally publishes every six seconds.
    while after == before and time.monotonic() < deadline:
        time.sleep(0.25)
        owner, after = beat(heartbeat, uid)
        require(owner == pid, "changed")
    require(after > before, "heartbeat")
    checks = read_library(library[0])
    try:
        require(process_stat(proc, uid) == start and process_env(proc) == env
                and installed(proc, env, base, uid) == release
                and formal_library(proc, home, env, uid) == library, "changed")
    except (OSError, ValueError, IndexError, Refused):
        raise Refused("changed") from None

    retained = None
    if previous:
        try:
            executable(base / "releases" / previous, uid)
            retained = True
        except (OSError, Refused):
            retained = False
    node = sys_root / "class/backlight/ae94000.dsi.0"
    actual = sysfs_number(node / "actual_brightness")
    maximum = sysfs_number(node / "max_brightness")
    if actual is None or maximum is None or not 0 <= actual <= maximum or maximum == 0:
        actual = maximum = None
    usb = sysfs_number(sys_root / "class/power_supply/qcom-battmgr-usb/online")
    return dict(release=release[0], pid=pid, start_ticks=start, heartbeat_before=before,
                heartbeat_after=after, formal_library=True, **checks,
                previous_present=retained, main_actual_brightness=actual, main_max_brightness=maximum,
                usb_online=bool(usb) if usb in (0, 1) else None)


def serve(previous):
    try:
        require(previous is None or isinstance(previous, str) and TAG.fullmatch(previous), "probe")
        result = inspect(previous)
    except Refused as error:
        code = str(error)
        result = {"error": code if code in ERRORS else "probe"}
    except (OSError, ValueError, IndexError):
        result = {"error": "probe"}
    print(json.dumps(result, separators=(",", ":")))


def ssh_options(known_hosts):
    options = ["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
               "-o", "UpdateHostKeys=no", "-o", "ConnectTimeout=6", "-o", "ControlPath=none",
               "-o", "ClearAllForwardings=yes", "-o", "PermitLocalCommand=no"]
    if known_hosts is not None:
        options.extend(["-o", f'UserKnownHostsFile="{known_hosts.as_posix()}"',
                        "-o", "GlobalKnownHostsFile=none"])
    return options


def validate_hosts(parser, hosts, known_hosts):
    for host in hosts:
        match = HOST.fullmatch(host)
        if not match:
            parser.error("invalid SSH alias or user@host")
        if ":" in match[1]:
            try:
                ipaddress.IPv6Address(match[1])
            except ValueError:
                parser.error("invalid IPv6 address")
    if known_hosts is not None:
        known_hosts = known_hosts.resolve()
        if len(hosts) != 1 or not known_hosts.is_file() or any(
                char in known_hosts.as_posix() for char in '"\r\n%$'):
            parser.error("--known-hosts requires one device and a readable known_hosts file")
    return known_hosts


def ssh_command(host, known_hosts):
    return ["ssh", "-T", *ssh_options(known_hosts), "--", host, "python3", "-IB", "-"]


def decode(data):
    try:
        require(0 < len(data) <= 4096, "response")
        report = json.loads(data)
        require(isinstance(report, dict), "response")
        if set(report) == {"error"}:
            error = report["error"]
            require(isinstance(error, str) and error in ERRORS, "response")
            return report
        require(report.keys() == FIELDS.keys(), "response")
        require(all(type(report[key]) is value or report[key] is None and key not in REQUIRED
                    for key, value in FIELDS.items()), "response")
        require(TAG.fullmatch(report["release"]) and report["formal_library"] and report["pid"] > 0
                and report["start_ticks"] > 0 and report["heartbeat_after"] > report["heartbeat_before"] > 0
                and all(type(value) is not int or value >= 0 for value in report.values()), "response")
        return report
    except (UnicodeError, ValueError):
        raise Refused("response") from None


def check_host(host, options):
    result = {"device": host.rsplit("@", 1)[-1]}
    try:
        code = Path(__file__).read_text(encoding="utf-8")
        payload = f"__name__ = 'wdeck_status_probe'\n{code}\nserve({options.previous!r})\n".encode()
        process = subprocess.run(ssh_command(host, options.known_hosts), input=payload,
                                 stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=22, check=False)
        require(process.returncode == 0, "ssh")
        result.update(decode(process.stdout))
        if "error" not in result:
            if options.expect and result["release"] != options.expect:
                result["error"] = "expected"
            elif options.previous and result["previous_present"] is not True:
                result["error"] = "previous"
    except subprocess.TimeoutExpired:
        result["error"] = "timeout"
    except Refused as error:
        result["error"] = str(error)
    except OSError:
        result["error"] = "ssh"
    if options.previous:
        result["previous"] = options.previous
    result["ok"] = "error" not in result
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("hosts", nargs="+", help="SSH alias or user@host")
    parser.add_argument("--known-hosts", type=Path, help="known_hosts file for a single device")
    parser.add_argument("--expect", metavar="TAG")
    parser.add_argument("--previous", metavar="TAG", help="check that this release still exists")
    parser.add_argument("--json", action="store_true")
    options = parser.parse_args(argv)
    options.known_hosts = validate_hosts(parser, options.hosts, options.known_hosts)
    if any(tag is not None and not TAG.fullmatch(tag) for tag in (options.expect, options.previous)):
        parser.error("invalid release tag")
    reports = [check_host(host, options) for host in options.hosts]
    if options.json:
        print(json.dumps(reports, ensure_ascii=False))
    else:
        for report in reports:
            print(report["device"], ERRORS[report["error"]] if not report["ok"] else "正常")
            for key, value in report.items():
                if key not in ("device", "error", "ok"):
                    print(f"  {key} {'未知' if value is None else value}")
    return int(not all(report["ok"] for report in reports))


if __name__ == "__main__":
    raise SystemExit(main())
