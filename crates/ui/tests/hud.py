#!/usr/bin/env python3
"""WD_ISOLATED=1 xvfb-run -a python3 -B crates/ui/tests/hud.py target/debug"""
import ctypes
import os
from pathlib import Path
import runpy
import select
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
    last = ImageGrab.grab().convert("RGB")
    for _ in range(20):
        time.sleep(.05)
        current = ImageGrab.grab().convert("RGB")
        if not difference(last, current):
            return current
        last = current
    raise AssertionError(f"unsettled frame after ping {serial}")


def difference(a, b):
    return ImageChops.difference(a, b).getbbox()


def directions(link, blank, output=None):
    rows = [dict(title=title, steps=steps.split()) for title, steps in (
        ("多任务", "Up Right Down"), ("上一个应用", "Up Right Left"),
        ("主屏键盘", "Up Left Up"), ("切换静音", "Down Left Down"),
        ("免打扰", "Down Left Up"), ("返回主页", "Left Up Left"),
    )]
    unit = min(blank.width / 960, blank.height / 536)

    def hint(entries=rows, entered=0, mistake=False):
        send(link, {"DirectionHint": dict(rows=entries, entered=entered, mistake=mistake)})

    def capture(serial, name):
        image = shot(link, serial)
        if output:
            image.save(output / f"{theme}-{name}.png")
        return image

    for theme in ("dark", "light"):
        send(link, {"Theme": dict(light=theme == "light", quiet=True, reduced=True)})
        hint()
        full = capture(601, "full")
        panel = difference(blank, full)
        assert panel and max(panel[:2]) < 12 * unit and panel[3] > 220 * unit, panel
        xd("mousemove", round(130 * unit), round(60 * unit), "click", 1)
        hint(rows[:3], 1)
        subset = capture(602, "prefix")
        hint(rows[2:3], 2)
        last = capture(603, "one")
        assert panel[3] > difference(blank, subset)[3] > difference(blank, last)[3]
        assert difference(full.crop((0, 0, panel[2], round(72 * unit))),
                          subset.crop((0, 0, panel[2], round(72 * unit))))
        hint(mistake=True)
        warning = capture(604, "mistake")
        changed = difference(full, warning)
        assert changed and changed[3] < 40 * unit, changed
        time.sleep(.9)
        assert not difference(full, shot(link, 605))
        hint([])
        empty = capture(606, "empty")
        assert difference(empty, last) and difference(empty, blank)
        send(link, {"DirectionHint": None})
        assert not difference(blank, shot(link, 607))
        send(link, {"Theme": dict(light=theme == "light", reduced=True)})
        send(link, hud("vertical"))
        send(link, {"Toast": dict(id="0", generation=7, title="下载完成", body="已保存到下载目录",
                                  ticket=71, remaining_ms=5000, enter=False)})
        busy = shot(link, 608)
        hint()
        combined = capture(609, "hud")
        shifted = difference(busy, combined)
        assert shifted and shifted != panel, shifted
        assert not difference(blank.crop(shifted), busy.crop(shifted)), "overlapping panels"
        send(link, {"DirectionHint": None})
        assert not difference(busy, shot(link, 610))
        send(link, {"Toast": None})
        send(link, {"Hud": None})
        hint(mistake=True)
        send(link, {"DirectionHint": None})
        assert not difference(blank, shot(link, 611))
    send(link, {"Theme": {}})


def prepare_badge(binary, tmp, role):
    """A passive badge cannot draw a candidate or certify it before commit."""
    write = nested["smoke"]["write"]
    with client(binary, role, tmp) as (link, window):
        send(link, {"Theme": dict(light=False, quiet=True, reduced=True)})

        def badge(ticket, state):
            write(link, {"RemoteBadge": dict(ticket=ticket, keyboard=None,
                          badge=dict(service=99, dock="top_left", state=state))})

        # Same mapped host and position, so the previous placement is live
        # when the candidate arrives, even without a new layout pass.
        badge(1, "waiting")
        expect(link, {"BadgePresented": dict(service=99, ticket=1, visible=True)}, 1)
        prior = shot(link, 701, 1)
        for generation in (2, 3):
            target = dict(generation=generation, task=role, window=window, sidebar=False)
            write(link, {"PrepareFrame": target})
            expect(link, {"FramePrepared": target})
            write(link, {"Activation": dict(generation=generation, active=True,
                                             visible=True, task=role)})
            badge(generation, "connected")
            write(link, {"Ping": 702})
            expect(link, {"Pong": 702}, generation)
            reply = select.select([link], [], [], .25)[0]
            assert not difference(prior, ImageGrab.grab().convert("RGB")), "candidate leaked"
            assert not reply, "early badge proof"
            if generation == 2:
                write(link, {"CancelFrame": target})
                continue
            frame = dict(target=target, content=0)
            write(link, {"PresentFrame": frame})
            expect(link, {"FrameReady": frame}, generation)
            assert not select.select([link], [], [], .15)[0], "proof during handoff"
            write(link, {"CommitFrame": frame})
            expect(link, {"BadgePresented": dict(service=99, ticket=generation,
                                                 visible=True)}, generation)
            assert difference(prior, shot(link, 703, generation))


def remote_indicator(binary, tmp, role):
    generation = 2 if role == "shell" else 1

    def badge(state="waiting", dock="top_right", keyboard=None, ticket=1):
        send(link, {"RemoteBadge": dict(ticket=ticket, keyboard=keyboard,
              badge=dict(service=97, dock=dock, state=state))})

    def proof(ticket, visible=True):
        expect(link, {"BadgePresented": dict(service=97, ticket=ticket, visible=visible)}, generation)

    def capture(serial, name=None):
        image = shot(link, serial, generation)
        if name and os.environ.get("WD_HUD_OUT"):
            image.save(Path(os.environ["WD_HUD_OUT"]) / f"{role}-{name}.png")
        return image

    with client(binary, role, tmp) as (link, window):
        if role == "shell":
            send(link, {"Activation": dict(generation=2, active=False, visible=True, task="home")})
        else:
            send(link, {"Tasks": [card(i) for i in range(9)]})
        send(link, {"Theme": dict(light=False, quiet=True, reduced=True)})
        blank = capture(601)
        unit = min(blank.width / 960, blank.height / 536)
        badge()
        proof(1)
        waiting = capture(602, "waiting")
        box = difference(blank, waiting)
        assert box and abs((box[2] - box[0])/unit - 112) < 2, box
        badge("connected")
        connected = capture(603)
        badge("paused")
        paused = capture(604, "paused")
        assert difference(blank, connected) == difference(blank, paused) == box
        assert difference(connected, paused) and difference(waiting, connected)
        badge("active")
        time.sleep(.12)
        assert difference(ImageGrab.grab().convert("RGB"), connected)
        time.sleep(.5)
        assert not difference(connected, capture(605))
        # No presentation fence for state or dock changes on the same ticket.
        badge("connected", keyboard="top")
        lower = difference(blank, capture(606))
        assert lower and lower[1] > blank.height/2, lower
        badge("connected", keyboard="bottom")
        assert not difference(connected, capture(607))
        badge("connected")
        panel = hud(dock="top_right")
        panel["Hud"]["transparency"] = 100
        send(link, panel)
        stacked = capture(608, "stacked")
        send(link, {"RemoteBadge": None})
        solo = capture(609)
        delta = difference(stacked, solo)
        assert delta and delta[1] >= box[1] + 36*unit, delta
        badge("connected", ticket=2)
        proof(2)
        assert not difference(stacked, capture(610))
        send(link, {"Hud": None})
        assert not difference(connected, capture(611))
        send(link, {"Theme": dict(light=True, quiet=True, reduced=True)})
        badge("paused", "bottom_left", ticket=2)
        capture(612, "light")
        if role == "shell":
            # Losing visibility revokes and restores the same service ticket.
            for shown in [False, True]:
                send(link, {"Activation": dict(generation=generation, active=False, visible=shown, task="home")})
                proof(2, shown)
        else:
            assert int(xd("getwindowfocus")) == window
            send(link, {"Navigate": "right"})
            send(link, {"Navigate": "a"})
            expect(link, {"Switch": dict(id=card(1)["id"])}, generation)
            badge("connected", ticket=2)
            capture(613)
            # The badge covers the upper-right task's body, below its close button.
            xd("mousemove", (box[0]+box[2])//2, (box[1]+box[3])//2, "click", 1)
            expect(link, {"Switch": dict(id=card(2)["id"])}, generation)
        send(link, {"RemoteBadge": None})


def shell(binary, tmp):
    display = runpy.run_path(str(TOOLS / "fixtures/x11_window.py"))["Display"]()
    try:
        target = display.window("hud-target", 1337)
        with client(binary, "shell", tmp) as (link, _):
            send(link, {"Activation": dict(generation=2, active=False, visible=True, task="home")})
            xd("windowfocus", "--sync", target)
            blank = shot(link, 1)
            directions(link, blank)
            assert display.focused(target), "direction hints stole focus"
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
        send(link, hud(dock="bottom_right"))
        bottom = difference(original, shot(link, 52, 1))
        assert bottom and abs(original.height - bottom[3] - 62*unit) < 3, bottom
        send(link, {"Hud": None})
        assert not difference(original, shot(link, 18, 1))
        assert int(xd("getwindowfocus")) == window
        send(link, {"Navigate": "a"})
        expect(link, {"Switch": {"id": cards[1]["id"]}}, 1)


def frames(seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        yield ImageGrab.grab().convert("RGB")
        time.sleep(.008)


def sidebar_edge(delta, unit):
    # At mid-height the rail and its divider can exactly match a gap and
    # card border in Switcher. The status bar crosses the uniform strip
    # above the first card (6 units) and the HUD (8 units) on both hosts.
    strip = delta.crop((0, 0, delta.width, max(1, round(4 * unit)))).getbbox()
    return strip[0] if strip else delta.width


def check_sidebar_frame(delta, unit, role, dock=None):
    edge = sidebar_edge(delta, unit)
    grid = role == "switcher"
    dock = dock or ("top_right" if grid else "bottom_right")
    bottom = delta.height - round(55 * unit) if grid else delta.height
    box = delta.crop((0, 0, edge - 2, bottom)).getbbox()
    assert box, (role, dock, edge)
    offset = edge - box[2] if dock.endswith("right") else box[0]
    assert abs(offset - 8 * unit) < 4, (role, dock, edge, box)
    width, height = (214, 216) if grid else (415, 32)
    margin = box[1] if dock.startswith("top") else delta.height - box[3]
    assert abs(margin - 8 * unit) < 3, (role, edge, box)
    assert abs(box[2] - box[0] - width * unit) < 3, (role, edge, box)
    assert abs(box[3] - box[1] - height * unit) < 3, (role, edge, box)
    return edge


def close_to_hud(binary, tmp):
    with client(binary, "shell", tmp) as (link, _):
        passive = dict(active=False, visible=True, task="shell")
        send(link, {"Activation": dict(passive, generation=2)})
        blank = shot(link, 501)
        u = min(blank.width / 960, blank.height / 536)
        for i, dock in enumerate(("top_left", "top_right", "bottom_left", "bottom_right")):
            generation = 3 + 2 * i
            page = nested["quick_page"](30 + i, 60, 70, 0, "rail.controls", "brightness")["Page"]
            send(link, hud(dock=dock))
            send(link, {"Activation": dict(passive, generation=generation, active=True)}, page=page)
            opened = shot(link, 502 + i, generation)
            edge = check_sidebar_frame(ImageChops.difference(blank, opened), u, "shell", dock)
            assert abs(edge - blank.width + 402*u) < 3
            closing = dict(generation=generation, destination="home", direction=0, token=71 + i)
            send(link, {"Transition": closing})
            for frame in frames(2):
                check_sidebar_frame(ImageChops.difference(blank, frame), u, "shell", dock)
                if select.select([link], [], [], 0)[0]:
                    break
            expect(link, {"TransitionDone": 71 + i}, generation)
            # Session keeps the mapped host visible and withdraws sidebar input.
            send(link, {"Activation": dict(passive, generation=generation + 1)})
            send(link, hud(dock=dock, fps=601))
            edges = [check_sidebar_frame(ImageChops.difference(blank, frame), u, "shell", dock)
                     for frame in frames(.4)]
            assert edges and edges[-1] == blank.width, (dock, edges)
        print("All four HUD corners held through the complete sidebar return", flush=True)


def motion(binary, tmp, role):
    # Give software X11 time to capture intermediate frames even under load.
    # Keep these checks separate from the normal-speed regression above.
    with client(binary, role, tmp) as (link, window):
        grid = role == "switcher"
        if grid:
            # The exposed rail moves past two vertically aligned close
            # buttons. Both belong to the covered, inactive grid.
            cards = [card(i) if i in (1, 4) else dict(card(i), close=None) for i in range(6)]
            send(link, {"Tasks": cards})
        else:
            send(link, {"Activation": dict(generation=2, active=False, visible=True, task="home")})
        time.sleep(.95)
        blank = ImageGrab.grab().convert("RGB")
        w, h = blank.size
        u = min(w / 960, h / 536)
        right = w - 8 * u
        panel = hud("vertical", "top_right") if grid else hud(dock="bottom_right")
        if grid:
            panel["Hud"]["items"] = ["fps", "frame_time", "gpu", "gpu_frame", "cpu", "battery"]
        send(link, panel)
        first = [b for f in frames(.4) if (b := difference(blank, f))]
        assert first and all(abs(b[2] - right) < 3 for b in first), first
        if grid:
            assert all(b[3] < h - 54 * u for b in first), first
        else:
            assert all(abs(b[3] - (h - 8 * u)) < 3 for b in first), first
            # Reverse during a corner change, including repeated reading updates.
            send(link, hud(dock="bottom_left"))
            outward = []
            for frame in frames(.55):
                b = difference(blank, frame)
                assert b, "lost HUD during travel"
                outward.append(b[0])
                if b[0] < first[-1][0] * .7:
                    break
            assert 15 * u < outward[-1] < first[-1][0] * .7, outward
            send(link, hud(dock="bottom_right"))
            back = []
            for i, frame in enumerate(frames(.85)):
                b = difference(blank, frame)
                assert b
                back.append(b[0])
                if i % 3 == 0:
                    send(link, hud(dock="bottom_right", fps=600+i))
            assert min(back) > 10 * u and abs(back[-1] - first[-1][0]) < 3, back
            assert any(min(back) + 5 < x < back[-1] - 5 for x in back), back
            print("Dock reversal", outward[-1], min(back), back[-1], flush=True)
            send(link, {"Theme": dict(light=True, reduced=True)})
            for layout in ("horizontal", "compact", "vertical"):
                for dock in ("top_left", "bottom_right", "bottom_left", "top_right"):
                    send(link, hud(layout, dock))
                    box = difference(blank, shot(link, 51))
                    assert box, (layout, dock)
                    dx = w - box[2] if dock.endswith("right") else box[0]
                    dy = h - box[3] if dock.startswith("bottom") else box[1]
                    assert max(abs(dx-8*u), abs(dy-8*u)) < 3, (layout, dock, box)
            send(link, hud())
            time.sleep(.2)
            send(link, {"Theme": dict(light=True)})
            # The right end of the panel remains visible beside the indicator.
            strip = (round(300*u), 0, round(370*u), round(130*u))
            for level in (dict(percent=60, muted=False), None):
                send(link, {"VolumeIndicator": level})
                heights = [difference(blank.crop(strip), f.crop(strip))[1] / u for f in frames(.6)]
                assert any(12 < y < 66 for y in heights), heights
                assert abs(heights[-1] - (70 if level else 8)) < 2, heights
            send(link, hud(dock="bottom_right"))
            time.sleep(.85)

        page = nested["quick_page"](12, 60, 70, 0, "rail.controls", "brightness")["Page"]
        activation = dict(generation=3, active=True, visible=True, task=role, sidebar=grid)
        send(link, {"Activation": activation}, page=page)

        def trace(seconds):
            return [check_sidebar_frame(ImageChops.difference(blank, frame), u, role)
                    for frame in frames(seconds)]

        opened = trace(.8)
        assert abs(opened[-1] - w + 402 * u) < 3, opened
        assert any(opened[-1] + 4 < x < w - 4 for x in opened), opened
        closing = dict(generation=3, destination="switcher" if grid else "home", direction=0, token=73)
        send(link, {"Transition": closing})
        retreat = trace(.17)
        send(link, {"Transition": dict(closing, token=0, destination="")})
        reverse = trace(.8)
        assert opened[-1] + 5 < max(retreat + reverse) < w - 3, (retreat, reverse)
        assert abs(reverse[-1] - opened[-1]) < 3, reverse
        print(role, "sidebar edge", min(opened), max(opened), max(retreat), reverse[-1], flush=True)
        assert int(xd("getwindowfocus")) == window
        # Click through the middle of the HUD to the sidebar's outside target.
        x = opened[-1] - round((115 if grid else 215)*u)
        y = round(115*u) if grid else h - round(24*u)
        xd("mousemove", x, y, "click", 1)
        expect(link, "Quick", 3)
        if not grid:
            # A short floating reader occupies only the top right.
            reader = dict(page, id="popup.warnings", title="系统警告", revision=13,
                          body="存储空间不足", fields=[], style="Reader")
            send(link, {"Page": reader})
            time.sleep(.6)
            bottom = (0, h-round(50*u), w, h)
            settled = ImageGrab.grab().convert("RGB")
            box = difference(blank.crop(bottom), settled.crop(bottom))
            assert box and abs(box[2] - right) < 3, box
            send(link, {"Theme": dict(light=True, reduced=True)})
            time.sleep(.3)
            send(link, hud(dock="bottom_left"))
            left = [difference(blank.crop(bottom), f.crop(bottom)) for f in frames(.25)]
            assert left and left[-1][0] < 12*u, left
            assert all(b[0] < 12*u or abs(b[2] - right) < 3 for b in left), left


def feedback_motion(binary, tmp):
    with client(binary, "shell", tmp) as (link, _):
        send(link, {"Activation": dict(generation=2, active=False, visible=True, task="home")})
        time.sleep(.4)
        blank = ImageGrab.grab().convert("RGB")
        w, h = blank.size
        u = min(w / 960, h / 536)
        panel = hud("vertical", "bottom_right")
        panel["Hud"]["items"] = ["fps", "frame_time", "gpu", "gpu_frame", "cpu", "battery"]
        send(link, panel)
        page = nested["quick_page"](12, 60, 70, 0, "rail.controls", "brightness")["Page"]
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task="shell")}, page=page)
        time.sleep(1.)
        send(link, {"Message": "Saved"})
        time.sleep(1.)
        # Feedback stays live while the sidebar retreats and reverses.
        # Sample the graph to the left of both moving surfaces.
        closing = dict(generation=3, token=71, destination="home", direction=0)
        send(link, {"Transition": closing})
        returning = False
        gaps = []
        for frame in frames(1.6):
            delta = ImageChops.difference(blank, frame)
            edge = sidebar_edge(delta, u)
            side = (w - edge) / u
            if not returning and side < 355:
                send(link, {"Transition": dict(closing, token=0, destination="")})
                returning = True
            if side >= 300:
                x = round(460 * u)
                graph = delta.crop((x, 0, x+1, h)).getbbox()
                assert graph, side
                gaps.append((h - graph[3]) / u - 119)
            if returning and side > 398:
                break
        assert returning and side > 398 and gaps and all(6 <= gap <= 10 for gap in gaps), (side, gaps)
        print("Feedback reversal gaps", min(gaps), max(gaps), flush=True)


def landing_motion(binary, tmp, left=False):
    with client(binary, "shell", tmp) as (link, _):
        send(link, {"Tabs": {"tab": "notices"}})
        send(link, {"Activation": dict(generation=2, active=False, visible=True, task="shell")})
        time.sleep(.8)
        blank = ImageGrab.grab().convert("RGB")
        w, h = blank.size
        u = min(w / 960, h / 536)
        panel = hud(dock="top_left" if left else "top_right")
        if left:
            panel["Hud"]["items"].append("cpu")
        send(link, panel)
        send(link, {"Toast": dict(id="0", generation=7, title="Task", body="OK",
                                  ticket=71, remaining_ms=5000, enter=False)})
        time.sleep(.55)
        key = "notices.open.0"
        page = nested["quick_page"](32, 40, 40, 0, "rail.notices", key)["Page"]
        row = dict(page["fields"][2], key=key, icon="", label="Task", value="App",
                   detail="OK", control="Action")
        page.update(title="Inbox", style="Feed", notice_banner=7, body="OK",
                    notice_expanded=key, cursor_request=1, fields=[row, dict(row, key="notices.close")])
        send(link, {"Toast": None})
        send(link, {"Page": page})
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task="shell")})
        closing = dict(generation=3, destination="home", direction=0, token=91)
        phase = 0
        gaps = []
        for frame in frames(1.8):
            delta = ImageChops.difference(blank, frame)
            edge = sidebar_edge(delta, u)
            progress = (w - edge) / (402*u)
            if phase == 0 and .48 < progress < .9:
                send(link, {"Transition": closing})
                phase = 1
            elif phase == 1 and progress < .3:
                send(link, {"Transition": dict(closing, token=0, destination="")})
                phase = 2
            if left and .05 < progress < .95:
                # The wide panel and the landing card clear each other near
                # 17%. Check the whole approach, including the return trip.
                x = round(100*u)
                y = delta.crop((x, 0, x+1, h)).getbbox()[1] / u
                clearance = 83*progress - 14
                below = (104 + 36*progress)*max(0, min(1, 1 - clearance / 65))
                gaps.append(y - below)
            elif not left and .25 < progress < .7:
                # One column crosses the HUD only, another crosses both.
                x = round(edge - 350*u)
                y = delta.crop((x, 0, x+1, h)).getbbox()[1]
                x = round(edge - 30*u)
                header = delta.crop((x, 0, x+1, y)).getbbox()
                gaps.append((y - header[3]) / u if header else -1)
            if not left and progress >= .98:
                # Retiring the moving card must not resurrect the old banner.
                assert abs((edge - delta.getbbox()[0]) / u - 423) < 2
        assert phase == 2 and gaps and all(6 <= gap <= 10 for gap in gaps), (phase, gaps)
        print("Landing reversal gaps", min(gaps), max(gaps), flush=True)


def task_motion(binary, tmp):
    with client(binary, "switcher", tmp) as (link, _):
        cards = [card(i) for i in range(7)]
        send(link, {"Tasks": cards})
        time.sleep(1.)
        original = shot(link, 1, 1)
        u = min(original.width / 960, original.height / 536)
        panel = hud("vertical")
        panel["Hud"].update(items=["fps", "frame_time", "gpu", "gpu_frame", "cpu", "battery"],
                            transparency=0)
        send(link, panel)
        frame = shot(link, 2, 1)
        box = difference(frame, original)
        assert abs(box[1]/u - 8) < 2 and abs(box[3]/u - 224) < 2, box
        # The opaque interior stays fixed to the left of all three columns.
        sub = tuple(round(v*u) for v in (24, 12, 210, 220))
        strip = frame.crop(sub)
        xd("mousemove", round(340*u), round(340*u), "mousedown", 1)
        for n in (25, 51, 52, 80, 115, 160, 210, 243):
            xd("mousemove", round(340*u), round((340-n)*u))
            time.sleep(.08)
            sample = ImageGrab.grab().convert("RGB")
            assert not difference(sample.crop(sub), strip), n
        assert difference(frame, sample)
        xd("mousemove", round(340*u), round(340*u), "sleep", .2, "mouseup", 1)
        time.sleep(.6)
        panel["Hud"].update(dock="bottom_left")
        send(link, panel)
        for sample in frames(.45):
            if difference(sample.crop(sub), strip):
                xd("mousemove", round(104*u), round(170*u), "click", 1)
                expect(link, {"Switch": dict(id=cards[0]["id"])}, 1)
                break
        else:
            raise AssertionError("missing vertical travel")


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display.")
    binaries = Path(sys.argv[1]).resolve()
    with tempfile.TemporaryDirectory(prefix="wdeck-hud-") as root:
        for role in ("shell", "switcher"):
            prepare_badge(binaries / f"wdeck-{role}", Path(root), role)
            remote_indicator(binaries / f"wdeck-{role}", Path(root), role)
        shell(binaries / "wdeck-shell", Path(root))
        close_to_hud(binaries / "wdeck-shell", Path(root))
        switcher(binaries / "wdeck-switcher", Path(root))
        os.environ["SLINT_SLOW_ANIMATIONS"] = "3"
        motion(binaries / "wdeck-shell", Path(root), "shell")
        motion(binaries / "wdeck-switcher", Path(root), "switcher")
        task_motion(binaries / "wdeck-switcher", Path(root))
        os.environ["SLINT_SLOW_ANIMATIONS"] = "4"
        feedback_motion(binaries / "wdeck-shell", Path(root))
        landing_motion(binaries / "wdeck-shell", Path(root))
        landing_motion(binaries / "wdeck-shell", Path(root), left=True)
    print("HUD updates, layout, avoidance, focus, clear and task selection passed")
