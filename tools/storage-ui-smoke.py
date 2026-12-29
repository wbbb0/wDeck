#!/usr/bin/env python3
"""Exercise the Home entry and independent Storage client on an isolated X server."""
import argparse
from pathlib import Path
from runpy import run_path
import tempfile
import time


smoke = run_path(str(Path(__file__).with_name("ui-smoke.py")))
client, read, send, key, xd = (smoke[name] for name in ("client", "read", "send", "key", "xd"))
screenshot = smoke["screenshot"]


def exercise(home, out, tmp):
    gib = 1024 ** 3

    def field(key, label, detail="", control="Link", **extra):
        return dict(key=key, label=label, detail=detail, value="", icon="",
                    control=control, disabled=False, primary=False, **extra)

    def capacity_item(name, size, *children):
        return dict(key=name, bytes=round(size * gib), children=[round(v * gib) for v in children])

    page = dict(id="disk", revision=41, title="存储管理", note="/home · 已用分布",
                art="", style="List", cursor="", primary="", secondary="", steps=[], step=0, error="",
                fields=[
                    field("volume", "存储卷", keep_edit=True,
                          control={"Choice": {"items": ["数据卷 A", "数据卷 B"], "index": 0}}),
                    field("games", "游戏本体", "5 款游戏"),
                    field("other", "其他文件与系统", "含未归类空间"),
                    field("prefix", "Proton 前缀", "Windows 环境与用户数据"),
                    field("saves", "玩家存档", "6 处存档"),
                    field("scope", "切换范围", control="Action", footer={"nav": "x", "emphasis": "Normal"}),
                    field("back", "返回", control="Action", footer={"nav": "b", "emphasis": "Normal"}),
                ],
                capacity=dict(total=476 * gib, available=round(408.1 * gib), reserved=round(2.5 * gib),
                              items=[
                                  capacity_item("games", 46, 18.2, 10.2, 8.4, 6, 3.2),
                                  capacity_item("other", 11.8, 4.5, 2.2, 5.1),
                                  capacity_item("prefix", 6.4, 3.1, 2.3, 1),
                                  capacity_item("saves", 1.2, .7, .35, .15),
                              ]))

    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    with client(home, "home", tmp) as (link, window):
        nav("rb", "rb", "a")
        assert read(link)["command"] == {"Open": "Layouts"}
        nav("right", "a")
        assert read(link)["command"] == {"Open": "Updates"}
        nav("down", "a")
        assert read(link)["command"] == {"Open": "System"}
        nav("left", "a")
        assert read(link)["command"] == {"Open": {"Files": None}}
        nav("down", "a")
        assert read(link)["command"] == {"Open": "Disk"}
        nav("lb", "lb", "x", *(["down"] * 6), "a")
        assert read(link)["command"] == {"Open": "Storage"}

    task = "app:40b115d8-b605-4fea-b902-2c716b93d100"
    def projection(model, entry=1, movement="replay"):
        return smoke["management_page"](model, task, entry, movement)

    initial = projection(page, movement="open")
    with client(home, {"app": "storage"}, tmp, task=task, page=initial) as (link, window):
        def expect(name, value="", revision=41):
            command = read(link)["command"]
            assert command == {"Field": dict(revision=revision, key=name, value=value)}, command

        def flushed(serial):
            send(link, {"Ping": serial})
            command = read(link)["command"]
            assert command == {"Pong": serial}, command

        def point(frame, x, y):
            unit = min(frame.width / 960, frame.height / 536)
            return round(x * unit), round(y * unit)

        def click(frame, x, y):
            xd("mousemove", "--window", window, *point(frame, x, y), "click", 1)

        base = screenshot(out, "disk-volume")
        click(base, 700, 161)
        picker = screenshot(out, "disk-dropdown")
        assert base.getpixel(point(base, 710, 202)) != picker.getpixel(point(picker, 710, 202)), (
            "volume picker is not anchored below the source row"
        )
        send(link, {"Page": dict(page, revision=42)})
        flushed(91)
        key("Down", "Return")
        expect("volume", "1", revision=42)
        nav("a", "b")
        flushed(92)
        nav("down", "a")
        expect("games", revision=42)
        games = screenshot(out, "disk-games")
        nav("down", "a")
        expect("other", revision=42)
        other = screenshot(out, "disk-other")
        assert games.getpixel(point(games, 140, 230)) != (
            other.getpixel(point(other, 140, 230))
        ), "right-side focus did not highlight the matching block"
        click(other, 160, 315)
        expect("games", revision=42)
        nav("a")
        expect("games", revision=42)
        click(games, 735, 279)
        expect("other", revision=42)
        xd("mousemove", "--window", window, *point(other, 160, 310), "mousedown", 1, "sleep", .08)
        send(link, {"Page": dict(page, revision=43)})
        flushed(93)
        xd("mouseup", 1)
        time.sleep(.18)
        flushed(94)
        nav("a")
        expect("other", revision=43)
        send(link, {"Activation": dict(generation=2, active=False, visible=False, task=task)})
        flushed(96)
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task=task)},
             page=projection(dict(page, revision=43)))
        nav("a")
        expect("other", revision=43)
        nav("x")
        expect("scope", revision=43)

        full = dict(page, revision=44, note="/home · 全盘分布",
                    fields=[page["fields"][0],
                            field("free", "可用空间", "可供新安装使用"),
                            *page["fields"][1:], field("reserved", "保留及不可用")],
                    capacity=dict(page["capacity"], items=[capacity_item("free", 408.1),
                                  *page["capacity"]["items"], capacity_item("reserved", 2.5)]))
        send(link, {"Page": full})
        nav("a")
        expect("other", revision=44)
        full_frame = screenshot(out, "disk-full")
        click(full_frame, 120, 250)
        expect("free", revision=44)
        info = dict(page, id="disk.info", revision=45, title="可用空间",
                    note="文件系统报告的可用容量", capacity=None, fields=[page["fields"][-1]])
        send(link, {"Page": projection(info, 2, "push")})
        nav("b")
        expect("back", revision=45)
        send(link, {"Page": projection(dict(full, revision=46), movement="back")})
        flushed(95)
        key("space")
        expect("scope", revision=46)
        send(link, {"Page": dict(page, revision=47)})
        send(link, {"Theme": {"light": True, "accent": 2}})
        screenshot(out, "disk-light")
        nav("b")
        expect("back", revision=47)
        send(link, {"Page": None})
        flushed(97)
    print("Storage entry, volume renewal and cancellation, map/list focus, stale press and scope passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path, help="wdeck-home binary")
    parser.add_argument("out", type=Path, help="screenshot directory")
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-storage-ui-") as tmp:
        exercise(args.home.resolve(), args.out, Path(tmp))
