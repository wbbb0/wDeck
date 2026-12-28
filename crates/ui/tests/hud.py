#!/usr/bin/env python3
"""WD_ISOLATED=1 xvfb-run -a python3 -B crates/ui/tests/hud.py target/debug"""
import ctypes
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

from PIL import ImageChops, ImageGrab

TOOLS = Path(__file__).resolve().parents[3] / "tools"
nested = runpy.run_path(str(TOOLS / "test-nested-sidebar.py"))
client, send, expect, card, xd = (
    nested[name] for name in ("client", "send", "expect", "card", "xd")
)


def hud(layout="horizontal", dock="top_left", fps=600, keyboard=None):
    return {"Hud": dict(layout=layout, items=["fps", "gpu", "battery"], dock=dock, keyboard=keyboard,
                        sample=dict(fps_tenths=fps, gpu_percent=0, frame_us=16667,
                                    intervals_us=[17021, 15542, 19001, 16910]))}


def shot(link, serial, generation=2):
    # A passive update cannot emit an action or change the input generation.
    send(link, {"Ping": serial})
    expect(link, {"Pong": serial}, generation)
    time.sleep(.25)
    return ImageGrab.grab().convert("RGB")


def difference(a, b):
    return ImageChops.difference(a, b).getbbox()


def shell(binary, tmp):
    display = runpy.run_path(str(TOOLS / "fixtures/x11_window.py"))["Display"]()
    try:
        target = display.window("hud-target", 1337)
        with client(binary, "shell", tmp) as (link, _):
            send(link, {"Activation": dict(generation=2, active=False, visible=True, task="home")})
            xd("windowfocus", "--sync", target)
            blank = shot(link, 1)
            unit = min(blank.width / 960, blank.height / 536)
            send(link, hud())
            first = shot(link, 2)
            bounds = difference(blank, first)
            assert bounds and max(bounds[:2]) < 12 * unit, bounds
            # Same layout and sample. An alpha-only change still repaints,
            # while readable text survives a fully transparent backdrop.
            panel = hud()
            panel["Hud"]["transparency"] = 10
            send(link, panel)
            assert not difference(first, shot(link, 26))
            panel["Hud"]["transparency"] = 100
            send(link, panel)
            clear = shot(link, 27)
            assert difference(first, clear) and difference(blank, clear)
            panel["Hud"]["transparency"] = 0
            send(link, panel)
            assert difference(clear, shot(link, 28))
            send(link, hud(fps=0))
            zero = shot(link, 3)
            send(link, hud(fps=None))
            missing = shot(link, 4)
            assert difference(first, zero) and difference(zero, missing)
            send(link, hud("compact"))
            compact = difference(blank, shot(link, 5))
            send(link, hud("vertical"))
            vertical = difference(blank, shot(link, 6))
            assert compact and vertical and bounds[3] < compact[3] < vertical[3]
            # Above the trace, the plot and the margin must use one background.
            # A second half-opaque layer in the plot would leave only 25% visible.
            graph = hud("vertical")
            x, y = vertical[:2]
            plot = (x + round(40 * unit), y + round(32 * unit))
            margin = (x + round(6 * unit), plot[1])
            colors = []
            for serial, transparency in enumerate((50, 0, 100), 29):
                graph["Hud"]["transparency"] = transparency
                send(link, graph)
                image = shot(link, serial)
                colors.append(image.getpixel(plot))
                assert colors[-1] == image.getpixel(margin), (transparency, colors[-1], image.getpixel(margin))
            half, opaque, clear = colors
            assert opaque != clear and clear == blank.getpixel(plot), colors
            assert all(abs(a + b - 2 * c) <= 2 for a, b, c in zip(opaque, clear, half)), colors
            send(link, hud())
            send(link, {"VolumeIndicator": dict(percent=50, muted=False)})
            moved = shot(link, 7)
            send(link, {"Hud": None})
            volume = shot(link, 8)
            shifted = difference(volume, moved)
            assert shifted and shifted[1] > 62 * unit, shifted
            send(link, hud())
            send(link, {"VolumeIndicator": None})
            assert not difference(first, shot(link, 9))
            send(link, hud(dock="bottom_right"))
            bottom = shot(link, 10)
            # A built-in editor in another process only publishes its occupied
            # edge. It must not open a second keyboard on the passive host.
            send(link, hud(dock="bottom_right", keyboard="bottom"))
            remote = difference(blank, shot(link, 20))
            assert remote and remote[3] < blank.height / 2, remote
            send(link, hud(dock="bottom_right", keyboard="top"))
            assert not difference(bottom, shot(link, 21))
            send(link, hud(keyboard="top"))
            remote = difference(blank, shot(link, 22))
            assert remote and remote[1] > blank.height / 2, remote
            send(link, hud())
            assert not difference(first, shot(link, 23))
            send(link, hud(dock="bottom_right"))
            send(link, {"TouchKeyboard": dict(token=8)})
            moved = shot(link, 11)
            send(link, {"Hud": None})
            keyboard = shot(link, 12)
            shifted = difference(keyboard, moved)
            assert shifted and shifted[3] < keyboard.height / 2, shifted
            send(link, hud(dock="bottom_right"))
            send(link, {"TouchKeyboard": dict(token=0)})
            assert not difference(bottom, shot(link, 13))
            send(link, {"Hud": None})
            assert not difference(blank, shot(link, 14))
            assert display.focused(target), "the passive host took X11 focus"
    finally:
        display.bind("CloseDisplay", ctypes.c_int, ctypes.c_void_p)(display.display)


def switcher(binary, tmp):
    with client(binary, "switcher", tmp) as (link, window):
        cards = [card(0), card(1)]
        send(link, {"Tasks": cards})
        send(link, {"Navigate": "right"})
        time.sleep(.4)
        original = shot(link, 15, 1)
        send(link, hud())
        overlay = shot(link, 16, 1)
        changed = difference(original, overlay)
        unit = min(original.width / 960, original.height / 536)
        assert changed and changed[1] > 51 * unit, changed
        send(link, hud(keyboard="top"))
        moved = difference(original, shot(link, 24, 1))
        assert moved and moved[1] > original.height / 2, moved
        send(link, hud(keyboard="bottom"))
        assert not difference(overlay, shot(link, 25, 1))
        send(link, hud(fps=123))
        assert difference(overlay, shot(link, 17, 1))
        send(link, {"Hud": None})
        assert not difference(original, shot(link, 18, 1))
        assert int(xd("getwindowfocus")) == window
        send(link, {"Navigate": "a"})
        expect(link, {"Switch": {"id": cards[1]["id"]}}, 1)


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display.")
    binaries = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="wdeck-hud-") as root:
        shell(binaries / "wdeck-shell", Path(root))
        switcher(binaries / "wdeck-switcher", Path(root))
    print("HUD updates, layout, avoidance, focus, clear and task selection passed")
