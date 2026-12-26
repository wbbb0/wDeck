#!/usr/bin/env python3
"""Exercise the sidebar's shared controls over a real switcher window in Xvfb."""
import argparse
from pathlib import Path
import runpy
import tempfile
import time

from PIL import ImageGrab

smoke = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
client, read, send, xd, quick_page = (
    smoke[name] for name in ("client", "read", "send", "xd", "quick_page")
)


def card(index):
    return dict(id=f"app:fixture-{index}", title=f"Task {index}", subtitle="Fixture",
                art="", close_label="关闭窗口", foreground=index == 0, attention=False)


def expect(link, command, generation=None):
    actual = read(link)
    assert actual["command"] == command, (command, actual)
    if generation is not None:
        assert actual["generation"] == generation, actual


def exercise(link, window, output):
    def activation(generation, sidebar):
        send(link, {"Activation": dict(generation=generation, active=True,
                                       visible=True, sidebar=sidebar, task="switcher")})

    def navigate(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def ping(serial):
        send(link, {"Ping": serial})
        expect(link, {"Pong": serial})

    def shot(name):
        time.sleep(.26)
        frame = ImageGrab.grab().convert("RGB")
        assert frame.size == (1280, 720)
        if output is not None:
            frame.save(output / f"{name}.png")
        return frame

    cards = [card(i) for i in range(14)]
    send(link, {"Tasks": cards})
    send(link, {"TaskMemory": [
        dict(task=task["id"], anonymous=49152, swapped=0, estimated=False) for task in cards
    ]})
    navigate("down", "down", "right")
    ping(1)
    original = shot("switcher")

    # A close confirmation belongs to the cards and must not survive the overlay.
    navigate("x")
    ping(2)
    confirmation = shot("close-confirmation")
    assert original.tobytes() != confirmation.tobytes()
    xd("mousemove", 780, 432, "mousedown", 1)
    activation(2, True)
    send(link, {"Tabs": {"tab": "controls"}})
    page = quick_page(20, 63, 70, 0, "rail.controls", "brightness")["Page"]
    level = dict(page["fields"][1], default_value="35", live_range=True, control_generation=8)
    page.update(style="ControlCenter", fields=[level])
    send(link, {"Page": page})
    ping(3)
    covered = shot("nested-controls")
    xd("mouseup", 1)
    ping(31)
    navigate("left", "up", "a")
    expect(link, {"Open": "Power"}, 2)
    navigate("right", "left", "up", "down", "right")
    ping(32)
    left = (0, 0, 610, 670)
    assert covered.crop(left).tobytes() == original.crop(left).tobytes()
    assert covered.crop((800, 0, 1280, 670)).tobytes() != original.crop((800, 0, 1280, 670)).tobytes()

    # Neither pointer nor controller actions fall through to the visible cards.
    xd("mousemove", 180, 120, "click", 1)
    expect(link, "Quick", 2)
    navigate("a", "right")
    expect(link, {"Adjust": dict(revision=20, key="brightness", value="64", control_generation=8)}, 2)
    navigate("b", "rb")
    expect(link, {"Shelf": {"tab": "device"}}, 2)

    # Rebase without exposing an editor, even if a stale page still describes text controls.
    reordered = cards[1:3] + [cards[7]] + cards[3:7] + cards[8:]
    send(link, {"Status": {"keyboard_routing": True}})
    text = dict(page["fields"][0], key="label", label="旧文本字段", value="uneditable",
                control={"Text": {"limit": 64, "secret": False}})
    send(link, {"Page": dict(page, revision=21, id="rail.device", style="List", fields=[text], cursor="label")})
    ping(4)
    activation(3, True)
    send(link, {"Tasks": reordered})
    ping(41)
    text_page = shot("nested-no-editor")
    navigate("a")
    xd("mousemove", 975, 50, "click", 1)
    ping(42)
    assert shot("nested-text-ignored").crop((0, 210, 1280, 720)).tobytes() == (
        text_page.crop((0, 210, 1280, 720)).tobytes()
    )

    action = dict(text, key="test-action", label="菜单操作", control="Action")
    send(link, {"Page": dict(page, revision=22, id="nested.menu", style="Menu", fields=[action], cursor="test-action")})
    ping(62)
    shot("nested-menu")
    navigate("a")
    expect(link, {"Field": dict(revision=22, key="test-action", value="")}, 3)
    send(link, {"Page": page})
    ping(63)
    navigate("left", "down")
    expect(link, {"Shelf": {"tab": "game"}}, 3)
    send(link, {"Tabs": {"tab": "controls"}})
    ping(64)

    navigate("b")
    expect(link, "Back", 3)
    transition = dict(generation=3, destination="switcher", direction=0, token=30)
    before_exit = shot("before-exit")
    send(link, {"Transition": transition})
    send(link, {"Transition": dict(transition, token=0, destination="")})
    ping(7)
    sidebar = (900, 10, 1260, 670)
    assert shot("cancelled-exit").crop(sidebar).tobytes() == before_exit.crop(sidebar).tobytes()
    ping(8)
    xd("mousemove", 785, 55, "mousedown", 1)
    began = time.monotonic()
    send(link, {"Transition": dict(transition, token=31)})
    expect(link, {"TransitionDone": 31}, 3)
    assert time.monotonic() - began >= .08, "Transition acknowledged before the slide"
    activation(4, False)
    ping(9)
    xd("mouseup", 1)
    ping(91)
    returned = shot("returned")
    assert returned.crop(left).tobytes() == before_exit.crop(left).tobytes()
    assert xd("getwindowfocus").strip() == str(window)
    navigate("a")
    expect(link, {"Switch": {"id": cards[7]["id"]}}, 4)

    # The reduced-motion sidebar still completes the handoff in the same window.
    send(link, {"Theme": {"light": True, "reduced": True, "accent": 4}})
    activation(5, True)
    send(link, {"Tabs": {"tab": "controls"}})
    send(link, {"Page": page})
    ping(10)
    shot("nested-light")
    send(link, {"Transition": dict(transition, generation=5, token=32)})
    expect(link, {"TransitionDone": 32}, 5)
    activation(6, False)
    navigate("a")
    expect(link, {"Switch": {"id": cards[7]["id"]}}, 6)


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("switcher", type=Path)
    args.add_argument("--screenshots", type=Path)
    options = args.parse_args()
    if options.screenshots is not None:
        options.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-nested-sidebar-") as work:
        with client(options.switcher.resolve(), "switcher", Path(work)) as (link, window):
            link.settimeout(4)
            exercise(link, window, options.screenshots)
    print("Nested sidebar input, card selection, old text rejection, and same-window transitions passed")


if __name__ == "__main__":
    main()
