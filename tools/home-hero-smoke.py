#!/usr/bin/env python3
"""Exercise the featured row, hero buttons and artwork fallback on isolated X11."""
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


def focus_outline(frame, left, right, top=234):
    strip = frame.crop(ui["header_coordinates"](frame, (left, top, right, top + 8)))
    return sum(g > 210 and g > r + 20 and r > b + 35 for r, g, b in strip.getdata()) > 45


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
        key("Return")
        ui["game_menu"](link, "fixture-0", 1)
        ui["choose_favorite"](link, 1)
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
        key("Up", "Down", "Down", "Menu")
        ui["game_menu"](link, "fixture-4", 2)
        ui["choose_favorite"](link, 2)
        key("Page_Up")
        xd("mousemove", 980, 513, "mousedown", 1, "mousemove", 810, 520,
           "sleep", .08, "mousemove", 633, 549, "mouseup", 1)
        time.sleep(.45)
        snap("featured-drag")
        key("Return")
        assert read(link)["command"] == {"Game": {"id": "fixture-2", "action": "Play"}}
        xd("mousemove", 748, 520, "mousedown", 1, "mousemove", 725, 392,
           "sleep", .08, "mousemove", 700, 129, "mouseup", 1)
        time.sleep(.38)
        snap("grid-drag")
        key("Menu")
        ui["game_menu"](link, "fixture-4", 3)
        ui["choose_favorite"](link, 3)
        print("Featured game actions and artwork fallback smoke passed")


def pause_updates(app, out, tmp):
    game = dict(id="pause-game", name="Pause fixture", runner="proton", available=True,
                favorite=True, running=True)
    with ui["client"](app, "home", tmp) as (link, _):
        def frame(name):
            return ui["screenshot"](out, name)

        def crop(image, rect):
            return image.crop(ui["header_coordinates"](image, rect)).tobytes()

        def pause(paused):
            send(link, {"GameState": {"id": game["id"], "state": dict(running=True, paused=paused)}})

        send(link, {"Library": {"games": [game], "apps": []}})
        running = frame("home-game-running")
        pause(True)
        paused = frame("home-game-paused")
        hero = (48, 242, 175, 286)
        featured = (45, 319, 87, 336)
        assert crop(running, hero) != crop(paused, hero)
        assert crop(running, featured) != crop(paused, featured)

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
        assert crop(frame("home-game-resumed"), featured) == crop(running, featured)

    print("Home updates the wake action and game badges from incremental pause events")


def visited_and_stop(app, out, tmp):
    game = dict(id="active", name="Active game", runner="proton", available=True,
                favorite=True, last_played=20, added=10, starting=True)
    new = dict(id="new", name="New game", runner="proton", available=True, added=30)
    with ui["client"](app, "home", tmp) as (link, _):
        def expect(id, action):
            assert read(link)["command"] == {"Game": {"id": id, "action": action}}

        def navigate(direction):
            send(link, {"Navigate": direction})

        send(link, {"Theme": {"reduced": True}})
        send(link, {"Library": {"games": [game, new], "apps": []}})
        navigate("a")
        expect("new", "Play")
        send(link, {"GameState": {"id": "active", "state": dict(running=True, stoppable=True)}})
        send(link, {"GameVisited": {"id": "active", "at": 40}})
        navigate("a")
        expect("new", "Play")  # Reordering keeps the selected ID.

        navigate("left")
        navigate("select")
        expect("active", "Stop")
        key("Up", "Right", "Right", "Return")
        expect("active", "Stop")
        frame = ui["screenshot"](out, "hero-stop")
        # The long Select keycap and the two label characters must be
        # separated, even on fonts with wider Latin glyphs. Exclude the ring.
        content = frame.crop(ui["header_coordinates"](frame, (298, 249, 393, 277)))
        ink = [x for x in range(content.width)
               if any(min(content.getpixel((x, y))) > 120 for y in range(content.height))]
        scale = content.width / 95
        assert any(b - a > 4 * scale and a - ink[0] > 30 * scale and ink[-1] - b > 20 * scale
                   for a, b in zip(ink, ink[1:])), "Select overlaps Stop or the label is clipped"
        xd("mousemove", *ui["header_coordinates"](frame, (354, 264)), "click", 1)
        expect("active", "Stop")

        key("Escape", "Down")
        navigate("select")
        expect("active", "Stop")

        send(link, {"HomeTab": "favorites"})
        frame = ui["screenshot"](out, "favorites-stop")
        xd("mousemove", *ui["header_coordinates"](frame, (260, 513)), "click", 1)
        expect("active", "Stop")
        send(link, {"GameState": {"id": "active", "state": dict(running=True, starting=True)}})
        navigate("select")
        send(link, {"Ping": 19})
        assert read(link)["command"] == {"Pong": 19}

    print("Game access preserves selection and Stop uses the active library game")


def hero_press_keeps_its_target(app, out, tmp):
    def running_game(index):
        return dict(id=f"held-{index}", name=f"Game {index:02d}", runner="native",
                    added=32-index, available=True, running=True, stoppable=True)

    games = [running_game(i) for i in range(32)]
    for i, color in [(30, "#2040c0"), (31, "#b82030")]:
        path = tmp / f"held-{i}.png"
        Image.new("RGB", (640, 360), color).save(path)
        games[i]["art"] = {"hero": str(path)}
    expanded = games + [dict(running_game(32), added=40)]

    with ui["client"](app, "home", tmp) as (link, _):
        def publish(items):
            send(link, {"Library": {"games": items, "apps": []}})

        def fence(challenge):
            send(link, {"Ping": challenge})
            assert read(link)["command"] == {"Pong": challenge}

        def expect(action):
            assert read(link)["command"] == {"Game": {"id": "held-30", "action": action}}

        send(link, {"Theme": {"reduced": True}})
        for i, (x, action) in enumerate([(106, "Play"), (218, "Favorite"), (354, "Stop")]):
            publish(games)
            for _ in range(31 if i == 0 else 1):
                send(link, {"Navigate": "right"})
            frame = ui["screenshot"](out, f"hero-held-{i}")
            point = ui["header_coordinates"](frame, (x, 264))
            if i == 0:
                xd("mousemove", *ui["header_coordinates"](frame, (x, 170)), "click", 1)
                time.sleep(.15)
                fence(71)
            xd("mousemove", *point, "mousedown", 1)
            time.sleep(.12)
            publish(expanded)  # The old game drops out of the 32-item row.
            time.sleep(.36)
            if i == 0:
                after = ui["screenshot"](out, "hero-held-retargeted")
                sample = ui["header_coordinates"](frame, (875, 155))
                red, _, blue = frame.getpixel(sample)
                new_red, _, new_blue = after.getpixel(sample)
                assert red > blue and new_blue > new_red
            xd("mouseup", 1)
            time.sleep(.15)
            # A stale Play/Stop would add a command and a stale Options
            # would open a dialog which consumes the following Select.
            send(link, {"Navigate": "select"})
            expect("Stop")
            fence(72 + i)
            xd("mousemove", *point, "click", 1)
            if action == "Favorite":
                ui["game_menu"](link, "held-30", 1)
                ui["choose_favorite"](link, 1)
            else:
                expect(action)

    print("Hero buttons ignore releases after their game changes and accept fresh clicks")


def hero_press_round_trip(app, out, tmp):
    games = [dict(id=ident, name="Game", runner="native", available=True)
             for ident in ("held-a", "held-b")]
    releases = []
    with ui["client"](app, "home", tmp) as (link, _):
        def publish(index):
            send(link, {"Library": dict(games=[games[index]], apps=[])})

        def fence(serial, released=None):
            send(link, {"Ping": serial})
            while True:
                command = read(link)["command"]
                if command == {"Pong": serial}:
                    return
                assert command == {"Game": dict(id="held-a", action="Play")}, command
                assert released is not None, "launch before release"
                releases.append(released)

        send(link, {"Theme": {"reduced": True}})
        publish(0)
        fence(100)
        frame = ui["screenshot"](out, "hero-round-trip")
        point = ui["header_coordinates"](frame, (106, 264))
        for i, change in enumerate(("state", "identity", "unchanged")):
            xd("mousemove", *point, "mousedown", 1)
            time.sleep(.08)
            if change == "state":
                for running in (True, False):
                    send(link, {"GameState": dict(id="held-a", state=dict(running=running))})
            else:
                publish(1 if change == "identity" else 0)
                publish(0)
            fence(110 + i)
            xd("mouseup", 1)
            time.sleep(.12)
            fence(120 + i, change)
            xd("click", 1)
            assert read(link)["command"] == {"Game": dict(id="held-a", action="Play")}
    assert releases == ["unchanged"], releases
    print("Hero rejects state and identity round trips and keeps unchanged presses")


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

        centers = [92 + x * 904 / 7 for x in range(7)]

        def outline(name, col, top):
            frame = ui["screenshot"](out, name)
            highlighted = [i for i, center in enumerate(centers)
                           if focus_outline(frame, center - 22, center + 22, top)]
            assert highlighted == [col], (name, highlighted, col)

        def row(name, entries, col):
            frame = ui["screenshot"](out, name)
            points = [ui["header_coordinates"](frame, (x, 206)) for x in centers]
            for game, point in zip(entries, points, strict=True):
                expected = colors[game["id"]]
                actual = frame.getpixel(point)
                assert max(abs(u - v) for u, v in zip(actual, expected)) <= 4, (
                    name, point, game["id"], expected, actual)
            # A click selects only. Check which game Return would launch.
            xd("mousemove", *points[col], "click", 1)
            time.sleep(.2)
            outline(name + "-focus", col, 127)
            key("Return")
            assert read(link)["command"] == {"Game": {"id": entries[col]["id"], "action": "Play"}}

        publish()
        # The selected strip entry stays centered after horizontal scrolling.
        move("right", 10)
        outline("featured-scrolled-focus", 3, 303)
        move("left", 10)
        move("down", 1)  # Unplayed games now have a featured row too.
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
            # Reset the featured and grid identities for the next theme.
            key("Page_Up", "Return")
            assert read(link)["command"] == {"Game": {"id": "unplayed-0", "action": "Play"}}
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
        visited_and_stop(args.home.resolve(), args.out, Path(directory))
        hero_press_keeps_its_target(args.home.resolve(), args.out, Path(directory))
        hero_press_round_trip(args.home.resolve(), args.out, Path(directory))
        grid_reuse(args.home.resolve(), args.out, Path(directory))
        entry_and_background(args.home.resolve(), args.out, Path(directory))
