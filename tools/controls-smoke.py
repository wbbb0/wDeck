#!/usr/bin/env python3
"""Exercise real import and sidebar controls on an isolated Xvfb server.

Run with a 1280x720 Xvfb screen and pass the wdeck-import and wdeck-shell binaries.
"""

import argparse
import importlib.util
from pathlib import Path
import tempfile
import time

from PIL import ImageGrab


def load_smoke_helpers():
    spec = importlib.util.spec_from_file_location(
        "ui_smoke", Path(__file__).with_name("ui-smoke.py")
    )
    helpers = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(helpers)
    return helpers


smoke = load_smoke_helpers()


def expect(link, expected):
    request = smoke.read(link)
    assert request["command"] == expected, (expected, request["command"])
    return request["seq"]


def ping(link, serial):
    smoke.send(link, {"Ping": serial})
    expect(link, {"Pong": serial})


def show(link, page):
    smoke.send(link, {"Page": page})
    ping(link, page["revision"])
    time.sleep(0.2)


def navigate(link, key):
    smoke.send(link, {"Navigate": key})


def expect_field(link, revision, key, value):
    expect(link, {"Field": dict(revision=revision, key=key, value=value)})


def exercise_import(app, temporary):
    with smoke.client(app, "import", temporary) as (link, _):
        link.settimeout(4)
        page = smoke.quick_page(1, 70, 30, 0, "import:fixture", "brightness")["Page"]
        _, light, other = page["fields"][:3]
        previous = dict(
            other,
            key="previous",
            label="Previous",
            control="Action",
            footer={"nav": "x", "emphasis": "Normal"},
        )
        light["default_value"] = "35"
        page.update(style="List", fields=[light, other, previous])
        show(link, page)

        navigate(link, "x")
        expect_field(link, 1, "brightness", "35")
        navigate(link, "x")
        ping(link, 11)
        smoke.xd("mousemove", 273, 690, "click", 1)
        expect_field(link, 1, "previous", "")
        navigate(link, "down")
        navigate(link, "x")
        expect_field(link, 1, "previous", "")

        disabled = dict(light, disabled=True)
        show(link, dict(page, revision=2, fields=[disabled, other, previous]))
        navigate(link, "x")
        expect_field(link, 2, "previous", "")
        hidden = dict(previous, footer=dict(previous["footer"], show_hint=False))
        show(link, dict(page, revision=3, fields=[other, hidden], cursor="wifi"))
        navigate(link, "x")
        expect_field(link, 3, "previous", "")

        show(link, dict(page, revision=4))
        smoke.xd("keydown", "space")
        try:
            expect_field(link, 4, "brightness", "35")
            time.sleep(0.35)
        finally:
            smoke.xd("keyup", "space")
        ping(link, 14)
        print("X reset, alternate touch action, hidden shortcut, and held Space passed")

        confirm = dict(
            other,
            key="go",
            label="Confirm",
            control="Action",
            footer={"nav": "y", "emphasis": "Primary"},
        )
        modal = dict(
            page, revision=6, style="Confirm", fields=[confirm], cursor="",
            title="Replace this file?", note="The existing file will be overwritten.",
        )
        show(link, modal)
        active = ImageGrab.grab().convert("RGB")
        smoke.xd("mousemove", 775, 432, "click", 1)
        expect_field(link, 6, "go", "")
        smoke.send(link, {"Page": page})
        ping(link, 61)
        smoke.xd("click", 1)
        ping(link, 62)
        time.sleep(0.16)
        gone = ImageGrab.grab().convert("RGB")
        box = (390, 280, 800, 480)
        assert active.crop(box).tobytes() != gone.crop(box).tobytes()
        print("Confirmation input and exit passed")

        overflow = [
            dict(
                previous,
                key=f"overflow{index}",
                label=f"Overflow item {'W' * 27} {index}",
                footer={"nav": key, "emphasis": "Normal"},
            )
            for index, key in enumerate(("b", "lb", "x", "y"))
        ]
        show(link, dict(page, revision=7, fields=[other, *overflow], cursor="wifi"))
        smoke.xd("mousemove", 50, 687, "click", 1)
        time.sleep(0.22)
        smoke.xd("mousemove", 100, 460, "click", 1)
        expect_field(link, 7, "overflow0", "")
        print("Overflow retains touch access")

        smoke.xd("mousemove", 50, 687, "click", 1)
        time.sleep(0.22)
        smoke.xd("mousemove", 100, 460, "mousedown", 1)
        replacement = [dict(action, key=f"new-{action['key']}") for action in overflow]
        show(link, dict(page, revision=8, fields=[other, *replacement], cursor="wifi"))
        smoke.xd("mouseup", 1)
        ping(link, 18)
        print("Held overflow action cancels when the page changes")


def exercise_sidebar(app, temporary):
    with smoke.client(app, "shell", temporary) as (link, _):
        link.settimeout(4)
        page = smoke.quick_page(70, 63, 70, 0, "rail.controls", "brightness")["Page"]
        level = dict(page["fields"][1], default_value="35", live_range=True, control_generation=8)
        volume = dict(page["fields"][0], default_value="45", live_range=True, control_generation=9, span=2)
        page.update(style="ControlCenter", fields=[level])
        show(link, page)
        navigate(link, "a")
        navigate(link, "x")
        reset = expect(link, {"Adjust": dict(revision=70, key="brightness", value="35", control_generation=8)})
        navigate(link, "right")
        adjusted = expect(link, {"Adjust": dict(revision=70, key="brightness", value="36", control_generation=8)})
        for seq in (reset, adjusted):
            smoke.send(link, {"Adjusted": seq})
        print("Sidebar X uses tracked writes and preserves adjustment mode")

        page.update(revision=71, fields=[dict(level, span=2), volume])
        show(link, page)
        navigate(link, "b")
        ping(link, 711)
        smoke.xd("mousemove", 1040, 690, "mousedown", 1)
        ping(link, 712)
        smoke.xd("mouseup", 1)
        reset = expect(link, {"Adjust": dict(revision=71, key="brightness", value="35", control_generation=8)})
        smoke.send(link, {"Adjusted": reset})

        page["revision"] = 72
        show(link, page)
        smoke.xd("mousemove", 1040, 690, "mousedown", 1)
        navigate(link, "down")
        ping(link, 721)
        smoke.xd("mouseup", 1)
        ping(link, 722)
        smoke.xd("click", 1)
        reset = expect(link, {"Adjust": dict(revision=72, key="volume", value="45", control_generation=9)})
        smoke.send(link, {"Adjusted": reset})

        page["revision"] = 73
        show(link, page)
        smoke.xd("mousedown", 1)
        navigate(link, "down")
        navigate(link, "up")
        ping(link, 731)
        smoke.xd("mouseup", 1)
        ping(link, 732)
        smoke.xd("mousedown", 1)
        show(link, dict(page, revision=74, id="rail.replacement"))
        smoke.xd("mouseup", 1)
        ping(link, 741)
        print("Held reset cancels on focus movement, return to the same item, and page replacement")


def exercise_keyboard(app, temporary):
    # Passive shells may emit only the keyboard actions bound to the current token.
    with smoke.client(app, "shell", temporary) as (link, _):
        link.settimeout(4)
        activation = dict(generation=2, active=False, visible=True, task="shell")
        smoke.send(link, {"Activation": activation})
        smoke.send(link, {"TouchKeyboard": {"token": 71}})
        ping(link, 801)
        time.sleep(.25)

        scale = min(1280 / 960, 720 / 536)
        height = 720 * .51
        at_top = False

        def click(unit, row):
            x = 20 * scale + (1280 - 40 * scale) * unit / 15
            y = (0 if at_top else 720 - height) + 14 * scale
            y += (height - 23 * scale) * (row / 5 + .09)
            smoke.xd("mousemove", round(x), round(y), "click", 1)

        def pad(nav, pressed=True, token=71):
            smoke.send(link, {"KeyboardPad": dict(token=token, nav=nav, pressed=pressed)})

        def chord(code, **modifiers):
            values = dict(token=71, code=code, ctrl=False, alt=False, shift=False)
            expect(link, {"TypeKey": dict(values, **modifiers)})

        click(1.1, 3)
        click(2.2, 2)
        chord("a", shift=True)
        pad("lt")
        click(1.1, 3)
        click(2.2, 2)
        chord("a", shift=True)
        pad("lt", False)
        pad("a")
        chord("f")  # Touch typing does not move the controller cursor.
        pad("a")
        pad("a", False)
        pad("a", token=70)
        pad("y")
        pad("y", False)
        ping(link, 804)

        for unit, row, code in [(13.0, 3, "up"), (13.0, 4, "down"), (14.3, 3, "delete")]:
            click(unit, row)
            chord(code)
        pad("x")
        pad("x")
        chord("backspace")
        chord("backspace")
        pad("lb")
        pad("rb")
        chord("left")
        chord("right")
        click(9.3, 4)
        at_top = True
        click(2.2, 2)
        chord("a")
        pad("rt")
        pad("rt")
        pad("rt", False)
        click(1.7, 0)
        chord("f2")
        click(8.0, 4)
        click(9.3, 4)
        at_top = False
        pad("lt")
        smoke.send(link, {"KeyboardReset": {"token": 71}})
        click(2.2, 2)
        chord("a")
        click(10.6, 4)
        expect(link, {"HideKeyboard": {"token": 71}})
        smoke.send(link, {"TouchKeyboard": {"token": 0}})
        ping(link, 802)
        click(2.2, 2)
        ping(link, 803)
        print("Passive keyboard touch, pad, both layers, repeat, moves and dismissal passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("import_app", type=Path)
    parser.add_argument("shell_app", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temporary:
        exercise_import(args.import_app.resolve(), Path(temporary))
        exercise_sidebar(args.shell_app.resolve(), Path(temporary))
        exercise_keyboard(args.shell_app.resolve(), Path(temporary))


if __name__ == "__main__":
    main()
