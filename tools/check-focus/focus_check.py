#!/usr/bin/env python3
"""Exercise the managed wDeck X11 focus path using two disposable clients."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import secrets
import select
import shlex
import socket
import struct
import stat
import subprocess
import sys
import tempfile
import time
import uuid

from x11 import X11, XID, INT, KEY_PRESS, KEY_RELEASE, EXPOSE, CLIENT_MESSAGE
from x11 import CONTROL, ALT, LOCK


WINDOW_MARKER = "_WDECK_FOCUS_CHECK"
UI_MARKER = "_WDECK_CLIENT"
# Only these overlays are input targets during the two-window exercise.
# The same constants drive the private Xvfb simulator, which has no Session.
SHELL, SWITCHER = 902614, 902615
MAX_TRACE = 1024 * 1024
SCRIPT = Path(__file__).resolve()


class Refused(RuntimeError):
    pass


def assert_condition(condition, message, exception=Refused):
    if not condition:
        raise exception(message)


def display_name(display):
    match = re.fullmatch(r"(?:unix)?:([0-9]+)(?:\.([0-9]+))?", display or "")
    assert_condition(match is not None, "A local Unix X11 display is required")
    assert_condition(match[2] in (None, "0"), "The fixture requires the main X11 screen")
    return f":{int(match[1])}"


def process_stat(pid):
    proc = Path(f"/proc/{pid}")
    assert_condition(proc.stat().st_uid == os.geteuid(), f"Process {pid} belongs to a different user")
    data = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    assert_condition(data[0] != "Z", f"Process {pid} already exited")
    return int(data[19]), int(data[1])


def read_environment(pid):
    with Path(f"/proc/{pid}/environ").open("rb") as stream:
        raw = stream.read(256 * 1024 + 1)
    assert_condition(len(raw) <= 256 * 1024, "Process environment is too large to check")
    keys = {b"DISPLAY", b"GAMESCOPE_WAYLAND_DISPLAY", b"WDECK_MANAGED", b"WDECK_TRIAL",
            b"WDECK_HEARTBEAT", b"WDECK_APP_RUN_ID", b"WDECK_GAME_RUN_ID", b"WDECK_SESSION_ID"}
    return {key.decode(): value.decode() for entry in raw.split(b"\0") for key, _, value in [entry.partition(b"=")]
            if key in keys}


def executable_name(pid):
    return Path(os.readlink(f"/proc/{pid}/exe")).name


def save(path, value):
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(value, stream)
        stream.write("\n")
    temporary.replace(path)


def load(path):
    info = path.lstat()
    assert_condition(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_size <= 16 * 1024,
                     f"Unsafe fixture record {path.name}")
    return json.loads(path.read_text())


def private_directory(path):
    path = path.resolve(strict=True)
    info = path.stat()
    assert_condition(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and info.st_mode & 0o077 == 0,
                     "A private fixture directory owned by the current user is required")
    return path


def heartbeat(pid, path):
    with open(path, "rb", opener=lambda p, flags: os.open(p, flags | os.O_NOFOLLOW | os.O_NONBLOCK)) as stream:
        info = os.fstat(stream.fileno())
        assert_condition(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_size <= 128 and
                         not info.st_mode & 0o022, "Unsafe wDeck heartbeat record")
        data = stream.read(129).decode("ascii").split()
    assert_condition(len(data) == 2 and data[0] == str(pid) and data[1].isdigit() and int(data[1]) > 0 and
                     -1 <= time.time() - info.st_mtime < 65, "The wDeck supervisor heartbeat is stale or belongs to another process")


def session_for(pid):
    start, _ = process_stat(pid)
    env = read_environment(pid)
    assert_condition(executable_name(pid) == "wdeck-session" and env.get("WDECK_MANAGED") == "1",
                     "PID is not a managed wdeck-session")
    assert_condition(env.get("WDECK_TRIAL") == "1", "A managed trial is required for focus diagnostics")
    assert_condition(bool(env.get("WDECK_HEARTBEAT")), "Managed wDeck heartbeat path is unavailable")
    heartbeat(pid, env["WDECK_HEARTBEAT"])
    return {"kind": "managed", "pid": pid, "start": start, "display": display_name(env.get("DISPLAY")),
            "heartbeat": env["WDECK_HEARTBEAT"]}


def guard_session(config, *, check_heartbeat=False, allow_xvfb=False):
    if config["kind"] == "xvfb":
        assert_condition(allow_xvfb and process_stat(config["pid"])[0] == config["start"] and
                         executable_name(config["pid"]).lower() == "xvfb", "Not this tool's private Xvfb server")
    else:
        assert_condition(config["kind"] == "managed" and process_stat(config["pid"])[0] == config["start"] and
                         executable_name(config["pid"]) == "wdeck-session", "The original managed wDeck session ended")
        if check_heartbeat:
            env = read_environment(config["pid"])
            assert_condition(env.get("WDECK_MANAGED") == "1" and env.get("WDECK_TRIAL") == "1" and
                             display_name(env.get("DISPLAY")) == config["display"] and
                             env.get("WDECK_HEARTBEAT") == config["heartbeat"], "Saved state no longer matches the managed display")
            heartbeat(config["pid"], config["heartbeat"])
            return env


def guard_seat(expected):
    # ARM does not have the continuous seat ticket used by x86 controllers.
    # Check logind before fetching the snapshot, outside the X server grab.
    assert_condition(expected, "The managed session has no seat identity")
    try:
        import dbus
    except ImportError:
        raise Refused("Managed diagnostics require python-dbus") from None
    login = "org.freedesktop.login1"
    try:
        bus = dbus.SystemBus()
        owner = bus.get_name_owner(login)

        def properties(path):
            return dbus.Interface(bus.get_object(owner, path, introspect=False),
                                  "org.freedesktop.DBus.Properties")

        seat = properties("/org/freedesktop/login1/seat/seat0")
        current, path = seat.Get(login + ".Seat", "ActiveSession", timeout=0.5)
        assert_condition(current == expected, "Managed session lost the active seat")
        info = properties(path).GetAll(login + ".Session", timeout=0.5)
        assert_condition(info["Id"] == expected and info["User"][0] == os.geteuid()
                         and info["Seat"][0] == "seat0" and info["Type"] in ("wayland", "x11")
                         and info["Active"] and not info["Remote"] and not info["LockedHint"]
                         and owner == bus.get_name_owner(login), "The local session is inactive or locked")
    except (dbus.DBusException, KeyError, IndexError, ValueError, TypeError):
        raise Refused("Cannot verify the active seat") from None


def online(cfg):
    """One fresh actor snapshot. Never wait for the actor while X11 is grabbed."""
    env = guard_session(cfg, check_heartbeat=True)
    guard_seat(env.get("WDECK_SESSION_ID"))
    root = private_directory(Path(cfg["heartbeat"]).parent)
    path = root / f"focus-{cfg['pid']}-{cfg['start']}.sock"
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(0.5)
        conn.connect(os.fspath(path))
        peer = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
        pid, uid, _ = struct.unpack("3i", peer)
        assert_condition((pid, uid) == (cfg["pid"], os.geteuid()), "Unexpected binding publisher")
        with conn.makefile("rb") as stream:
            raw = stream.read(16385)
    assert_condition(0 < len(raw) <= 16384, "Missing or oversized window bindings")
    snapshot = json.loads(raw)
    assert_condition(snapshot["session"] == {"pid": cfg["pid"], "start_ticks": cfg["start"]},
                     "The diagnostic session changed")
    hosts = snapshot["hosts"]
    assert_condition(0 < len(hosts) <= 64 and len({h["app_id"] for h in hosts}) == len(hosts),
                     "Ambiguous window registry")
    return snapshot


def host_name(host):
    role = host["role"]
    return role["app"] if isinstance(role, dict) else role


def verified_host(x, cfg, snapshot, window):
    marker = x.word(window, UI_MARKER)
    host = next((h for h in snapshot["hosts"] if h["app_id"] == marker), None)
    if host is None or not host["binding"]:
        return None
    binding = host["binding"]
    pid = binding["pid"]
    if (window != binding["window"] or binding["epoch"] <= 0 or
            x.word(window, "_NET_WM_PID") != pid or process_stat(pid)[0] != binding["start"] or
            not descendant(pid, cfg["pid"]) or executable_name(pid) != host["program"]):
        return None
    name = host_name(host)
    env = read_environment(pid)
    display = display_name(env.get("DISPLAY"))
    if display != display_name(x.display_name):
        return None
    if name == "bottom":
        if display == cfg["display"] or env.get("GAMESCOPE_WAYLAND_DISPLAY") != "gamescope-secondary":
            return None
    elif display != cfg["display"]:
        return None
    if name not in ("shell", "switcher") and x.word(window, "STEAM_GAME") != marker:
        return None
    # Keep the original binding for this test. Even a valid new generation
    # needs a new run instead of inheriting a partially executed input script.
    evidence = (marker, pid, binding["start"], binding["epoch"], window)
    observed = cfg.setdefault("_observed", {})
    keys = (("role", marker), (display, window))
    if any(observed.get(key, evidence) != evidence for key in keys):
        return None
    for key in keys:
        observed[key] = evidence
    return host


def allocate(root, config):
    config = dict(config)
    config["token"] = secrets.token_hex(16)
    start = 1_000_000_000 + 2 * secrets.randbelow(300_000_000)
    config["app_ids"] = {"A": start, "B": start + 1}
    folder = Path(tempfile.mkdtemp(prefix="wdeck-check-focus-", dir=root))
    save(folder / "session.json", config)
    for side in ("A", "B"):
        native = folder / f"native-{side}"
        native.mkdir(mode=0o700)
        launch = native / "run"
        args = [sys.executable, "-B", "-u", str(SCRIPT), "window", str(folder), side]
        launch.write_text(f"#!/bin/sh\nexec {shlex.join(args)}\n")
        launch.chmod(0o700)
        # No expansions or shell are needed in the Desktop Entry Exec field.
        assert_condition(re.fullmatch(r"[a-zA-Z0-9_./-]+", str(launch)) is not None,
                         "The runtime path cannot be represented as an unquoted desktop Exec value")
        desktop = folder / f"wdeck-focus-{config['token']}-{side.lower()}.desktop"
        desktop.write_text(f"[Desktop Entry]\nType=Application\nName=wDeck Focus {side} {config['token'][:6]}\n"
                           f"Exec=/bin/sh {launch}\nTryExec=/bin/sh\nTerminal=false\nStartupNotify=false\n")
    return folder, config


def launch_token(env):
    tokens = [env[key] for key in ("WDECK_APP_RUN_ID", "WDECK_GAME_RUN_ID") if env.get(key)]
    assert_condition(len(tokens) == 1, "Launch this fixture through its wDeck app or native install entry")
    token = uuid.UUID(tokens[0])
    assert_condition(token.version == 4 and str(token) == tokens[0], "Invalid wDeck launch identity")
    return token


def guard_window(folder, cfg):
    assert_condition(display_name(os.environ.get("DISPLAY")) == cfg["display"], "Fixture launched on a different display")
    if cfg["kind"] == "xvfb":
        guard_session(cfg, allow_xvfb=True)
        return
    # The passive game window runs inside a user namespace. It cannot inspect the
    # parent executable/environment. Only the outside driver may inject input;
    # it independently checks the full session and both launches before each batch.
    pid = cfg["pid"]
    assert_condition(cfg["kind"] == "managed" and process_stat(pid)[0] == cfg["start"] and
                     Path(f"/proc/{pid}/comm").read_text().strip() == "wdeck-session",
                     "The original managed wDeck session ended")
    assert_condition(Path(cfg["heartbeat"]) == folder.parent / "heartbeat", "Unexpected heartbeat location")
    heartbeat(pid, cfg["heartbeat"])
    launch_token(os.environ)


def fixture(arguments):
    folder = private_directory(arguments.directory)
    cfg = load(folder / "session.json")
    guard_window(folder, cfg)
    side = arguments.side
    marker = f"{cfg['token']}:{side}"
    with (folder / f"{side}.events").open("x", encoding="ascii", buffering=1) as trace:
        x = X11(cfg["display"])
        try:
            window = x.create(f"wDeck Focus {side}", f"wdeck-focus-{side.lower()}",
                              0x24425B if side == "A" else 0x295542,
                              {WINDOW_MARKER: marker.encode(), "_NET_WM_PID": os.getpid(), "STEAM_GAME": cfg["app_ids"][side]})
            save(folder / f"{side}.json", {"window": window, "pid": os.getpid(), "start": process_stat(os.getpid())[0]})
            x.draw(window, f"wDeck Focus {side}")
            while True:
                for event in x.events():
                    if event.type == EXPOSE:
                        x.draw(window, f"wDeck Focus {side}")
                    elif event.type in (KEY_PRESS, KEY_RELEASE) and event.key.keycode in x.codes.values():
                        trace.write(f"{int(event.type == KEY_PRESS)} {event.key.keycode}\n")
                    elif event.type == CLIENT_MESSAGE and event.message.window == window and event.message.format == 32 and (
                            event.message.message_type == x.atom("WM_PROTOCOLS") and
                            event.message.data.words[0] == x.atom("WM_DELETE_WINDOW")):
                        return
                select.select([x.fd], [], [])
        finally:
            x.close()


class Recorder:
    def __init__(self, folder):
        self.folder = folder
        self.seen = {"A": [], "B": []}
        self.expected = {"A": [], "B": []}
        self.offsets = {"A": 0, "B": 0}
        self.partial = {"A": b"", "B": b""}

    def expect(self, side, events):
        self.expected[side].extend((int(down), code) for code, down in events)

    @contextmanager
    def open_trace(self, side):
        path = self.folder / f"{side}.events"
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            assert_condition(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_size <= MAX_TRACE,
                             f"Unsafe or oversized {side} trace")
            yield stream, info.st_size

    def mark_start(self):
        for side in self.offsets:
            with self.open_trace(side) as (_, size):
                self.offsets[side] = size

    def read(self):
        for side, at in self.offsets.items():
            with self.open_trace(side) as (stream, size):
                assert_condition(size >= at, f"The {side} trace was rewritten")
                stream.seek(at)
                chunk = stream.read(MAX_TRACE - at + 1)
            self.offsets[side] += len(chunk)
            if self.offsets[side] > MAX_TRACE:
                raise RuntimeError(f"{side} trace exceeded its limit")
            records = (self.partial[side] + chunk).split(b"\n")
            self.partial[side] = records.pop()
            for line in records:
                if not re.fullmatch(rb"[01] [0-9]{1,3}", line):
                    raise RuntimeError(f"Corrupt record in fixture {side} trace")
                press, code = map(int, line.split())
                self.seen[side].append((press, code))
            expected = self.expected[side][:len(self.seen[side])]
            if self.seen[side] != expected:
                index = next((i for i, (a, b) in enumerate(zip(self.seen[side], expected)) if a != b), len(expected))
                got = self.seen[side][index:index + 1]
                want = expected[index:index + 1]
                raise RuntimeError(f"{side} event {index + 1}: received {got}, expected {want}")

    def complete(self, timeout):
        deadline = time.monotonic() + timeout
        while True:
            self.read()
            if self.seen == self.expected:
                return
            if time.monotonic() >= deadline:
                raise RuntimeError(f"Missing key events; seen {self.counts(self.seen)}, expected {self.counts(self.expected)}")
            time.sleep(0.004)

    @staticmethod
    def counts(entries):
        return {side: len(events) for side, events in entries.items()}


def descendant(pid, ancestor):
    for _ in range(12):
        if pid <= 1:
            return False
        if pid == ancestor:
            return True
        try:
            _, pid = process_stat(pid)
        except (OSError, Refused):
            return False
    return False


def describe(samples):
    if not samples:
        return None
    ordered = sorted(samples)
    ranks = {f"p{rank}": round(ordered[(len(ordered) * rank + 99) // 100 - 1], 3) for rank in (50, 95, 99)}
    return {"min": round(ordered[0], 3), **ranks, "max": round(ordered[-1], 3)}


class Trial:
    def __init__(self, x, folder, cfg, fixtures, timeout, *, simulator=None):
        self.x, self.folder, self.cfg, self.fixtures, self.timeout = x, folder, cfg, fixtures, timeout
        self.simulator = simulator
        self.simulated_windows = {}
        self.record = Recorder(folder)
        self.switches, self.overlays = [], {}
        self.sent = 0
        self.phase = "preflight"
        self.probes = 0
        self.self_checks = {}

    def check_scope(self):
        guard_session(self.cfg, check_heartbeat=True, allow_xvfb=self.simulator is not None)
        tokens = []
        for side, info in self.fixtures.items():
            pid, start, w = info["pid"], info["start"], info["window"]
            assert_condition(process_stat(pid)[0] == start, f"Fixture {side} process changed")
            attributes = self.x.attrs(w)
            assert_condition(attributes is not None and attributes.map_state == 2 and attributes.window_class == 1,
                             f"Fixture {side} is no longer mapped")
            assert_condition(self.x.word(w, "_NET_WM_PID") == pid and
                             self.x.property(w, WINDOW_MARKER) == f"{self.cfg['token']}:{side}".encode() and
                             self.x.word(w, "STEAM_GAME") == self.cfg["app_ids"][side], f"Fixture {side} ownership mismatch")
            if self.simulator is None:
                tokens.append(launch_token(read_environment(pid)))
        assert_condition(len(set(tokens)) == len(tokens), "A and B must belong to separate wDeck tasks")
        assert_condition(len({info["window"] for info in self.fixtures.values()}) == 2, "Expected two distinct fixture windows")

    def snapshot(self):
        return None if self.simulator is not None else online(self.cfg)

    def ui_role(self, window, snapshot):
        if self.simulator is not None:
            kind = self.x.word(window, UI_MARKER)
            if kind in (SHELL, SWITCHER) and self.x.word(window, "_NET_WM_PID") == self.simulator.pid:
                identity = kind, self.simulator.pid, process_stat(self.simulator.pid)[0]
                if self.simulated_windows.setdefault(window, identity) == identity:
                    return kind
            return None
        host = verified_host(self.x, self.cfg, snapshot, window)
        return host["app_id"] if host else None

    def verify_windows(self, snapshot=None):
        if snapshot is None:
            snapshot = self.snapshot()
        own = {info["window"] for info in self.fixtures.values()}
        for window in self.x.children():
            attrs = self.x.attrs(window)
            if attrs is None or attrs.map_state != 2 or attrs.window_class != 1:
                continue
            if window in own or self.ui_role(window, snapshot):
                continue
            if attrs.width > 32 and attrs.height > 32 or self.x.word(window, "_NET_WM_PID") is not None:
                raise Refused(f"A separate application or overlay is visible on the test display (XID {window})")

    def focus(self, side, ui=None, snapshot=None):
        if snapshot is None:
            snapshot = self.snapshot()
        base = self.fixtures[side]["window"]
        current = self.x.keyboard()
        screen = self.x.graphics()
        if screen != (base, self.cfg["app_ids"][side]):
            return False
        if self.simulator is None:
            scope = snapshot["scope"]
            if not scope or scope["keyboard"] != current or tuple(scope["graphics"]) != screen:
                return False
        if ui is None:
            return current == base
        return ui in (SHELL, SWITCHER) and self.ui_role(current, snapshot) == ui

    def wait_focus(self, side, ui=None):
        deadline = time.monotonic() + self.timeout
        stable = None
        while time.monotonic() < deadline:
            self.record.read()
            if self.focus(side, ui):
                if stable is None:
                    stable = time.monotonic_ns()
                elif time.monotonic_ns() - stable >= 25_000_000:
                    return stable
            else:
                stable = None
            time.sleep(0.006)
        raise RuntimeError(f"{self.phase}: expected stable focus on {side} / {ui or 'base'}")

    def batch(self, side, key, mods=(), ui=None):
        self.record.complete(self.timeout)
        guard_session(self.cfg, allow_xvfb=self.simulator is not None)
        codes = self.x.codes
        actions = [(codes[name], True) for name in mods]
        actions += [(codes[key], True), (codes[key], False)]
        actions += [(codes[name], False) for name in reversed(mods)]
        snapshot = self.snapshot()
        with self.x.grabbed():
            self.check_scope()
            self.verify_windows(snapshot)
            assert_condition(self.focus(side, ui, snapshot), "Guard rejected a changed keyboard or graphics target")
            assert_condition(not self.x.any_key_down(codes.values()), "Release fixture keys and modifiers before running the check")
            if ui is None:
                expected = actions if not mods else [item for item in actions if item[0] != codes[key]]
                self.record.expect(side, expected)
            self.x.errors.clear()
            sent_at = time.monotonic_ns()
            self.sent += 1
            self.x.inject(actions)
            if self.x.errors:
                raise RuntimeError(f"X11 rejected test batch: {self.x.errors}")
        return sent_at

    def probe(self, side):
        self.batch(side, f"probe-{side.lower()}")
        self.record.complete(self.timeout)
        self.probes += 1

    def run(self, switches):
        self.check_scope()
        self.verify_windows()
        side = next((side for side in self.fixtures if self.focus(side)), None)
        assert_condition(side is not None, "Activate test window A or B and close any system overlay before running")
        self.record.mark_start()
        self.record.complete(self.timeout)
        self.probe(side)
        for index in range(1, switches + 1):
            self.phase = f"switch {index}"
            other = "B" if side == "A" else "A"
            sent_at = self.batch(side, "left", ("ctrl", "alt"))
            focused = self.wait_focus(other)
            self.record.complete(self.timeout)
            self.switches.append((focused - sent_at) / 1_000_000)
            self.probe(other)
            side = other
        for label, ui, key, modifiers in (("switcher", SWITCHER, "tab", ("alt",)), ("sidebar", SHELL, "q", ("ctrl", "alt"))):
            self.phase = f"open {label}"
            sent_at = self.batch(side, key, modifiers)
            opened = self.wait_focus(side, ui)
            self.phase = f"close {label}"
            sent_back = self.batch(side, key, modifiers, ui=ui)
            returned = self.wait_focus(side)
            self.overlays[label] = {"open_ms": round((opened - sent_at) / 1_000_000, 3),
                                    "close_ms": round((returned - sent_back) / 1_000_000, 3)}
            self.probe(side)
        time.sleep(0.080)
        self.record.complete(self.timeout)

    def result(self, wanted, error=None):
        result = {"passed": error is None, "mode": self.cfg["kind"], "switches_requested": wanted,
                "switches_confirmed": len(self.switches), "round_trips_confirmed": len(self.switches) // 2,
                "focus_ms": describe(self.switches), "overlays": self.overlays,
                "probe_pairs": self.probes, "batches_sent": self.sent, "expected_events": self.record.counts(self.record.expected),
                "received_events": self.record.counts(self.record.seen), "phase": self.phase, "error": error}
        if self.self_checks:
            result["self_checks"] = self.self_checks
        return result

    def check_refusal(self):
        outside = self.x.create("Unowned fixture", "unowned", 0x333333, {"_NET_WM_PID": os.getpid()})
        try:
            try:
                self.verify_windows()
            except Refused:
                self.self_checks["refused_unowned_window"] = True
            else:
                raise RuntimeError("An unrelated mapped window did not close the test gate")
        finally:
            self.x.call("DestroyWindow", INT, (XID, outside))
            self.x.sync()


def trial(folder, cfg, switches, timeout, simulator=None, fixture_processes=()):
    fixtures = {side: load(folder / f"{side}.json") for side in ("A", "B")}
    x = X11(cfg["display"], xtest=True)
    run = Trial(x, folder, cfg, fixtures, timeout, simulator=simulator)
    try:
        if simulator is not None:
            run.check_refusal()
        run.run(switches)
        if simulator is not None:
            run.check_scope()
            for fixture in fixtures.values():
                x.request_close(fixture["window"])
            for proc in fixture_processes:
                assert_condition(proc.wait(timeout=2) == 0, "Fixture did not close through WM_DELETE_WINDOW", RuntimeError)
            run.self_checks["wm_delete"] = True
        print(json.dumps(run.result(switches), ensure_ascii=False, indent=2))
        return 0
    except (RuntimeError, OSError, ValueError) as error:
        print(json.dumps(run.result(switches, error=str(error)), ensure_ascii=False, indent=2))
        return 1 if run.sent else 2
    finally:
        x.close()


def prepare(arguments):
    cfg = session_for(arguments.session_pid)
    online(cfg)
    core_runtime = Path(cfg["heartbeat"]).parent
    folder, cfg = allocate(core_runtime, cfg)
    print(json.dumps({"directory": str(folder), "display": cfg["display"],
                      "desktop_entries": sorted(str(path) for path in folder.glob("*.desktop")),
                      "native_entries": [str(folder / f"native-{side}/run") for side in ("A", "B")]}, indent=2))
    return 0


def run(arguments):
    folder = private_directory(arguments.directory)
    cfg = load(folder / "session.json")
    guard_session(cfg, check_heartbeat=True)
    return trial(folder, cfg, arguments.switches, arguments.timeout)


def wait_records(folder, names, processes):
    end = time.monotonic() + 5
    while time.monotonic() < end:
        for proc in processes:
            assert_condition(proc.poll() is None, "A private Xvfb fixture stopped before registration")
        if all((folder / name).exists() for name in names):
            return
        time.sleep(0.006)
    raise RuntimeError("Private fixture registration timed out")


def simulate(arguments):
    folder = private_directory(arguments.directory)
    cfg = load(folder / "session.json")
    guard_session(cfg, allow_xvfb=True)
    assert_condition(cfg["kind"] == "xvfb" and os.getppid() == cfg["driver"], "Simulator is limited to this private Xvfb self-test")
    fixtures = {side: load(folder / f"{side}.json") for side in ("A", "B")}
    x = X11(cfg["display"])
    try:
        overlays = {role: x.create(label, label.lower(), 0x41515B,
                                  {UI_MARKER: role, "_NET_WM_PID": os.getpid()}, visible=False)
                    for role, label in ((SHELL, "Shell"), (SWITCHER, "Switcher"))}
        current, layer = "B", None

        def apply_focus():
            base = fixtures[current]["window"]
            for role, layer_window in overlays.items():
                x.call("MapRaised" if role == layer else "UnmapWindow", INT, (XID, layer_window))
            x.change(x.root, "GAMESCOPE_FOCUSED_WINDOW", base)
            x.change(x.root, "GAMESCOPE_FOCUSED_APP_GFX", cfg["app_ids"][current])
            x.call("SetInputFocus", INT, (XID, overlays.get(layer, base)), (INT, 2), (XID, 0))
            x.sync()

        x.grab_key("left", CONTROL | ALT)
        x.grab_key("q", CONTROL | ALT)
        x.grab_key("tab", ALT)
        apply_focus()
        save(folder / "simulator.json", {"pid": os.getpid()})
        while True:
            for event in x.events():
                if event.type != KEY_PRESS:
                    continue
                code = event.key.keycode
                modifiers = event.key.state & ~(LOCK | 16)
                if code == x.codes["left"] and modifiers == CONTROL | ALT and layer is None:
                    current = "A" if current == "B" else "B"
                elif code == x.codes["q"] and modifiers == CONTROL | ALT:
                    layer = None if layer == SHELL else SHELL
                elif code == x.codes["tab"] and modifiers == ALT:
                    layer = None if layer == SWITCHER else SWITCHER
                else:
                    continue
                apply_focus()
            select.select([x.fd], [], [])
    finally:
        x.close()


def self_test(arguments):
    with tempfile.TemporaryDirectory(prefix="wdeck-check-focus-selftest-") as temp:
        processes = []
        try:
            server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-nolisten", "tcp", "-screen", "0", "800x600x24"],
                                      stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            processes.append(server)
            ready, _, _ = select.select([server.stdout], [], [], 5)
            assert_condition(bool(ready), "Private Xvfb did not start; run in a writable X11 socket namespace")
            number = server.stdout.readline(24).strip()
            assert_condition(number.isdigit(), "Private Xvfb could not allocate its display")
            display = ":" + number.decode()
            env = dict(os.environ, DISPLAY=display)
            cfg = {"kind": "xvfb", "pid": server.pid, "start": process_stat(server.pid)[0], "display": display, "driver": os.getpid()}
            folder, cfg = allocate(Path(temp), cfg)
            fixtures = [subprocess.Popen([sys.executable, "-B", str(SCRIPT), "window", str(folder), side], env=env)
                        for side in ("A", "B")]
            processes.extend(fixtures)
            wait_records(folder, ["A.json", "B.json"], processes)
            simulator = subprocess.Popen([sys.executable, "-B", str(SCRIPT), "_simulate", str(folder)], env=env)
            processes.append(simulator)
            wait_records(folder, ["simulator.json"], processes)
            return trial(folder, cfg, arguments.switches, arguments.timeout, simulator=simulator, fixture_processes=fixtures)
        finally:
            for proc in reversed(processes):
                if proc.poll() is None:
                    proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=2)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    request = modes.add_parser("prepare", help="stage two wDeck desktop and native launch entries")
    request.add_argument("--session-pid", required=True, type=int)
    for name in ("window", "run", "_simulate"):
        command = modes.add_parser(name)
        command.add_argument("directory", type=Path)
        if name == "window":
            command.add_argument("side", choices=("A", "B"))
    modes.add_parser("self-test", help="check the tool on its own private Xvfb")
    for name in ("run", "self-test"):
        count = modes.choices[name].add_mutually_exclusive_group()
        count.add_argument("--switches", type=int)
        count.add_argument("--round-trips", type=int)
        modes.choices[name].add_argument("--timeout", type=float, default=10)
    arguments = parser.parse_args()
    try:
        if arguments.mode in ("run", "self-test"):
            if arguments.round_trips is not None:
                arguments.switches = 2 * arguments.round_trips
            if arguments.switches is None:
                arguments.switches = 100
            assert_condition(1 <= arguments.switches <= 500, "Switch count must be 1 to 500")
            assert_condition(0.5 <= arguments.timeout <= 20, "Timeout must be 0.5 to 20 seconds")
        action = {"prepare": prepare, "window": fixture, "run": run, "self-test": self_test, "_simulate": simulate}
        return action[arguments.mode](arguments) or 0
    except (OSError, RuntimeError, ValueError, KeyError) as error:
        print(f"wDeck focus check: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
