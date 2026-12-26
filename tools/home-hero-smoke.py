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


def logo_shade(app, out, tmp):
    games = ui["fixtures"](tmp)
    path = tmp / "logo-mixed.png"
    logo = Image.new("RGBA", (240, 66))
    draw = ImageDraw.Draw(logo)
    draw.rectangle((0, 0, 39, 65), fill="black")
    draw.rectangle((200, 0, 239, 65), fill="white")
    logo.save(path)
    games[0]["art"] = dict(logo=str(path))
    with ui["client"](app, "home", tmp) as (link, _):
        send(link, {"Library": {"games": games, "apps": []}})
        for light in (False, True):
            color = "white" if light else "black"
            send(link, {"Theme": {"light": light, "reduced": True}})
            time.sleep(.8)
            frame = ui["screenshot"](out, f"logo-{color}")
            # The gap between strokes must stay clear even in a very wide logo.
            def level(x, y=170):
                return frame.getpixel(ui["header_coordinates"](frame, (x, y)))[0]

            center, far = level(272), level(780)
            # Measure the high-contrast stroke independently of its neighbour's rim.
            stroke = 87 if light else 455
            height = sum(abs(level(stroke, y) - far) > 185 for y in range(96, 238))
            assert 118 <= height <= 125, (light, height)
            assert abs(center - far) < 12, (light, center, far)
            gap = [level(x) for x in range(185, 352)]
            assert max(gap) - min(gap) < 12, (light, gap)
            # Only the low-contrast stroke needs a rim. Sample just outside
            # each stroke, avoiding anti-aliased pixels inside the artwork.
            left = [level(x) for x in range(126, 145)]
            right = [level(x) for x in range(398, 418)]
            if light:
                assert min(right) < 180 and min(left) > 235, (left, right)
            else:
                assert max(left) > 75 and max(right) < 20, (left, right)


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
            strip = frame.crop(ui["header_coordinates"](frame, (left, 234, right, 242)))
            return sum(g > 210 and g > r + 20 and r > b + 35 for r, g, b in strip.getdata()) > 45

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
        xd("mousemove", *ui["header_coordinates"](play, (106, 264)), "click", 1)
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
        print("Recent game buttons and artwork fallback smoke passed")


def pause_updates(app, out, tmp):
    game = dict(id="pause-game", name="Pause fixture", runner="proton", available=True,
                favorite=True, running=True)
    with ui["client"](app, "home", tmp) as (link, _):
        def frame(name):
            return ui["screenshot"](out, name)

        def crop(image, rect):
            return image.crop(ui["header_coordinates"](image, rect)).tobytes()

        def pause(paused):
            send(link, {"GamePaused": {"id": game["id"], "paused": paused}})

        send(link, {"Library": {"games": [game], "apps": []}})
        running = frame("home-game-running")
        pause(True)
        paused = frame("home-game-paused")
        hero = (48, 242, 175, 286)
        recent = (45, 319, 87, 336)
        assert crop(running, hero) != crop(paused, hero)
        assert crop(running, recent) != crop(paused, recent)

        key("Up", "Return")
        play = {"Game": {"id": game["id"], "action": "Play"}}
        assert read(link)["command"] == play
        xd("mousemove", *ui["header_coordinates"](running, (115, 264)), "click", 1)
        assert read(link)["command"] == play

        send(link, {"HomeTab": "favorites"})
        favorite_paused = frame("favorite-game-paused")
        pause(False)
        favorite_running = frame("favorite-game-running")
        favorite_badge = (45, 142, 87, 158)
        assert crop(favorite_running, favorite_badge) != crop(favorite_paused, favorite_badge)
        send(link, {"HomeTab": "library"})
        assert crop(frame("home-game-resumed"), recent) == crop(running, recent)

    print("Home updates the wake action and game badges from incremental pause events")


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
        move("down", 1)  # Unplayed games now have a recent row too.
        move("down", 16)
        move("up", 4)
        row("grid-return", games[84:91], 3)
        send(link, {"HomeTab": "favorites"})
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


def entry_and_background(app, out, tmp):
    games = []
    for i in range(40):
        path = tmp / f"wide-{i}.png"
        Image.new("RGB", (640, 360), "#b82030" if i % 2 == 0 else "#2040c0").save(path)
        games.append(dict(id=f"unplayed-{i}", name=f"Game {i:03}", runner="native",
                          available=True, last_played=0, added=40-i,
                          art=dict(cover=str(path), hero=str(path))))
    with ui["client"](app, "home", tmp) as (link, _):
        send(link, {"Library": {"games": games, "apps": []}})
        time.sleep(.7)

        def flushed():
            send(link, {"Ping": 18})
            assert read(link)["command"] == {"Pong": 18}

        for light in [False, True]:
            send(link, {"Theme": {"light": light, "reduced": True}})
            send(link, {"Navigate": "down"})
            time.sleep(.4)
            send(link, {"Navigate": "right"})
            time.sleep(.4)
            frame = ui["screenshot"](out, f"grid-background-{light}")
            pixel = frame.getpixel(ui["header_coordinates"](frame, (945, 260)))
            assert pixel[2] > pixel[0] + 10, (light, pixel)
            # Fast reversals and asynchronous refreshes retain the latest ID.
            for direction in ["left", "right", "left", "right"]:
                send(link, {"Navigate": direction})
            send(link, {"Navigate": "a"})
            assert read(link)["command"] == {"Game": {"id": "unplayed-1", "action": "Play"}}
            send(link, {"Library": {"games": games[::-1], "apps": []}})
            flushed()
            time.sleep(.4)
            key("Return")
            assert read(link)["command"] == {"Game": {"id": "unplayed-1", "action": "Play"}}
            key("Page_Up")
            for _ in range(32):
                send(link, {"Navigate": "right"})
            flushed()
            time.sleep(.4)
            frame = ui["screenshot"](out, f"library-entry-{light}")
            pixel = frame.getpixel(ui["header_coordinates"](frame, (850, 220)))
            assert max(pixel) - min(pixel) <= 2, (light, pixel)
            # The entry has no Y game menu and A restores the grid selection.
            key("Menu", "Return")
            flushed()
            key("Return")
            assert read(link)["command"] == {"Game": {"id": "unplayed-1", "action": "Play"}}
            send(link, {"HomeTab": "apps"})
            flushed()
            frame = ui["screenshot"](out, f"normal-bars-{light}")
            pixel = frame.getpixel(ui["header_coordinates"](frame, (13, 30)))
            assert pixel == ((255, 255, 255) if light else (21, 21, 21)), pixel
            send(link, {"HomeTab": "library"})
            key("Page_Up")
            # Reset the recent and grid identities for the next theme.
            for _ in range(32):
                send(link, {"Navigate": "left"})
            send(link, {"Navigate": "down"})
            send(link, {"Navigate": "left"})
            send(link, {"Navigate": "lt"})
            flushed()
        print("Unplayed row, overflow entry, independent grid background and both themes passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-hero-") as directory:
        logo_shade(args.home.resolve(), args.out, Path(directory))
        exercise(args.home.resolve(), args.out, Path(directory))
        pause_updates(args.home.resolve(), args.out, Path(directory))
        grid_reuse(args.home.resolve(), args.out, Path(directory))
        entry_and_background(args.home.resolve(), args.out, Path(directory))
