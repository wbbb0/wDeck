#!/usr/bin/env python3
"""Exercise real import and sidebar controls on an isolated Xvfb server.

Run with a 1280x720 Xvfb screen and pass the wdeck-import and wdeck-shell binaries.
"""

import argparse
from contextlib import closing
import os
import runpy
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

        phase = dict(other, key="failure-phase", label="处理阶段", control="Read",
                     disabled=True, value="", icon="", detail="下载或校验文件")
        detail = dict(phase, key="failure-detail-0", label="读取远程文件 · data.bin", detail="")
        sizes = dict(detail, key="failure-detail-1", label="预期 8192 字节，已读取 4096 字节")
        close = dict(previous, key="failure-dismiss", label="关闭", icon="", value="",
                     footer={"nav": "b", "emphasis": "Normal"})
        retry = dict(confirm, key="retry", label="重试", icon="", value="")
        failure = dict(page, revision=9, id="import-failure/fixture", style="Dialog",
                       title="导入未完成", note="连接或来源已更改，请重新选择",
                       fields=[phase, detail, sizes, close, retry], cursor="")
        show(link, failure)
        navigate(link, "b")
        expect_field(link, 9, "failure-dismiss", "")
        show(link, dict(page, revision=10))
        show(link, dict(failure, revision=11))
        navigate(link, "y")
        expect_field(link, 11, "retry", "")
        show(link, dict(page, revision=12))
        show(link, dict(failure, revision=13))
        smoke.xd("mousemove", 784, 540, "click", 1)
        expect_field(link, 13, "retry", "")
        show(link, dict(page, revision=14))
        show(link, dict(failure, revision=15))
        smoke.xd("key", "Escape")
        expect_field(link, 15, "failure-dismiss", "")
        print("Import failure dismissal and retry passed")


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
        # The range hint for A precedes the reset hint in Control Center.
        reset_point = (961, 685)
        smoke.xd("mousemove", *reset_point, "mousedown", 1)
        ping(link, 712)
        smoke.xd("mouseup", 1)
        reset = expect(link, {"Adjust": dict(revision=71, key="brightness", value="35", control_generation=8)})
        smoke.send(link, {"Adjusted": reset})

        page["revision"] = 72
        show(link, page)
        smoke.xd("mousemove", *reset_point, "mousedown", 1)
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
    x11 = runpy.run_path(str(Path(__file__).parent / "check-focus/x11.py"))["X11"]
    with closing(x11(os.environ["DISPLAY"])) as display, smoke.client(app, "shell", temporary) as (link, window):
        link.settimeout(4)
        activation = dict(generation=2, active=False, visible=True, task="shell")
        smoke.send(link, {"Activation": activation})
        smoke.send(link, {"Theme": {"light": True}})

        def slide(start, end, *, bottom_edge=False):
            # The light keyboard's left gutter stays solid even on the Fn page.
            # A transparent pixel outside the panel is black on this X server.
            edges = []
            until = time.monotonic() + .33
            while time.monotonic() < until:
                gutter = ImageGrab.grab(bbox=(8, 0, 9, 720)).convert("L")
                pixels = gutter.tobytes()
                if bottom_edge:
                    pixels = pixels[::-1]
                edge = next((y for y, value in enumerate(pixels) if value > 160), 720)
                edges.append(edge)
                time.sleep(.007)
            lo, hi = sorted((start, end))
            assert any(lo + 4 < y < hi - 4 for y in edges), (start, end, edges)
            assert abs(edges[-1] - end) < 4, (start, end, edges)
            top, stop = display.property(window, "_WDECK_KEYBOARD_REGION")
            if end == 720:
                assert top == stop, (top, stop)
            else:
                assert (top, stop) == (end, end + 367), (top, stop, end)

        time.sleep(.1)
        smoke.send(link, {"TouchKeyboard": {"token": 71}})
        ping(link, 801)
        slide(720, 353)

        scale = min(1280 / 960, 720 / 536)
        height = 720 * .51
        at_top = False

        def point(unit, row):
            x = 20 * scale + (1280 - 40 * scale) * unit / 15
            y = (0 if at_top else 720 - height) + 14 * scale
            y += (height - 23 * scale) * (row / 5 + .09)
            return round(x), round(y)

        def click(unit, row):
            smoke.xd("mousemove", *point(unit, row), "click", 1)

        def pad(nav, pressed=True, token=71):
            smoke.send(link, {"KeyboardPad": dict(token=token, nav=nav, pressed=pressed)})

        def chord(code, token=71, **modifiers):
            values = dict(token=token, code=code, ctrl=False, alt=False, shift=False)
            expect(link, {"TypeKey": dict(values, **modifiers)})

        smoke.xd("mousemove", 92, 80, "click", 1)
        ping(link, 800)  # An outside click must not issue HideKeyboard.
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
        smoke.xd("mousemove", *point(9.75, 4), "mousedown", 1, "mouseup", 1)
        slide(353, 0)
        at_top = True
        click(2.2, 2)
        chord("a")
        pad("rt")
        pad("rt")
        pad("rt", False)
        click(1.7, 0)
        chord("f2")
        click(8.75, 4)
        smoke.xd("mousemove", *point(9.75, 4), "mousedown", 1, "mouseup", 1)
        slide(0, 353)
        at_top = False
        pad("lt")
        smoke.send(link, {"KeyboardReset": {"token": 71}})
        click(2.2, 2)
        chord("a")
        # The shell starts sliding on release, before the session replies.
        # Avoid xdotool click's post-release delay swallowing the sampled frames.
        smoke.xd("mousemove", *point(10.75, 4), "mousedown", 1, "mouseup", 1)
        expect(link, {"HideKeyboard": {"token": 71}})
        smoke.send(link, {"TouchKeyboard": {"token": 0}})
        ping(link, 802)
        slide(353, 720)
        click(2.2, 2)
        ping(link, 803)
        print("Passive keyboard touch, pad, both layers, repeat, moves and dismissal passed")

        def active_shell(generation, active):
            smoke.send(link, {"Activation": dict(activation, generation=generation, active=active)})

        def grant(token):
            smoke.send(link, {"TouchKeyboard": {"token": token}})

        def restore(token):
            smoke.send(link, {"RestoreKeyboard": {"token": token}})

        def frame():
            time.sleep(.24)
            return ImageGrab.grab().convert("RGB")

        grant(78)
        slide(720, 353)
        smoke.xd("mousemove", *point(9.75, 4), "mousedown", 1, "mouseup", 1)
        slide(353, 0)
        grant(0)
        pad("a", token=78)
        ping(link, 821)
        slide(353, 720, bottom_edge=True)
        # Fresh open resets the dock. Reversing an unfinished exit keeps it
        # on screen and rejects the previous grant.
        grant(79)
        slide(720, 353)
        grant(0)
        time.sleep(.045)
        grant(80)
        pad("x", token=79)
        pad("x", token=80)
        chord("backspace", token=80)
        time.sleep(.23)
        click(2.2, 2)
        chord("a", token=80)
        grant(0)
        time.sleep(.2)
        print("Animated keyboard entrance, both docks, exits and reentry passed")
        smoke.send(link, {"Theme": {"reduced": True}})
        grant(72)
        ping(link, 805)
        click(9.75, 4)
        at_top = True
        pad("rt", token=72)
        pad("rt", False, token=72)
        pad("right", token=72)
        ping(link, 806)
        clean = frame()
        keyboard_area = (0, 0, 620, 355)
        pad("lt", token=72)
        pad("select", token=72)
        smoke.xd("mousemove", *point(1.7, 0), "mousedown", 1)
        ping(link, 807)
        assert frame().crop(keyboard_area).tobytes() != clean.crop(keyboard_area).tobytes()

        smoke.send(link, "KeyboardBackdrop")
        pad("a", token=72)
        ping(link, 808)
        smoke.xd("mouseup", 1)
        click(1.7, 0)
        ping(link, 809)
        assert frame().crop(keyboard_area).tobytes() == clean.crop(keyboard_area).tobytes()

        active_shell(3, True)
        smoke.send(link, {"Status": {"keyboard_routing": True}})
        page = smoke.quick_page(80, 63, 70, 0, "rail.controls", "secret")["Page"]
        text = dict(page["fields"][0], key="secret", label="旧文本字段", value="discard-fixture",
                    control={"Text": {"limit": 64, "secret": True}})
        page.update(style="List", fields=[text])
        show(link, page)
        sidebar = frame()
        assert sidebar.crop(keyboard_area).tobytes() == clean.crop(keyboard_area).tobytes()
        right = (850, 0, 1280, 355)
        assert sidebar.crop(right).tobytes() != clean.crop(right).tobytes()
        navigate(link, "a")
        smoke.xd("mousemove", 975, 106, "click", 1)
        ping(link, 810)
        assert frame().crop(keyboard_area).tobytes() == clean.crop(keyboard_area).tobytes()

        approve = dict(text, key="continue", label="继续", value="", control="Action")
        show(link, dict(page, id="overlay.confirm", revision=81, title="确认", style="Confirm",
                        fields=[approve], cursor="continue"))
        modal = frame()
        center = (350, 255, 630, 350)
        assert modal.crop(center).tobytes() != sidebar.crop(center).tobytes()
        navigate(link, "a")
        expect_field(link, 81, "continue", "")
        show(link, page)

        click(1.7, 0)
        expect(link, "Quick")  # Clicking the visual keyboard closes only the sidebar.
        restore(73)  # Authorization can arrive before the deactivation notice.
        pad("a", token=73)
        ping(link, 811)
        active_shell(4, False)
        ping(link, 812)
        pad("a", token=72)
        ping(link, 813)
        pad("a", token=73)
        chord("f2", token=73)
        pad("a", False, token=73)
        click(2.9, 0)
        chord("f3", token=73)

        smoke.send(link, "KeyboardBackdrop")
        active_shell(5, True)
        active_shell(6, False)
        ping(link, 814)
        click(1.7, 0)
        ping(link, 815)
        assert frame().crop(keyboard_area).tobytes() == clean.crop(keyboard_area).tobytes()
        restore(74)  # Also restore when the deactivation notice precedes authorization.
        pad("a", token=74)
        chord("f2", token=74)
        smoke.send(link, "KeyboardBackdrop")
        active_shell(7, True)
        grant(0)
        active_shell(8, False)
        ping(link, 816)
        click(1.7, 0)
        ping(link, 817)
        assert frame().crop(keyboard_area).tobytes() != clean.crop(keyboard_area).tobytes()

        grant(75)
        ping(link, 818)
        at_top = False
        click(10.75, 4)
        expect(link, {"HideKeyboard": {"token": 75}})
        # The user's hide can cross the session's request to suspend it for Quick.
        smoke.send(link, "KeyboardBackdrop")
        active_shell(9, True)
        active_shell(10, False)
        restore(76)
        expect(link, {"HideKeyboard": {"token": 76}})
        pad("a", token=76)
        click(2.2, 2)
        ping(link, 819)
        grant(77)
        ping(link, 820)
        click(2.2, 2)
        chord("a", token=77)
        # A foreground press can replace an editor within the same scene.
        # The original contact, modifiers, and queued controller actions expire.
        pad("rt", token=77)
        pad("rt", False, token=77)
        pad("right", token=77)
        pad("lt", token=77)
        smoke.xd("mousemove", *point(1.7, 0), "mousedown", 1)
        ping(link, 822)
        smoke.send(link, "KeyboardBackdrop")
        restore(81)
        ping(link, 823)
        smoke.xd("mouseup", 1)
        pad("a", token=77)
        ping(link, 824)
        pad("a", token=81)
        chord("f2", token=81)
        smoke.send(link, "KeyboardBackdrop")
        for generation in [11, 12, 13]:  # Cards, nested sidebar, cards.
            smoke.send(link, {"Activation": dict(activation, generation=generation, visible=False)})
            pad("a", token=81)
            ping(link, 830 + generation)
        active_shell(14, False)
        restore(82)
        pad("a", token=82)
        chord("f2", token=82)
        print("Sidebar and switcher suspend contacts, restore only fresh grants and honor local Hide")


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
