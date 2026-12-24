#!/usr/bin/env python3
"""Exercise the recent row, hero buttons and artwork fallback on isolated X11."""
import argparse
from pathlib import Path
import runpy
import tempfile
import time

from PIL import Image, ImageDraw

ui = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
send, read, key, xd = (ui[k] for k in ("send", "read", "key", "xd"))


def exercise(app, out, tmp):
    games = ui["fixtures"](tmp)
    cover = tmp / "cover.png"
    art = Image.new("RGB", (320, 480), "#132d57")
    brush = ImageDraw.Draw(art)
    brush.ellipse((-20, -110, 385, 270), fill="#ed8e82")
    brush.ellipse((48, 65, 232, 249), fill="#fbd895")
    brush.polygon([(0, 145), (137, 258), (320, 135), (320, 480), (0, 480)], fill="#673974")
    brush.polygon([(0, 272), (92, 305), (320, 197), (320, 480), (0, 480)], fill="#30527b")
    brush.polygon([(0, 338), (320, 298), (320, 480), (0, 480)], fill="#122345")
    for i in range(6):
        brush.line((50, 370 + 7 * i, 270, 370 + 7 * i), fill="#fefdeb", width=2)
    art.save(cover)
    games[0]["art"] = dict(cover=str(cover))
    games[1]["art"] = dict(cover=str(cover), hero=str(tmp / "missing.png"))
    games[2]["art"] = {}

    with ui["client"](app, "home", tmp) as (link, _):
        def snap(name):
            return ui["screenshot"](out, name)

        def banner(frame):
            return frame.crop(ui["header_coordinates"](frame, (535, 68, 955, 218)))

        def focus_outline(frame, left, right):
            strip = frame.crop(ui["header_coordinates"](frame, (left, 175, right, 182)))
            return sum(min(rgb) >= 245 for rgb in strip.getdata()) > 60

        def expect(action):
            assert read(link)["command"] == {"Game": {"id": "fixture-0", "action": action}}

        send(link, {"Library": {"games": games, "apps": []}})
        time.sleep(1)
        full = snap("cover-backdrop")
        original = banner(full)
        assert max(hi - lo for lo, hi in original.getextrema()) > 40
        send(link, {"Navigate": "up"})
        time.sleep(.3)
        play = snap("hero-play")
        assert focus_outline(play, 82, 130)
        key("Return")
        expect("Play")
        key("Right")
        options = snap("hero-options")
        assert not focus_outline(options, 82, 130)
        assert focus_outline(options, 218, 268)
        key("Return", "Return")
        expect("Favorite")
        # Clicking Play must not dispatch the focused Options action.
        xd("mousemove", 142, 264, "click", 1)
        expect("Play")
        key("Escape", "Right")
        failed = banner(snap("broken-hero"))
        assert failed.tobytes() == original.tobytes()
        key("Right")
        neutral = snap("no-art")
        blank = banner(neutral)
        for rect in [(596, 7, 768, 46), (522, 250, 736, 290), (541, 467, 755, 482), (652, 500, 790, 531)]:
            box = ui["header_coordinates"](full, rect)
            assert full.crop(box).tobytes() != neutral.crop(box).tobytes(), rect
        assert max(hi - lo for lo, hi in blank.getextrema()) < 24
        key("Right")
        wide = banner(snap("wide-art"))
        assert wide.tobytes() not in (blank.tobytes(), original.tobytes())
        key("Left", "Left", "Left")
        assert banner(snap("backdrop-return")).tobytes() == original.tobytes()
        key("Up", "Down", "Down", "Menu", "Return")
        assert read(link)["command"] == {"Game": {"id": "fixture-4", "action": "Favorite"}}
        key("Page_Up")
        xd("mousemove", 980, 513, "mousedown", 1, "mousemove", 810, 520,
           "sleep", .08, "mousemove", 633, 549, "mouseup", 1)
        time.sleep(.45)
        snap("recent-drag")
        key("Return")
        assert read(link)["command"] == {"Game": {"id": "fixture-2", "action": "Play"}}
        xd("mousemove", 748, 520, "mousedown", 1, "mousemove", 725, 392,
           "sleep", .08, "mousemove", 700, 129, "mouseup", 1)
        time.sleep(.38)
        snap("grid-drag")
        key("Menu", "Return")
        assert read(link)["command"] == {"Game": {"id": "fixture-4", "action": "Favorite"}}
        print("Recent game buttons and static backdrop smoke passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-hero-") as directory:
        exercise(args.home.resolve(), args.out, Path(directory))
