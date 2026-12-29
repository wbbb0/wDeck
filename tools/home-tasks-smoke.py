#!/usr/bin/env python3
"""Exercise task deltas against the actual home client on isolated X11."""
import argparse
from pathlib import Path
import runpy
import tempfile
import time

from PIL import ImageChops

ui = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
send, read, xd = (ui[k] for k in ("send", "read", "xd"))


def task(kind, detail, percent=None):
    return dict(kind=kind, detail=detail, percent=percent)


def exercise(home, out, tmp, light):
    games = ui["fixtures"](tmp)
    for index, game in enumerate(games):
        game.update(name=f"{index}  测试游戏", last_played=0, added=100-index)
    games[0].update(available=False, task=task("importing", "复制中", 38))
    games[1].update(task=task("uploading", "正在上传存档", 62))
    games[2].update(paused=True, running=True, task=task("conflict", "两台设备都有新进度"))
    games[3].update(task=task("pending_upload", "离线 · 待上传"))
    games[4].update(task=task("failed", "上传失败"))
    games[5].update(task=task("syncing", "正在检查存档"))
    games[6].update(task=task("idle", "已同步"))

    with ui["client"](home, "home", tmp) as (link, _):
        def snap(name):
            return ui["screenshot"](out, f"{name}-{'light' if light else 'dark'}")

        def nav(*steps):
            for step in steps:
                send(link, {"Navigate": step})

        def delta(index, state):
            send(link, {"GameTask": dict(id=games[index]["id"], task=state)})

        def expect(cmd):
            actual = read(link)["command"]
            assert actual == cmd, (actual, cmd)

        def game(index, action):
            expect({"Game": dict(id=games[index]["id"], action=action)})

        send(link, {"Theme": dict(light=light, reduced=True)})
        send(link, {"Library": dict(games=games, apps=[])})
        time.sleep(.55)
        original = snap("featured")
        nav("y", "up", "right", "a")
        game(0, "ImportTask")
        nav("down")

        # Progress cannot invalidate a held primary button.
        # The hero is vertically centered above the covers on taller screens.
        x, _ = ui["header_coordinates"](original, (54, 0))
        ys = []
        for y in range(original.height // 3, original.height * 2 // 3):
            r, g, b = original.getpixel((x, y))
            if g > 200 and g > r + 25 and g > b + 90:
                ys.append(y)
        assert ys, "primary action missing"
        point = x, ys[len(ys) // 2]
        xd("mousemove", *point, "mousedown", 1)
        time.sleep(.08)
        for p in range(39, 55):
            delta(0, task("importing", "复制中", p))
        changed = snap("progress")
        assert ImageChops.difference(original, changed).getbbox()
        xd("mouseup", 1)
        game(0, "ImportTask")
        delta(0, task("import_pending", "等待腾出空间"))
        snap("pending")
        nav("y", "a")
        game(0, "ImportTask")
        delta(0, task("import_failed", "下载中断"))
        snap("failed")
        ui["key"]("Return")
        game(0, "ImportTask")

        # Publishing replaces the task but must not turn a held command into Play.
        xd("mousedown", 1)
        time.sleep(.08)
        games[0].update(task=None, available=True)
        send(link, {"Library": dict(games=games, apps=[])})
        time.sleep(.25)
        xd("mouseup", 1)
        time.sleep(.08)
        send(link, {"Ping": 10})
        expect({"Pong": 10})
        nav("a")
        game(0, "Play")
        nav("right", "right", "a")
        game(2, "Play")
        nav("down")
        snap("all")
        nav("a")
        game(2, "Play")
        nav("rb")
        snap("favorites")
        nav("a")
        game(2, "Play")
        nav("lb", "lt")
        # Only a stable, eligible selection is a hint. Progress on that
        # selection must not keep arming or postponing a second request.
        nav("left")
        for p in range(62, 72):
            delta(1, task("uploading", "正在上传存档", p))
            time.sleep(.06)
        expect({"PrefetchGame": dict(id=games[1]["id"])})
        nav("right", "right")
        time.sleep(.55)
        expect({"PrefetchGame": dict(id=games[3]["id"])})
        nav("right")
        time.sleep(.12)
        ui["activate_client"](link, "home", 2, active=False, visible=False)
        time.sleep(.42)
        send(link, {"Ping": 11})
        expect({"Pong": 11})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-tasks-") as directory:
        for mode in (False, True):
            exercise(args.home.resolve(), args.out, Path(directory), mode)
    print("Library import, task deltas, selection prefetch and game state passed")
