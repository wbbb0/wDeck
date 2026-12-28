#!/usr/bin/env python3
"""Exercise wdeck-shell --bottom on an isolated X server and capture both layers."""
import argparse
import os
from pathlib import Path
import runpy
import socket
import subprocess
import tempfile
import time

from PIL import ImageGrab

helpers = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
read, send, xd = (helpers[name] for name in ("read", "send", "xd"))
CONTACT = {"Contacts": 1}
RELEASE = {"Contacts": 0}


def legacy_key_events(*codes):
    return ([{"Key": {"code": code, "down": True}} for code in codes] +
            [{"Key": {"code": code, "down": False}} for code in reversed(codes)])


def chord(code, token=0, ctrl=False, alt=False, shift=False):
    return {"EditorKey": dict(token=token, code=code, ctrl=ctrl, alt=alt, shift=shift)}


class Test:
    def __init__(self, link, win, output):
        self.link = link
        self.output = output
        self.challenge = 0
        self.generation = 1
        self.sequence = None
        geometry = dict(line.split("=", 1) for line in
                        xd("getwindowgeometry", "--shell", win).splitlines() if "=" in line)
        self.width = int(geometry["WIDTH"])
        self.height = int(geometry["HEIGHT"])
        assert (self.width, self.height) in [(1024, 768), (1280, 720), (1920, 1080)], geometry
        self.scale = min(self.width / 960, self.height / 536)

    def exchange(self, expected):
        time.sleep(0.08)
        self.challenge += 1
        send(self.link, {"Ping": self.challenge})
        events = []
        while True:
            request = read(self.link)
            command = request["command"]
            if command == {"Pong": self.challenge}:
                break
            assert request["generation"] == self.generation, request
            if "BottomOverride" in command or "BottomSurface" in command:
                events.append(command)
                continue
            event = command["Bottom"]["event"]
            sequence = command["Bottom"]["sequence"]
            if event == CONTACT:
                assert self.sequence is None, request
                self.sequence = sequence
            assert self.sequence == sequence, request
            if event == RELEASE:
                self.sequence = None
            events.append(event)
        assert events == expected, (expected, events)

    def activation(self):
        send(self.link, {"Activation": {"generation": self.generation, "active": True,
                                        "visible": True, "task": "bottom"}})
        self.exchange([])

    def brightness(self, lit, held_events=None):
        send(self.link, {"Bottom": {"lit": lit, "timeout": 60}})
        self.exchange([] if held_events is None else held_events)

    def at(self, unit, row):
        margin = 24 * self.scale
        top = 80 * self.scale
        return (round(margin + (self.width - 2 * margin) * unit / 15),
                round(top + (self.height - top - 16 * self.scale) * (row + 0.46) / 5))

    def click(self, point, expected):
        xd("mousemove", *point, "click", 1)
        self.exchange(expected)

    def tab(self, index, was_pad=False, override=None):
        width = self.width - (48 + (0 if was_pad else 157)) * self.scale
        gap = 10 * self.scale
        button = (width - 2 * gap) / 3
        x = round(24 * self.scale + (button + gap) * index + button / 2)
        events = [] if override is None else [{"BottomOverride": {"token": override}}]
        self.click((x, round(39 * self.scale)),
                   [*events, {"BottomSurface": {"keyboard": index != 0}}, CONTACT, RELEASE])

    def target(self, token, editor=True, show=True, expected=None):
        send(self.link, {"BottomKeyboard": dict(token=token, editor=editor, show=show)})
        self.exchange([] if expected is None else expected)

    def key(self, unit, row, code=None, **modifiers):
        events = [] if code is None else [chord(code, **modifiers)]
        self.click(self.at(unit, row), [CONTACT, *events, RELEASE])

    def shot(self, name, dark=False):
        frame = ImageGrab.grab().convert("RGB")
        assert frame.size == (self.width, self.height)
        assert (frame.getbbox() is None) == dark, name
        if self.output is not None:
            frame.save(self.output / f"{self.width}x{self.height}-{name}.png")

    def exercise(self):
        self.activation()
        self.brightness(True)
        self.tab(1, was_pad=True)
        self.shot("qwerty")
        first = self.at(2, 1)
        xd("mousemove", *first, "mousedown", 1)
        self.exchange([CONTACT])
        xd("mouseup", 1)
        self.exchange([chord("q"), RELEASE])

        self.key(13.4, 0, "backspace")
        self.key(0.6, 1, "tab")
        self.key(14.1, 2, "enter")
        self.key(5.0, 4, "space")
        self.key(11.6, 4, "left")
        self.key(13.0, 3, "up")
        self.key(14.3, 3, "delete")
        self.key(13.0, 4, "down")
        self.key(14.3, 4, "right")
        self.key(14.1, 1, "backslash")
        self.key(1.1, 3)
        self.shot("shift")
        self.key(11.5, 0, "minus", shift=True)
        self.key(11.5, 0, "minus")

        self.key(1.1, 3)
        self.key(0.6, 4)
        self.key(2.0, 4)
        self.shot("modifiers")
        self.key(1.5, 0, "num1", ctrl=True, alt=True, shift=True)
        self.key(2.2, 2, "a")
        self.key(1.1, 3)
        self.click((self.width - round(92 * self.scale), round(39 * self.scale)), [CONTACT, RELEASE])
        self.key(1.5, 0, "num1")

        xd("mousemove", *first, "mousedown", 1, "mousemove", *self.at(3, 1),
           "sleep", 0.08, "mousemove", *first, "mouseup", 1)
        self.exchange([CONTACT, RELEASE])
        self.key(2.2, 2, "a")

        self.key(1.1, 3)
        xd("mousemove", *first, "mousedown", 1)
        self.exchange([CONTACT])
        self.generation += 1
        self.sequence = None  # Focus cleanup belongs to the real session.
        self.activation()
        xd("mouseup", 1)
        self.exchange([])
        self.key(2.2, 2, "a")

        self.key(1.1, 3)
        xd("mousemove", *first, "mousedown", 1)
        self.exchange([CONTACT])
        self.brightness(False, [RELEASE])
        self.shot("dark", dark=True)
        xd("mouseup", 1)
        self.exchange([])
        xd("mousemove", *first, "mousedown", 1)
        self.exchange([CONTACT])
        self.brightness(True)
        self.target(30, show=False)  # A new grant must not finish the wake contact.
        self.shot("wake-held", dark=True)
        xd("mouseup", 1)
        self.exchange([RELEASE])
        self.target(0, editor=False, show=False)
        self.key(2.2, 2, "a")

        self.key(0.6, 4)
        self.tab(2)
        self.shot("functions")
        for index in range(12):
            self.key(0.55 + index * 1.2 + index // 4 * 0.3, 0, f"f{index + 1}")
        self.key(10.0, 1, "insert")
        self.key(12.0, 1, "home")
        self.key(14.0, 2, "page_down")
        self.key(12.0, 3, "up")
        send(self.link, {"Theme": {"light": True, "accent": 4}})
        self.exchange([])
        self.shot("functions-light")
        self.tab(1)
        self.shot("qwerty-light")
        self.tab(0)
        pad_click = [CONTACT, {"Mouse": {"button": 1, "down": True}},
                     {"Mouse": {"button": 1, "down": False}}, RELEASE]
        self.click(self.at(2, 4), pad_click)

        self.target(41, editor=False)
        self.key(1.1, 3)
        self.key(0.6, 4)
        self.key(1.5, 0, "num1", token=41, shift=True, ctrl=True)
        self.key(0.6, 4)
        xd("mousemove", *first, "mousedown", 1)
        self.exchange([CONTACT])
        self.target(42, expected=[RELEASE])
        xd("mouseup", 1)
        self.exchange([])
        self.key(2, 1, "q", token=42)
        self.target(0, editor=False, show=False)
        self.click(self.at(2, 4), pad_click)

        self.target(43, editor=False)
        self.tab(2, override=43)
        self.key(.55, 0, "f1", token=43)
        self.target(43, editor=False)  # Retain the user's surface.
        self.key(.55, 0, "f1", token=43)
        # A new grant can cross the previous target's override in flight.
        self.target(44)
        self.key(.55, 0, "f1", token=44)
        self.target(44, show=False)  # Manual keyboard can serve an editor.
        self.key(.55, 0, "f1", token=44)
        self.target(0, editor=False, show=False)
        self.key(.55, 0, "f1")
        self.tab(0)
        self.click(self.at(2, 4), pad_click)

        self.tab(1, was_pad=True)
        send(self.link, {"Status": {"keyboard_routing": False}})
        self.exchange([])
        self.key(1.1, 3)
        self.click(first, [CONTACT, *legacy_key_events("shift", "q"), RELEASE])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("shell", type=Path)
    parser.add_argument("--screenshots", type=Path)
    args = parser.parse_args()
    if args.screenshots is not None:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-bottom-test-") as work:
        link, child = socket.socketpair()
        with link, child, subprocess.Popen([args.shell.resolve(), "--bottom"], stdin=child,
                                           env=dict(os.environ, WDECK_PIPE="stdin"), cwd=work) as process:
            child.close()
            link.settimeout(4)
            try:
                send(link, {"Hello": {"role": "bottom", "theme": {}, "status": {"keyboard_routing": True}}})
                win = read(link)["command"]["Online"]["window"]
                xd("windowmap", "--sync", win)
                xd("windowfocus", "--sync", win)
                test = Test(link, win, args.screenshots)
                test.exercise()
                print(f"{test.width}x{test.height} touch keyboard protocol checks passed")
            finally:
                try:
                    xd("mouseup", 1)
                    send(link, "Exit")
                    process.wait(timeout=4)
                finally:
                    if process.poll() is None:
                        process.kill()


if __name__ == "__main__":
    main()
