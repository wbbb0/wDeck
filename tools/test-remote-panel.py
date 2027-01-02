#!/usr/bin/env python3
"""Exercise remote input grants in both sidebar hosts and standalone Settings."""
import argparse
import json
from pathlib import Path
import runpy
import tempfile
import time

from PIL import ImageGrab

smoke = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
client, read, send, expect = (
    smoke[name] for name in ("client", "read", "send", "expect_page_field")
)


def navigate(link, *buttons):
    for button in buttons:
        send(link, {"Navigate": button})


def command(link, expected):
    request = read(link)
    assert request["command"] == expected, (expected, request)


def waiting(link, value):
    command(link, {"RemoteWaiting": {"revision": 2, "waiting": value}})


def shot(output, name):
    time.sleep(.35)
    frame = ImageGrab.grab().convert("RGB")
    assert frame.size == (1280, 720)
    if output:
        frame.save(output / (name + ".png"))
    return frame


def exercise(app, pages, output, tmp):
    for role in ("shell", "switcher"):
        with client(app.with_name("wdeck-" + role), role, tmp) as (link, _):
            link.settimeout(5)
            if role == "switcher":
                send(link, {"Activation": dict(task=role, generation=2, active=True,
                                                visible=True, sidebar=True)})
            send(link, {"Tabs": {"tab": "controls"}})
            send(link, {"Theme": {"reduced": True}})
            send(link, {"Page": dict(pages["grid"], revision=1)})
            navigate(link, "a")
            command(link, {"Details": {"revision": 1, "key": "quick.remote"}})
            send(link, {"Page": dict(pages["detail"], revision=2)})
            if role == "shell":
                waiting(link, True)
            shot(output, role + "-dark")
            navigate(link, "y")
            if role == "shell":
                waiting(link, False)
            expect(link, 2, "quick.remote", "false")
            navigate(link, "down", "a", "down", "a")
            expect(link, 2, "remote.network", "45-1")
            send(link, {"Theme": {"light": True, "reduced": True}})
            send(link, {"Page": dict(pages["detail"], revision=3)})
            shot(output, role + "-light")
            navigate(link, "a", "b", "b")
            command(link, "Back")
            send(link, {"Page": dict(pages["grid"], revision=4)})
            navigate(link, "y")
            expect(link, 4, "quick.remote", "false")

    with client(app, "shell", tmp, page=dict(pages["popup"], revision=2)) as (link, _):
        link.settimeout(5)
        waiting(link, True)
        shot(output, "popup-dark")
        navigate(link, "down")
        waiting(link, False)
        send(link, {"Theme": {"light": True, "reduced": True}})
        shot(output, "popup-light")
        navigate(link, "y")
        expect(link, 2, "remote.close")
        navigate(link, "b")
        command(link, "Back")

    # A speed edit made while waiting for a URL must not be lost on bind.
    starting = dict(pages["popup"], revision=1)
    starting["fields"] = [dict(f, value="") if f["key"] == "remote.address" else f
                          for f in starting["fields"] if f["key"] not in ("remote.network", "remote.refresh")]
    with client(app, "shell", tmp, page=starting) as (link, _):
        link.settimeout(5)
        navigate(link, "down", "a", "down")
        send(link, {"Page": dict(pages["popup"], revision=2)})
        navigate(link, "a")
        expect(link, 2, "remote.speed", "2")
        navigate(link, "b")
        command(link, "Back")

    settings = dict(pages["settings"], revision=10)
    with client(app.with_name("wdeck-home"), {"app": "settings"}, tmp, page=settings) as (link, _):
        shot(output, "settings-dark")
        send(link, {"Theme": {"light": True, "reduced": True}})
        shot(output, "settings-light")
        smoke["xd"]("mousemove", 1180, 130, "click", 1)
        expect(link, 10, "remote.enable", "false")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("shell", type=Path)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        exercise(args.shell.resolve(), json.loads(args.fixture.read_text()), args.output, Path(directory))
    print("Remote input panel checks passed")
