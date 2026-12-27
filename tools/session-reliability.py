#!/usr/bin/env python3
"""C01/C07 and B11. Run only on a disposable Xvfb and private session bus.
Usage and fixture build steps in tools/check-reliability. No privileged services.
"""
import argparse
import ctypes
import hashlib
import json
import os
import re
import runpy
import signal
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
from contextlib import closing, contextmanager
from pathlib import Path

HERE = Path(__file__).resolve().parent
INSTALL = HERE / "install-armada.py"
FIXTURES = HERE.parent / "tests/fixtures"
CANDIDATE_VERSION = runpy.run_path(str(INSTALL))["LIBRARY_VERSION"]


def xd(*args):
    return sp.run(["xdotool", *args], text=True, timeout=4, stdout=sp.PIPE,
                  stderr=sp.DEVNULL).stdout.strip()


def key(*keys):
    for k in keys:
        xd("key", "--delay", "26", k)
        time.sleep(.09)


def active():
    return xd("getwindowfocus", "getwindowname").removeprefix("wDeck · ")


def pid():
    return int(xd("getwindowfocus", "getwindowpid") or "-1")


def until(condition, timeout, label):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if condition():
            return
        time.sleep(.035)
    raise AssertionError((label, active()))


def wait(name, timeout=8):
    until(lambda: active() == name, timeout, name)


class Home:
    def __init__(self, root, *, baseline=False):
        self.home = Path(root)
        self.destination = self.home / ("Games" if baseline else "Games/OTHER") / "SessionFixture"
        (self.home / ".wdeck-test").touch()
        (self.home / "runtime").mkdir(mode=0o700)
        self.data = self.home / ".local/share/wdeck"
        self.db = self.data / "library.sqlite"
        self.env = dict(os.environ, HOME=root, XDG_RUNTIME_DIR=root + "/runtime",
                        XDG_DATA_HOME=root + "/.local/share", XDG_CACHE_HOME=root + "/.cache",
                        XDG_CONFIG_HOME=root + "/.config", WDECK_TIMING="1")
        for k in ["WDECK_TRIAL", "WDECK_MANAGED", "WAYLAND_DISPLAY", "LD_PRELOAD"]:
            self.env.pop(k, None)
        self.env.setdefault("SLINT_BACKEND", "winit-femtovg")

    @contextmanager
    def session(self, binary, **extra):
        log = self.home / "session.log"
        with log.open("wb") as output:
            proc = sp.Popen([binary / "wdeck-session", "--preview"], cwd=self.home,
                            env=dict(self.env, **extra), stdout=output, stderr=output)
            try:
                until(lambda: active() == "主页" and self.child(proc, pid()), 14, "start")
                yield proc, log
                if proc.poll() is None:
                    proc.terminate()
                    assert proc.wait(timeout=12) == 0, proc.returncode
            except BaseException:
                print(log.read_text(errors="replace")[-1800:], file=sys.stderr)
                try:
                    from PIL import ImageGrab
                    ImageGrab.grab().save(REPORT / "failure.png")
                except Exception:
                    pass
                raise
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=8)
                until(lambda: not active().startswith(("主页", "全局侧边栏", "导入游戏", "后台")),
                      5, "client teardown")

    @staticmethod
    def child(proc, target):
        if target < 2 or proc.poll() is not None:
            return False
        try:
            return f"PPid:\t{proc.pid}\n" in Path(f"/proc/{target}/status").read_text()
        except FileNotFoundError:
            return False

    def value(self, sql, path=None):
        path = path or self.db
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=1)) as db:
            return db.execute(sql).fetchone()[0]

    def seed(self, binary):
        sp.run([binary / "seed", self.home], env=self.env, check=True, timeout=16)
        expected = "Confirm" if self.value("pragma user_version") == 1 else "Metadata"
        assert self.value("select json_extract(data,'$.step') from workflow_tasks") == expected

    def check_install(self):
        assert (self.destination / "game.exe").read_bytes() == b"not executed"
        if self.value("pragma user_version") >= 4:
            install = json.loads(self.value("select record from library"))["install"]
            assert install["entry"] == "game.exe" and install["category"] == "OTHER"
            assert Path(install["root"]) == self.destination
            assert Path(install["managed"]["root"]) == self.home / "Games"

    def resume(self, *, review=False):
        # X focus leads the core activation acknowledgement by a frame.
        time.sleep(.25)
        key("alt+Tab")
        wait("后台")
        time.sleep(.30)
        key("Right", "Return")
        wait("导入游戏")
        time.sleep(.30)
        if review:
            # Current sessions persist a prepared copy at Metadata. Open the review page
            # again and allow its confirmation guard to expire before applying.
            key("Menu")
            time.sleep(.60)


def slow(binary, delay, stage, baseline):
    with tempfile.TemporaryDirectory(prefix="wd-slow-") as root:
        h = Home(root, baseline=baseline)
        with h.session(binary):
            pass
        h.seed(binary)
        marks = h.home / "timeline"
        marks.touch()
        with h.session(binary, LD_PRELOAD=str(REPORT / "libdelay.so"),
                       WD_TEST_LOG=str(marks), WD_TEST_DIRECTORY=str(h.destination.parent),
                       WD_TEST_DELAY_STAGE=stage, WD_TEST_DELAY=str(delay)) as (proc, log):
            h.resume(review=not baseline)
            # Cross a checkpoint even with a short stall, without altering core timers.
            if delay == 2 and not baseline:
                until(lambda: "timing session heartbeat" in log.read_text(), 8, "ready")
                beat = int(re.findall(r"timing session heartbeat (\d+)", log.read_text())[-1])
                time.sleep(max(0, beat / 1e6 + 5.0 - time.monotonic()))
            key("Menu")
            until(lambda: "start " in marks.read_text(), 6, "delay injection")
            t0 = time.monotonic()
            key("ctrl+alt+q")
            wait("全局侧边栏", delay + 5)
            opened = time.monotonic()
            time.sleep(.08)
            key("ctrl+alt+q")
            wait("导入游戏", 5)
            resumed = time.monotonic()
            until(lambda: "end " in marks.read_text(), delay + 3, "end injection")
            until(lambda: h.value("select count(*) from library") == 1, 8, "registered")
            rows = [line.split() for line in marks.read_text().splitlines()]
            events = {label: int(us) for label, us, _, _ in rows}
            assert len(rows) == 3 and set(events) == {"start", "end", "published"}, rows
            assert all(int(p) == proc.pid for _, _, p, _ in rows)
            assert all((int(t) == proc.pid) == baseline for _, _, _, t in rows), rows
            assert events["end"] - events["start"] >= delay * 1000000
            beats = list(map(int, re.findall(r"timing session heartbeat (\d+)", log.read_text())))
            during = sum(events["start"] < b < events["end"] for b in beats)
            if not baseline:
                assert during > 0 and resumed * 1e6 < events["end"], (during, rows, beats)
                assert h.value("select count(*) from storage_operation_intents") == 0
            h.check_install()
            print("slow", "v1" if baseline else f"v{CANDIDATE_VERSION}", stage, delay,
                  "open_ms=%.1f roundtrip_ms=%.1f" % ((opened-t0)*1000, (resumed-t0)*1000),
                  "checkpoints=" + ("n/a" if baseline else str(during)), "published=1", flush=True)
        assert h.value("pragma integrity_check") == "ok"


def cycles(binary):
    with tempfile.TemporaryDirectory(prefix="wd-cycle-") as root:
        h = Home(root)
        for _ in range(10):
            with h.session(binary) as (proc, log):
                until(lambda: "timing session heartbeat" in log.read_text(), 5, "ready")
            assert h.value("pragma integrity_check") == "ok"
        with h.session(binary) as (proc, log):
            old = pid()
            assert h.child(proc, old)
            os.kill(old, signal.SIGSTOP)
            try:
                until(lambda: active() == "主页" and pid() != old and h.child(proc, pid()),
                      21, "watchdog restart")
                until(lambda: not h.child(proc, old), 4, "reap stopped child")
            finally:
                if h.child(proc, old):
                    os.kill(old, signal.SIGCONT)
            replacement = pid()
            assert h.child(proc, replacement)
            os.kill(replacement, signal.SIGKILL)
            until(lambda: active() == "主页" and pid() != replacement and h.child(proc, pid()),
                  9, "client restart")
            proc.kill()
            assert proc.wait(timeout=6) == -signal.SIGKILL
        with h.session(binary):
            assert h.value("pragma integrity_check") == "ok"
        print("cycle 10/10, frozen Home, killed Home, killed core, fresh session and integrity OK")


def install_pair(h, old, new):
    # Use manifest fixtures for native helpers that are never launched in preview.
    # The two native sessions and all UI processes are real builds. Refresh the
    # local test manifests and require both releases to pass the installer again.
    fixture = runpy.run_path(str(FIXTURES.parent / "session-launch/test_install.py"))["Installer"]()
    fixture.home, fixture.root, fixture.runtime = h.home, h.data, h.home / "runtime"
    fixture.current, fixture.bundle = h.data / "current", h.home / "fixture.tar.xz"
    fixture.run_cli("one", fixture.pack())
    fixture.run_cli("two", fixture.pack(library_version=CANDIDATE_VERSION))
    for tag, binary in [("one", old), ("two", new)]:
        path = h.data / "releases" / tag
        manifest = path / "SHA256SUMS"
        rows = []
        for line in manifest.read_text().splitlines():
            digest, name = line.split("  ", 1)
            target = path / name
            # M1 predates both helpers. Keep their inert ELF fixtures for the
            # current installer's platform manifest, never for the candidate.
            legacy_stub = tag == "one" and name in {
                "bin/wdeck-network-transfer", "bin/wdeck-rar-recovery",
            }
            if name.startswith("bin/wdeck-") and not legacy_stub:
                src = binary / target.name
                assert src.is_file(), src
                sp.run(["strip", "-o", target, src], check=True, timeout=20)
                target.chmod(0o700)
                with target.open("rb") as f:
                    digest = hashlib.file_digest(f, "sha256").hexdigest()
            rows.append(f"{digest}  {name}\n")
        manifest.write_text("".join(rows))
        fixture.run_cli(tag)
    return fixture.current / "bin"


def old_select(h, restore, reason=None):
    out = sp.run([sys.executable, "-IB", INSTALL, "one"] + (["--restore-v1"] if restore else []),
                 env=h.env, text=True, capture_output=True, timeout=15)
    if reason is None:
        assert out.returncode == 0, out.stderr
        assert (h.data / "current").readlink() == Path("releases/one")
    else:
        assert out.returncode != 0 and reason in out.stderr, out.stderr
        assert (h.data / "current").readlink() == Path("releases/two")


def upgrade(old, new):
    for pending in [True, False]:
        with tempfile.TemporaryDirectory(prefix="wd-upgrade-") as root:
            h = Home(root)
            with h.session(old):
                pass
            assert h.value("pragma user_version") == 1
            with closing(sqlite3.connect(h.db)) as db, db:
                db.execute("insert into preferences values('fixture','1')")
            if pending:
                h.seed(old)
                key_before = h.value("select task_key from workflow_tasks")
            current = install_pair(h, old, new)
            with h.session(current):
                assert h.value("pragma user_version") == CANDIDATE_VERSION
                if pending:
                    h.resume()
                    assert h.value("select task_key from workflow_tasks") == key_before
                    assert h.value("select json_extract(data,'$.step') from workflow_tasks") == "Metadata"
            with closing(sqlite3.connect(h.db)) as db, db:
                db.execute("update preferences set value='2' where name='fixture'")
            backup = h.data / h.value("select backup from library_upgrades where previous=1")
            digest = h.value("select sha256 from library_upgrades where previous=1")
            assert hashlib.sha256(backup.read_bytes()).hexdigest() == digest
            failed = sp.run([old / "wdeck-session", "--preview"], cwd=h.home, env=h.env,
                            timeout=7, text=True, capture_output=True)
            assert failed.returncode != 0 and "database requires a newer wDeck version" in failed.stderr, failed
            assert h.value("pragma user_version") == CANDIDATE_VERSION
            assert h.value("select value from preferences where name='fixture'") == "2"
            old_select(h, False, "release cannot open this database")
            if pending:
                old_select(h, True, "pending tasks or file operations need review")
                assert h.value("select task_key from workflow_tasks") == key_before
                print(f"upgrade resumed original v1 task on v{CANDIDATE_VERSION}, blocked incompatible launch + rollback")
            else:
                old_select(h, True)
                with h.session(current):
                    assert h.value("pragma user_version") == 1
                    assert h.value("select value from preferences where name='fixture'") == "1"
                keep, = h.data.glob(f"library-v{CANDIDATE_VERSION}-*.sqlite")
                assert h.value("pragma integrity_check", keep) == "ok"
                assert h.value("pragma user_version", keep) == CANDIDATE_VERSION
                assert h.value("select value from preferences where name='fixture'", keep) == "2"
                print(f"upgrade v1/v{CANDIDATE_VERSION} backup, incompatible launch refused, v1 restored + v{CANDIDATE_VERSION} preserved")


def interrupted(binary):
    for stage in ["rename", "sync"]:
        with tempfile.TemporaryDirectory(prefix="wd-interrupt-") as root:
            h = Home(root)
            with h.session(binary):
                pass
            h.seed(binary)
            marks = h.home / "timeline"
            marks.touch()
            with h.session(binary, LD_PRELOAD=str(REPORT / "libdelay.so"),
                           WD_TEST_LOG=str(marks), WD_TEST_DIRECTORY=str(h.destination.parent),
                           WD_TEST_DELAY_STAGE=stage, WD_TEST_DELAY="10") as (proc, _):
                h.resume(review=True)
                key("Menu")
                until(lambda: "start " in marks.read_text(), 6, "delay injection")
                assert h.value("select count(*) from storage_operation_intents") == 1
                proc.kill()
                assert proc.wait(timeout=6) == -signal.SIGKILL
            published = int(stage == "sync")
            assert marks.read_text().count("published ") == published
            for _ in range(2):
                with h.session(binary) as (_, log):
                    until(lambda: "timing session heartbeat" in log.read_text(), 5, "ready")
                    until(lambda: not h.value("select count(*) from storage_operation_intents"),
                          6, "recover operation")
                    assert h.value("pragma integrity_check") == "ok"
                    assert h.value("select count(*) from library") == published
                    assert h.destination.exists() == bool(published)
                    assert (h.home / "Downloads/SessionFixture/game.exe").read_bytes() == b"not executed"
                    if published:
                        h.check_install()
                    else:
                        assert h.value("select count(*) from workflow_tasks") == 1
            print("interrupted", stage, "two consecutive restarts, published", published)


def migration_interrupt(old, new):
    with tempfile.TemporaryDirectory(prefix="wd-migrate-") as root:
        h = Home(root)
        with h.session(old):
            pass
        h.seed(old)
        task = h.value("select task_key from workflow_tasks")
        marks = h.home / "timeline"
        marks.touch()
        env = dict(h.env, LD_PRELOAD=str(REPORT / "libdelay.so"),
                   WD_TEST_MIGRATION="1", WD_TEST_LOG=str(marks),
                   WD_TEST_DIRECTORY=str(h.db) + "-wal", WD_TEST_DELAY_STAGE="migrate",
                   WD_TEST_DELAY="10")
        proc = sp.Popen([new / "wdeck-session", "--preview"], env=env, cwd=root,
                        stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        try:
            until(lambda: "start " in marks.read_text(), 6, "migration WAL frame")
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=6)
        assert marks.read_text().startswith("backup ") and "end " not in marks.read_text()
        assert h.value("pragma integrity_check") == "ok"
        assert h.value("pragma user_version") == 1
        assert h.value("select task_key from workflow_tasks") == task
        original, = h.data.glob("library-v1-*.sqlite")
        ledger = hashlib.sha256(original.read_bytes()).hexdigest()
        with h.session(new):
            assert h.value("pragma user_version") == CANDIDATE_VERSION
            assert h.value("select task_key from workflow_tasks") == task
            h.resume(review=True)
            key("Menu")
            until(lambda: h.value("select count(*) from library") == 1, 8, "register migrated copy")
        with h.session(new):
            assert h.value("pragma integrity_check") == "ok"
            assert h.value("select count(*) from library") == 1
            assert h.value("select count(*) from storage_operation_intents") == 0
            h.check_install()
        assert h.value("select backup from library_upgrades where previous=1") != original.name
        assert hashlib.sha256(original.read_bytes()).hexdigest() == ledger
        print(f"migration SIGKILL during WAL write, v1 intact, v{CANDIDATE_VERSION} retry retained both backups and published original copy once")


def changed_during_recovery(new):
    with tempfile.TemporaryDirectory(prefix="wd-recover-") as root:
        h = Home(root)
        with h.session(new):
            pass
        h.seed(new)
        marks = h.home / "timeline"
        marks.touch()
        args = dict(LD_PRELOAD=str(REPORT / "libdelay.so"), WD_TEST_LOG=str(marks),
                    WD_TEST_DIRECTORY=str(h.destination.parent), WD_TEST_DELAY="10")
        with h.session(new, WD_TEST_DELAY_STAGE="sync", **args) as (proc, _):
            h.resume(review=True)
            key("Menu")
            until(lambda: "start " in marks.read_text(), 6, "delay after rename")
            assert h.value("select count(*) from storage_operation_intents") == 1
            proc.kill()
            proc.wait(timeout=6)
        marks.write_text("")
        entry = h.destination / "game.exe"
        with h.session(new, WD_TEST_DELAY_STAGE="recover", **args):
            until(lambda: "start " in marks.read_text(), 5, "delay recovery directory sync")
            assert entry.read_bytes() == b"not executed"
            entry.write_bytes(b"changed data")
            until(lambda: "end " in marks.read_text(), 12, "finish recovery directory sync")
            time.sleep(.6)
        with h.session(new):
            time.sleep(.7)
        assert h.value("select count(*) from storage_operation_intents") == 1
        assert h.value("select count(*) from library") == 0
        assert entry.read_bytes() == b"changed data"
        assert (h.home / "Downloads/SessionFixture/game.exe").read_bytes() == b"not executed"
        print("recovery sync 10s, nested same-size content changed, both copies + review retained across restart")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--checks", nargs="+", choices=["old", "slow", "cycle", "upgrade", "crash", "migrate", "race"],
                        default=["old", "slow", "cycle", "upgrade", "crash", "migrate", "race"])
    args = parser.parse_args()
    if (not __debug__ or os.getenv("WD_ISOLATED") != "1" or
            not os.getenv("DISPLAY", "").startswith(":") or not os.getenv("DBUS_SESSION_BUS_ADDRESS")
            or {s.split(":")[0].strip() for s in Path("/proc/net/dev").read_text().splitlines()[2:]} - {"lo"}):
        sys.exit("Use a private X server, network namespace and session bus")
    os.umask(0o077)
    global REPORT
    REPORT = args.out.resolve()
    REPORT.mkdir(mode=0o700, parents=True, exist_ok=False)
    x = ctypes.CDLL("libX11.so.6")
    x.XOpenDisplay.restype = ctypes.c_void_p
    x.XCloseDisplay.argtypes = [ctypes.c_void_p]
    guard = x.XOpenDisplay(None)
    assert guard
    try:
        old, new = args.baseline.resolve(), args.candidate.resolve()
        if set(args.checks) & {"slow", "old", "crash", "migrate", "race"}:
            sp.run(["cc", "-Wall", "-Wextra", "-Werror", "-O2", "-fPIC", "-shared",
                    FIXTURES / "slow-publish.c", "-o", REPORT / "libdelay.so", "-ldl"], check=True)
        for check in args.checks:
            if check in {"slow", "old"}:
                for delay in [2, 10]:
                    for stage in ["rename", "sync"]:
                        slow(old if check == "old" else new, delay, stage, check == "old")
            elif check == "crash":
                interrupted(new)
            elif check == "migrate":
                migration_interrupt(old, new)
            elif check == "race":
                changed_during_recovery(new)
            elif check == "cycle":
                cycles(new)
            else:
                upgrade(old, new)
    finally:
        x.XCloseDisplay(guard)


if __name__ == "__main__":
    main()
