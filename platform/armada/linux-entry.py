#!/usr/bin/python3
"""Unprivileged, single-seat Gamescope entry. A desktop check never takes a lease."""
import argparse
from contextlib import contextmanager
import fcntl
import os
from pathlib import Path
import pwd
import runpy
import signal
import stat
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CORE = ROOT / "bin/wdeck-session"
PYTHON = ("/usr/bin/python3", "-I", "-B")
sys.path.insert(0, str(HERE))
import ally
from compositor import GAMESCOPE, Refused, attest, launch, require, trusted_binary


def user_home():
    uid = os.getuid()
    require(uid != 0 and uid == os.geteuid(), "请使用普通账户。")
    home = Path(pwd.getpwuid(uid).pw_dir).resolve(strict=True)
    require(Path.home().resolve(strict=True) == home, "登录账户与主目录不一致。")
    return home


def selected(home, *, full=False, recovery=False):
    base = ally.private_dir(home / ".local/share/wdeck")
    releases = ally.private_dir(base / "releases")
    current = base / "current"
    require(ROOT.parent == releases and current.is_symlink()
            and current.resolve(strict=True) == ROOT and current.lstat().st_uid == os.getuid(),
            "所选版本已经改变。请重新从当前版本启动。")
    ally.private_dir(ROOT)
    require(os.uname().machine == "x86_64"
            and ally.read_text(HERE / "build-target") == ally.PLATFORM,
            "此入口需要 x86_64 Gamescope 版本。")
    if full:
        try:
            runpy.run_path(str(HERE / "install-armada.py"))["verify"](ROOT, recovery_only=recovery)
        except (SystemExit, KeyError, OSError, ValueError, subprocess.SubprocessError):
            raise Refused("安装不完整或缺少运行库。请用安装工具重新检查软件包。") from None


def runtime():
    path = ally.private_dir(Path(os.environ.get("XDG_RUNTIME_DIR", ".")))
    require(path == path.resolve(), "运行目录必须是本机用户的私有目录。")
    return path


@contextmanager
def lock(path, *, wait=0):
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1
                and info.st_mode & 0o077 == 0, "会话锁不安全。")
        until = time.monotonic() + wait
        while True:
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= until:
                    reason = ("手柄仍由正在退出的会话管理。若稍后需要，请运行 --recover。"
                              if wait else "wDeck 已在运行。请先从当前会话退出。")
                    raise Refused(reason) from None
                time.sleep(.1)
        require(os.path.samestat(info, path.lstat()), "会话锁已变化。")
        yield
    finally:
        os.close(fd)


def executable(path):
    return path.is_file() and os.access(path, os.X_OK)


def invoke(*args, timeout=8, quiet=False):
    try:
        return subprocess.run(args, stdin=subprocess.DEVNULL, timeout=timeout,
                              stdout=subprocess.DEVNULL if quiet else None,
                              stderr=subprocess.DEVNULL if quiet else None).returncode == 0
    except (subprocess.SubprocessError, OSError):
        return False


def controller(action):
    return invoke(*PYTHON, HERE / "controller.py", action, timeout=19, quiet=action == "check")


def preflight(report):
    missing = []
    def probe(label, ok, tip):
        if report:
            print(("  ✓ " if ok else "  × ") + label + ("" if ok else " · " + tip), flush=True)
        if not ok:
            missing.append(tip)

    if report:
        print("完整登录所需")
    try:
        model = ally.detect()
    except RuntimeError:
        model = None
    probe(model.name if model else "机型", model is not None, "未识别受支持的 ROG Ally 主板")
    try:
        trusted_binary(GAMESCOPE)
        supported = True
    except (OSError, Refused):
        supported = False
    probe("Gamescope", supported, "请安装系统版 Gamescope 可执行文件")
    for tool in ("Xwayland", "flock", "timeout", "bash"):
        probe(tool, executable(Path("/usr/bin") / tool), "缺少 " + tool)
    probe("内置控制器", model is not None and controller("check"),
          "检查 InputPlumber、Python D-Bus、默认手柄配置及外接手柄")
    probe("Steam 已退出", invoke(CORE, "--check-login", quiet=True, timeout=12),
          "请退出其他 Steam 客户端并检查库目录")
    if report:
        print("可选功能", flush=True)
        for label, ok, tip in (
            ("独立 Xbox 手柄", os.access("/dev/uinput", os.W_OK), "需要 uinput 写入权限"),
            ("隔离游戏", executable(Path("/usr/bin/bwrap")), "未检测到系统 Bubblewrap"),
            ("游戏冻结", Path("/sys/fs/cgroup/cgroup.controllers").is_file()
             and executable(Path("/usr/bin/systemd-run")), "需要 cgroup v2 及用户服务"),
            ("屏幕亮度", len(list(Path("/sys/class/backlight").glob("amdgpu_bl*"))) == 1,
             "未发现唯一 AMD 背光，仍可使用系统工具"),
        ):
            print("  · " + label + (" · 登录时复核" if ok else " · " + tip), flush=True)
        print("本机兼容工具", flush=True)
        if not invoke(CORE, "--check-runtime", timeout=20):
            print("  · 尚无可确认的 Proton 组合，仍可使用本地原生游戏。")
        print("进入专用会话后才核对活动座席、内屏、手柄独占及冻结权限。")
    require(not missing, "完整登录暂不可用。 " + "，".join(missing))


def clean_environment():
    for key in tuple(os.environ):
        if key.startswith(("WDECK_", "GAMESCOPE_", "STEAM_GAME_DISPLAY_")):
            os.environ.pop(key)
    os.environ.update(PATH="/usr/bin:/bin", WDECK_PLATFORM=ally.PLATFORM,
                      WDECK_RELEASE_DIR=str(ROOT), WDECK_HAS_BOTTOM="0")


def check_local():
    require(os.environ.get("XDG_SESSION_TYPE") == "wayland"
            and not any(os.environ.get(key) for key in (
                "SSH_CLIENT", "SSH_TTY", "SSH_CONNECTION", "DISPLAY", "WAYLAND_DISPLAY",
                "WAYLAND_SOCKET", "MIR_SOCKET", "XDG_VNC_SESSION")),
            "请退出桌面后，在本机登录界面选择 wDeck。桌面试用可选 --preview。")
    os.environ.update(WDECK_SEAT_PID=str(os.getpid()),
                      WDECK_SESSION_ID=os.environ.get("XDG_SESSION_ID", ""))
    ally.check_session()

def launch_dir():
    active = Path(os.environ.get("WDECK_LAUNCH_DIR", "."))
    require(active.parent == runtime() / "wdeck" and active.name.startswith("login-"),
            "没有有效的登录记录。")
    return ally.private_dir(active)


def verify_inside(stage):
    require(os.environ.get("WDECK_PLATFORM") == ally.PLATFORM
            and os.environ.get("WDECK_RELEASE_DIR") == str(ROOT)
            and os.environ.get("WDECK_HAS_BOTTOM") == "0", "登录信息不完整。")
    def verify():
        if stage != b"preview":
            ally.detect()
            ally.check_session(detached=stage == b"core")

    attest(launch_dir(), runtime(), stage, verify)


def write_record(directory, key, data):
    pending = directory / (key + ".tmp")
    with pending.open("x", encoding="ascii") as out:
        out.write(data)
    pending.replace(directory / key)


def inner(preview):
    verify_inside(b"preview" if preview else b"session")
    path = launch_dir()
    if preview:
        # A demonstration uses a separate empty profile and never starts the
        # managed supervisor. The UI only receives sample data over a socketpair.
        env = os.environ.copy()
        for key in tuple(env):
            if key.startswith(("WDECK_", "XDG_", "STEAM_", "DBUS_")):
                env.pop(key)
        home = path / "preview"
        home.mkdir(mode=0o700)
        env.update(HOME=str(home), XDG_RUNTIME_DIR=str(home), WDECK_PLATFORM=ally.PLATFORM,
                   DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(home / "no-session-bus"))
        status = subprocess.call([CORE, "--showcase"], cwd=home, env=env)
    else:
        status = subprocess.call(["/usr/bin/bash", HERE / "supervise"])
    if status == 0:
        write_record(path, "finished", "ok")
    return status


def open_display(preview):
    args = []
    if preview:
        require(os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"),
                "请在已有桌面上打开窗口预览。")
        args += ["--backend", "sdl", "-w", "1280", "-h", "720"]
    else:
        args += ["--backend", "drm", "-e"]
    args += ["--expose-wayland", "--", *PYTHON, HERE / "linux-entry.py",
             "--inside-preview" if preview else "--inside"]
    directory = ally.private_dir(runtime() / "wdeck", create=True)
    with tempfile.TemporaryDirectory(prefix="login-", dir=directory) as temp:
        path = Path(temp)
        status = launch(path, args, preview)
        # Some compositor versions exit zero even if the inner command failed.
        result = path / "finished"
        require(status == 0 and result.is_file() and ally.read_text(result) == "ok",
                "会话未正常结束。请从桌面运行 --check。")


def restore_if_idle(directory, *, wait=0):
    with lock(directory / "session.lock", wait=wait):
        require(controller("restore"), "手柄设置未能安全还原。请从桌面运行 --recover。")


def session(recover):
    if not recover:
        check_local()
    directory = ally.private_dir(runtime() / "wdeck", create=True)
    with lock(directory / "login.lock"):
        restore_if_idle(directory)
        if recover:
            print("没有待恢复的 wDeck 手柄设置。")
            return
        preflight(report=False)
        ally.check_session()
        try:
            open_display(False)
        finally:
            # The supervisor normally restores first. Retry only after it has
            # relinquished the same session lock, including compositor crashes.
            restore_if_idle(directory, wait=32)


def interrupted(*_args):
    raise Refused("登录已取消。")


def main():
    parser = argparse.ArgumentParser(description="在桌面检查、预览 wDeck 或恢复手柄。")
    actions = parser.add_mutually_exclusive_group()
    for mode, label in (("check", "检查本机"), ("preview", "窗口预览"), ("recover", "恢复手柄")):
        actions.add_argument("--" + mode, dest="mode", action="store_const", const=mode, help=label)
    for mode in ("session", "inside", "inside-preview", "verify-core", "verify-inside", "verify-seat"):
        actions.add_argument("--" + mode, dest="mode", action="store_const", const=mode,
                             help=argparse.SUPPRESS)
    mode = parser.parse_args().mode or "check"
    os.umask(0o077)
    home = user_home()
    if mode == "verify-seat":
        ally.check_session()
        return 0
    outer = mode in ("session", "preview", "check", "recover")
    selected(home, full=outer, recovery=mode == "recover")
    if not outer:
        if mode.startswith("inside"):
            return inner(mode == "inside-preview")
        verify_inside(b"core" if mode == "verify-core" else b"supervisor")
        return 0
    clean_environment()
    if mode == "check":
        preflight(report=True)
        return 0
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal.signal(sig, interrupted)
    if mode == "preview":
        open_display(True)
    else:
        session(mode == "recover")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Refused as error:
        print(f"wDeck · {error}", file=sys.stderr)
    except (OSError, KeyError, ValueError, RuntimeError, ImportError, subprocess.SubprocessError):
        print("wDeck · 登录、设备或显示身份无法确认。请返回桌面检查。", file=sys.stderr)
    sys.exit(1)
