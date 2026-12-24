#!/usr/bin/env python3
"""A disposable X11 window that records focus, F6/F7, and selected mouse events."""

import argparse
import ctypes as c
import hashlib
import json
import os
import select
import subprocess
import sys
import time
from pathlib import Path

I, U, XID, PTR = c.c_int, c.c_uint, c.c_ulong, c.c_void_p
COMMON = [("type", I), ("serial", XID), ("send_event", I), ("display", PTR), ("window", XID)]
INPUT = COMMON + [
    ("root", XID), ("subwindow", XID), ("time", XID), ("x", I), ("y", I), ("x_root", I),
    ("y_root", I), ("state", U), ("code", U), ("same_screen", I),
]


class InputEvent(c.Structure):
    _fields_ = INPUT


class MessageData(c.Union):
    _fields_ = [("bytes", c.c_char * 20), ("shorts", c.c_short * 10), ("words", c.c_long * 5)]


class ClientMessage(c.Structure):
    _fields_ = COMMON + [("message_type", XID), ("format", I), ("data", MessageData)]


class Event(c.Union):
    _fields_ = [("type", I), ("input", InputEvent), ("message", ClientMessage), ("pad", c.c_long * 24)]


class ClassHint(c.Structure):
    _fields_ = [("resource_name", c.c_char_p), ("resource_class", c.c_char_p)]


MARKER = b"WDECK-FIXTURE-1\n"
KEYS = {"f6": 0xFFC3, "f7": 0xFFC4}


def paths(root):
    root = root.resolve(strict=True)
    marker = root / "wdeck-fixture.marker"
    if marker.is_symlink() or marker.read_bytes() != MARKER:
        raise SystemExit("Run the fixture only in a disposable directory with the fixture marker.")
    return root


def record(root, result):
    temporary = root / f".x11-result-{os.getpid()}.tmp"
    target = root / "x11-result.json"
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, ensure_ascii=True, indent=2)
        stream.write("\n")
    temporary.replace(target)


class Display:
    def __init__(self):
        self.lib = c.CDLL("libX11.so.6")
        self.display = self.bind("OpenDisplay", PTR, c.c_char_p)(None)
        if not self.display:
            raise SystemExit("No X11 display is available.")
        self.root = self.bind("DefaultRootWindow", XID, PTR)(self.display)
        self.pending = self.bind("Pending", I, PTR)
        self.next = self.bind("NextEvent", I, PTR, c.POINTER(Event))
        self.flush = self.bind("Flush", I, PTR)
        self.get_focus = self.bind("GetInputFocus", I, PTR, c.POINTER(XID), c.POINTER(I))
        self.fd = self.bind("ConnectionNumber", I, PTR)(self.display)

    def bind(self, name, result, *args):
        fn = getattr(self.lib, "X" + name)
        fn.restype = result
        fn.argtypes = args
        return fn

    def atom(self, name):
        return self.bind("InternAtom", XID, PTR, c.c_char_p, I)(
            self.display, name.encode("ascii"), 0,
        )

    def focused(self, window):
        focus, revert = XID(), I()
        self.get_focus(self.display, c.byref(focus), c.byref(revert))
        return focus.value == window

    def change(self, window, name, kind, width, data, count):
        self.bind("ChangeProperty", I, PTR, XID, XID, XID, I, I, PTR, I)(
            self.display, window, self.atom(name), self.atom(kind), width, 0,
            c.cast(data, PTR), count,
        )

    def window(self, role, app_id):
        background = 0x1A442E if role == "bottom" else 0x1C2740
        w = self.bind("CreateSimpleWindow", XID, PTR, XID, I, I, U, U, U, XID, XID)(
            self.display, self.root, 24, 24, 720, 430, 0, 0, background,
        )
        self.bind("StoreName", I, PTR, XID, c.c_char_p)(
            self.display, w, f"wDeck Fixture {role}".encode("ascii"),
        )
        title = f"wDeck Fixture {role} — 日本語".encode()
        self.change(w, "_NET_WM_NAME", "UTF8_STRING", 8, c.create_string_buffer(title), len(title))
        self.change(w, "_NET_WM_PID", "CARDINAL", 32, (XID * 1)(os.getpid()), 1)
        self.change(w, "STEAM_GAME", "CARDINAL", 32, (XID * 1)(app_id), 1)
        hint = ClassHint(b"wdeck-fixture", b"wDeckFixture")
        self.bind("SetClassHint", I, PTR, XID, c.POINTER(ClassHint))(self.display, w, c.byref(hint))
        self.delete = self.atom("WM_DELETE_WINDOW")
        self.protocols = self.atom("WM_PROTOCOLS")
        self.bind("SetWMProtocols", I, PTR, XID, c.POINTER(XID), I)(
            self.display, w, (XID * 1)(self.delete), 1,
        )
        mask = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 6) | (1 << 15) | (1 << 21)
        self.bind("SelectInput", I, PTR, XID, c.c_long)(self.display, w, mask)
        self.bind("MapRaised", I, PTR, XID)(self.display, w)
        self.bind("Sync", I, PTR, I)(self.display, 0)
        return w

    def draw(self, window, role):
        gc = self.bind("CreateGC", PTR, PTR, XID, XID, PTR)(self.display, window, 0, None)
        self.bind("SetForeground", I, PTR, PTR, XID)(self.display, gc, 0xE8F1EA)
        lines = (f"wDeck {role} fixture", "F6/F7 and left click counters", "Close by WM_DELETE_WINDOW")
        for index, line in enumerate(lines):
            encoded = line.encode("ascii")
            self.bind("DrawString", I, PTR, XID, PTR, I, I, c.c_char_p, I)(
                self.display, window, gc, 28, 32 + index * 21, encoded, len(encoded),
            )
        self.bind("FreeGC", I, PTR, PTR)(self.display, gc)
        self.flush(self.display)


def window(root, role, app_id, lifetime):
    display = Display()
    xid = display.window(role, app_id)
    keysym = display.bind("KeysymToKeycode", c.c_ubyte, PTR, XID)
    allowed = {keysym(display.display, value): name for name, value in KEYS.items()}
    token = os.environ.get("WDECK_GAME_RUN_ID", os.environ.get("WDECK_APP_RUN_ID", ""))
    result = {
        "phase": "ready", "role": role, "pid": os.getpid(), "pgid": os.getpgrp(),
        "session": os.getsid(0), "xid": xid, "app_id": app_id,
        "run_token_sha256": hashlib.sha256(token.encode()).hexdigest() if token else None,
        "f6_down": 0, "f6_up": 0, "f7_down": 0, "f7_up": 0,
        "left_down": 0, "left_up": 0, "right_down": 0, "right_up": 0,
        "motion": 0, "wheel_up": 0, "wheel_down": 0, "normal_close": False,
        "focus_in": 0, "focus_out": 0, "keyboard_focused": display.focused(xid),
    }
    record(root, result)
    deadline = time.monotonic() + lifetime
    while time.monotonic() < deadline and not result["normal_close"]:
        if not display.pending(display.display):
            select.select([display.fd], [], [], 0.1)
        changed = False
        for _ in range(1024):
            if not display.pending(display.display):
                break
            event = Event()
            display.next(display.display, c.byref(event))
            field = None
            if event.type in (2, 3) and event.input.code in allowed:
                field = allowed[event.input.code] + ("_down" if event.type == 2 else "_up")
            elif event.type in (4, 5) and event.input.code in (1, 3):
                button = "left" if event.input.code == 1 else "right"
                field = button + ("_down" if event.type == 4 else "_up")
            elif event.type == 4 and event.input.code in (4, 5):
                field = "wheel_up" if event.input.code == 4 else "wheel_down"
            elif event.type == 6:
                field = "motion"
            elif event.type in (9, 10):
                field = "focus_in" if event.type == 9 else "focus_out"
            elif event.type == 12:
                display.draw(xid, role)
            elif (event.type == 33 and event.message.window == xid and event.message.format == 32
                  and event.message.message_type == display.protocols
                  and event.message.data.words[0] == display.delete):
                result["normal_close"] = True
                break
            if field:
                result[field] += 1
                changed = True
        if changed and not result["normal_close"]:
            result["keyboard_focused"] = display.focused(xid)
            record(root, result)
    result["keyboard_focused"] = display.focused(xid)
    result["phase"] = "closed" if result["normal_close"] else "timeout"
    record(root, result)
    display.bind("DestroyWindow", I, PTR, XID)(display.display, xid)
    display.bind("CloseDisplay", I, PTR)(display.display)
    return 0 if result["normal_close"] else 2


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path.cwd())
    parser.add_argument("--role", choices=("main", "bottom"), default="main")
    parser.add_argument("--app-id", type=int, default=424011)
    parser.add_argument("--lifetime", type=int, default=180)
    parser.add_argument("--launcher", action="store_true")
    config = parser.parse_args()
    if not (1 <= config.app_id <= 0xFFFFFFFF and 5 <= config.lifetime <= 3600):
        parser.error("invalid app ID or lifetime")
    root = paths(config.directory)
    if config.launcher:
        subprocess.Popen(
            [sys.executable, "-B", __file__, "--directory", str(root), "--role", config.role,
             "--app-id", str(config.app_id), "--lifetime", str(config.lifetime)],
            start_new_session=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    else:
        raise SystemExit(window(root, config.role, config.app_id, config.lifetime))
