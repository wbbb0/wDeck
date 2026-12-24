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


def grid_reuse(app, out, tmp):
    # The smoke display is 1280x720. Each of the seven columns has a
    # distinct center. Moving up to reveal a row aligns it at the top.
    games = []
    colors = {}
    for i in range(196):
        cover = tmp / f"grid-{i}.png"
        rgb = (32 + 29 * (i % 7), 36 + 29 * (i // 7 % 7), 48 + 44 * (i // 49))
        Image.new("RGB", (56, 82), rgb).save(cover)
        ident = f"slot-{i:03}"
        colors[ident] = rgb
        games.append(dict(id=ident, name=f"{i:03}", developer="Fixture", runner="native",
                          favorite=i % 2 == 1, available=True, last_played=0, art=dict(cover=str(cover))))

    with ui["client"](app, "home", tmp) as (link, _):
        def publish():
            send(link, {"Library": {"games": games, "apps": []}})
            time.sleep(.45)

        def move(direction, steps):
            for _ in range(steps):
                send(link, {"Navigate": direction})
                time.sleep(.06)
            time.sleep(.38)

        def row(name, entries, col):
            frame = ui["screenshot"](out, name)
            points = [ui["header_coordinates"](frame, (92 + x * 904 / 7, 206)) for x in range(7)]
            for game, point in zip(entries, points, strict=True):
                expected = colors[game["id"]]
                actual = frame.getpixel(point)
                assert max(abs(u - v) for u, v in zip(actual, expected)) <= 4, (
                    name, point, game["id"], expected, actual)
            # A click selects only. Check which game Return would launch.
            xd("mousemove", *points[col], "click", 1)
            key("Return")
            assert read(link)["command"] == {"Game": {"id": entries[col]["id"], "action": "Play"}}

        publish()
        move("down", 16)
        move("up", 4)
        row("grid-return", games[84:91], 3)
        send(link, {"Tabs": {"tab": 2}})
        time.sleep(.4)
        move("down", 11)
        move("up", 3)
        favorites = games[1::2]
        row("grid-favorites", favorites[56:63], 2)
        # Keep the selected ID but change ordering while the tab is visible.
        for i, game in enumerate(games):
            game["name"] = f"{len(games) - i:03}"
        publish()
        move("up", 3)
        row("grid-reordered", favorites[::-1][14:21], 5)
        print("Grid reuse, reverse, favorites and pointer identity checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-hero-") as directory:
        exercise(args.home.resolve(), args.out, Path(directory))
        grid_reuse(args.home.resolve(), args.out, Path(directory))
