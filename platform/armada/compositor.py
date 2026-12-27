"""Authenticate the Gamescope launch without trusting display environment variables."""
import os
from pathlib import Path
import selectors
import socket
import stat
import struct
import subprocess

import ally


GAMESCOPE = Path("/usr/bin/gamescope")
START_TIMEOUT = 45


class Refused(RuntimeError):
    pass


def require(condition, message):
    if not condition:
        raise Refused(message)


def process(pid):
    require(pid > 1 and ally.owned_process(pid), "登录进程身份已变更。")
    proc = Path("/proc") / str(pid)
    fields = ally.read_text(proc / "stat", 4096).rsplit(")", 1)[1].split()
    require(len(fields) >= 20 and fields[0] != "Z", "图形会话已退出。")
    return int(fields[1]), int(fields[19])


def below(pid, root):
    for _ in range(64):
        if pid == root:
            return True
        if pid <= 1:
            return False
        pid, _ = process(pid)
    return False


def identity(sock):
    pid, uid, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    require(uid == os.getuid() and pid > 1, "显示服务不属于当前账户。")
    return pid


def peer(address):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(.6)
        sock.connect(address)
        return identity(sock)


def verify_display(compositor, runtime):
    name = os.environ.get("GAMESCOPE_WAYLAND_DISPLAY", "")
    require(name and Path(name).name == name and name not in (".", "..")
            and os.environ.get("WAYLAND_DISPLAY") == name, "内层 Wayland 显示不一致。")
    wayland = runtime / name
    require(stat.S_ISSOCK(wayland.lstat().st_mode) and peer(str(wayland)) == compositor,
            "未能确认独立 Gamescope 显示。")
    display = os.environ.get("DISPLAY", "")
    require(display.startswith(":") and 1 < len(display) <= 6
            and display[1:].isascii() and display[1:].isdigit()
            and display == os.environ.get("STEAM_GAME_DISPLAY_0"), "X11 显示不一致。")
    # wlroots can pass already-listening descriptors to Xwayland. SO_PEERCRED
    # can then name the compositor instead of its Xwayland child.
    path = "/tmp/.X11-unix/X" + display[1:]
    found = False
    for address in ("\0" + path, path):
        try:
            owner = peer(address)
        except (ConnectionRefusedError, FileNotFoundError):
            continue
        if owner != compositor:
            require(below(owner, compositor) and (Path("/proc") / str(owner) / "exe").samefile("/usr/bin/Xwayland"),
                    "X11 连接不属于本次 Gamescope。")
        found = True
    require(found, "找不到本次会话的 Xwayland。")


def nice_capability(path):
    """Only the distribution's optional cap_sys_nice=ep or eip may hide /proc/pid/exe."""
    try:
        data = os.getxattr(path, "security.capability")
    except OSError:
        return False
    if len(data) not in (20, 24):
        return False
    magic, permitted, inheritable, high, high_inheritable = struct.unpack("<IIIII", data[:20])
    revision = 0x02000000 if len(data) == 20 else 0x03000000
    return (magic in (revision, revision | 1) and permitted == 1 << 23
            and inheritable in (0, 1 << 23) and not (high or high_inheritable or any(data[20:])))


def trusted_binary(path):
    info = path.stat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o6022
            and os.access(path, os.X_OK), "Gamescope 文件不是可信的系统安装。")
    with path.open("rb") as source:
        require(source.read(4) == b"\x7fELF", "需要系统安装的 Gamescope 程序。")
    return info.st_dev, info.st_ino


def check_binary(pid, program, expected):
    require(trusted_binary(program) == expected, "Gamescope 安装在登录期间发生变化。")
    try:
        same = (Path("/proc") / str(pid) / "exe").samefile(program)
    except PermissionError:
        # File capabilities can make a non-dumpable process's exe unreadable.
        # The parent still has the live pidfd for its fixed, direct exec and
        # authenticates only that child's descendants over a private socket.
        same = nice_capability(program)
    require(same, "无法核实当前 Gamescope 程序。")


def attest(directory, runtime, stage, verify=lambda: None):
    parent = int(os.environ["WDECK_SEAT_PID"])
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as sock:
        sock.settimeout(1.8)
        sock.connect(str(directory / "proof"))
        require(identity(sock) == parent, "会话与图形程序的登录入口不一致。")
        sock.sendall(stage)
        response = sock.recv(128)
        require(len(response) == 16, "此入口只供 wDeck 登录会话使用。")
        pid, started = struct.unpack("<QQ", response)
        require(process(pid) == (parent, started) and below(os.getpid(), pid),
                "无法确认当前 Gamescope 实例。")
        verify_display(pid, runtime)
        verify()
        sock.sendall(b"verified")


def authorize(listener, child, expected_birth, program, expected_file, stage):
    with listener.accept()[0] as client:
        client.settimeout(.5)
        caller = identity(client)
        require(client.recv(32) == stage and below(caller, child.pid)
                and process(child.pid) == (os.getpid(), expected_birth),
                "内层会话与启动记录不一致。")
        check_binary(child.pid, program, expected_file)
        require(child.poll() is None, "显示服务在启动期间退出。")
        client.sendall(struct.pack("<QQ", child.pid, expected_birth))
        client.settimeout(6)
        require(client.recv(32) == b"verified", "显示或座席验证未完成。")


def wait_ready(sock, child, program, expected_file, preview, timeout=START_TIMEOUT):
    parent, started = process(child.pid)
    require(parent == os.getpid(), "无法识别本次启动的合成器。")
    pidfd = os.pidfd_open(child.pid)
    try:
        with selectors.DefaultSelector() as poll:
            poll.register(pidfd, selectors.EVENT_READ)
            poll.register(sock, selectors.EVENT_READ)
            for stage in ((b"preview",) if preview else (b"session", b"supervisor", b"core")):
                events = poll.select(timeout)
                require(events and all(key.fileobj is sock for key, _ in events),
                        "Gamescope 启动超时或提前退出。请检查显示服务后重试。")
                authorize(sock, child, started, program, expected_file, stage)
    finally:
        os.close(pidfd)


def launch(directory, args, preview):
    program = GAMESCOPE.resolve(strict=True)
    expected = trusted_binary(program)
    env = dict(os.environ, WDECK_LAUNCH_DIR=str(directory), WDECK_SEAT_PID=str(os.getpid()))
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as listener:
        listener.bind(str(directory / "proof"))
        listener.listen(1)
        listener.settimeout(1)
        child = subprocess.Popen([program, *args], env=env)
        try:
            wait_ready(listener, child, program, expected, preview)
            # No background polling, public socket or command channel remains.
            listener.close()
            return child.wait()
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
