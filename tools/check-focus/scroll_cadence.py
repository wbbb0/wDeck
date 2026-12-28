"""Measure a 1080p Files list in a managed trial. Start on row 2 of a full page."""
import ctypes as c
import os
from pathlib import Path
import re
import subprocess
import threading
import time

from present import Feedback
from focus_check import online
from ui_check import INT, PTR, UINT, XID, X11, check, diagnostic, input_window, key


def now():
    return time.monotonic_ns() / 1e6


def wait(until):
    time.sleep(max(0, until - now()) / 1000)


def drag(x, info, window):
    snapshot = online(info)
    move = x.xtest.XTestFakeMotionEvent
    move.argtypes = [PTR, INT, INT, INT, XID]
    button = x.xtest.XTestFakeButtonEvent
    button.argtypes = [PTR, UINT, INT, XID]
    with x.grabbed():
        check(input_window(x, info, "files", snapshot) == window, "focus changed")
        check(move(x.display, -1, 850, 893, 0), "motion failed")
        x.sync()
        root, child = XID(), XID()
        args = [root, child, INT(), INT(), INT(), INT(), UINT()]
        x.call("QueryPointer", INT, (XID, x.root), *((c.POINTER(type(i)), c.byref(i)) for i in args))
        check(child.value == window, "unexpected pointer recipient")
        check(button(x.display, 1, 1, 0), "press failed")
    start = now()
    try:
        for n in range(1, 41):
            wait(start + n * 1000 / 120)
            current = online(info)
            with x.grabbed():
                check(input_window(x, info, "files", current) == window and
                      current["scope"]["generation"] == snapshot["scope"]["generation"], "focus changed")
                check(move(x.display, -1, 850, 893 - 15 * n, 0), "motion failed")
                x.sync()
    finally:
        button(x.display, 1, 0, 0)
        x.sync()
    return start, now()


def report(segments, frames, renders, movements):
    for phase in ("focus", "drag", "fling"):
        intervals = [(a, b) for name, a, b in segments if name == phase]
        duration = sum(b - a for a, b in intervals) / 1000

        def counts(events):
            return [sum(a <= ts <= b for ts in events) for a, b in intervals]

        presented = counts(frames)
        updates = counts(movements[phase]) if phase in movements else []
        print(phase, "feedback/s", round(sum(presented) / duration, 1),
              "renders/s", round(sum(counts(renders)) / duration, 1))
        if updates:
            print("position changes/s", round(sum(updates) / duration, 1), "counts", updates)


def main():
    info = diagnostic()
    x = X11(info["display"], xtest=True)
    window = input_window(x, info, "files", online(info))
    attrs = x.attrs(window)
    check((attrs.width, attrs.height) == (1920, 1080), "expected a 1080p trial")
    pid = x.word(window, "_NET_WM_PID")
    env = Path("/proc", str(info["pid"]), "environ").read_bytes().split(b"\0")
    os.environ["WAYLAND_DISPLAY"] = next(s.split(b"=", 1)[1].decode() for s in env
                                         if s.startswith(b"GAMESCOPE_WAYLAND_DISPLAY="))
    ctrl = Feedback()
    frames, segments, errors = [], [], []
    done = threading.Event()

    def watch():
        try:
            while not done.is_set():
                ctrl.next_ms(902612)
                frames.append(now())
        except (TimeoutError, EOFError, OSError, ValueError, RuntimeError) as exc:
            if not done.is_set():
                errors.append(str(exc))

    since = int(time.time()) - 1
    watcher = threading.Thread(target=watch, daemon=True)
    watcher.start()
    try:
        for n in range(8):
            start = now()
            key(x, info, "files", "Down" if n % 2 == 0 else "Up")
            segments.append(("focus", start + 32, start + 126))
            wait(start + 202)
        for _ in range(10):
            start, stop = drag(x, info, window)
            segments.extend([("drag", start + 48, stop - 10), ("fling", stop + 48, stop + 240)])
            wait(stop + 790)
    finally:
        done.set()
        watcher.join(2.5)
        ctrl.close()
    check(not watcher.is_alive() and not errors, f"frame feedback failed {errors}")
    data = subprocess.check_output(["journalctl", "--user", "-o", "cat", "--no-pager",
                                    "--since", f"@{since}", f"_PID={pid}"], timeout=8)

    def events(label):
        return [int(t) / 1000 for t in re.findall(rb"timing files " + label + rb"\s+(\d+)", data)]

    check(frames and events(b"render"), "missing frame feedback or diagnostic log")
    report(segments, frames, events(b"render"), {"drag": events(b"movement"), "fling": events(b"fling")})


if __name__ == "__main__":
    main()
