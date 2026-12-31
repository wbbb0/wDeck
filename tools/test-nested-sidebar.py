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
                art="", close={"Window": dict(window=100 + index, pid=200 + index,
                                               start_time=30 + index)},
                foreground=index == 0, attention=False)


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

    game = dict(card(1), id="game:pause-fixture", title="Pause fixture",
                subtitle="运行中", pause_run="run-1", close={"EndGame": dict(run="run-1")},
                foreground=True)
    other = dict(card(0), foreground=False)

    def tasks(game_card):
        send(link, {"Tasks": [other, game_card]})

    tasks(game)
    navigate("right", "y")
    expect(link, {"Pause": dict(id=game["id"], run="run-1", paused=True)}, 1)

    paused = dict(game, paused=True, subtitle="已暂停")
    tasks(paused)
    ping(101)
    with_status = shot("game-paused")
    tasks(dict(paused, subtitle=""))
    ping(102)
    without_status = shot("game-paused-no-subtitle")
    status = (484, 297, 626, 315)
    assert with_status.crop(status).tobytes() != without_status.crop(status).tobytes()
    tasks(paused)
    navigate("a")
    expect(link, {"Switch": dict(id=game["id"])}, 1)
    navigate("y")
    expect(link, {"Pause": dict(id=game["id"], run="run-1", paused=False)}, 1)

    # A right click selects the card and opens the same confirmation as X.
    tasks(game)
    navigate("left", "y")
    ping(103)
    xd("mousemove", 620, 125, "click", 3)
    shot("task-close-context")
    time.sleep(.25)
    navigate("y")
    expect(link, {"Close": dict(id=game["id"], action=game["close"])}, 1)
    navigate("a")
    expect(link, {"Switch": dict(id=game["id"])}, 1)

    # The corner hit area and the confirmation's button both accept a pointer tap.
    navigate("left")
    ping(104)
    xd("mousemove", 811, 30, "click", 1)
    shot("task-close-corner")
    time.sleep(.25)
    xd("mousemove", 785, 420, "click", 1)
    expect(link, {"Close": dict(id=game["id"], action=game["close"])}, 1)

    # A reused task id invalidates an open confirmation and its queued Y.
    navigate("x")
    game = dict(game, pause_run="run-2", close={"EndGame": dict(run="run-2")})
    tasks(game)
    navigate("y")
    ping(105)
    time.sleep(.24)
    navigate("a")
    expect(link, {"Switch": dict(id=game["id"])}, 1)

    navigate("x", "y")
    expect(link, {"Close": dict(id=game["id"], action=game["close"])}, 1)

    # A press on the corner cannot open a confirmation for a replacement run.
    xd("mousemove", 811, 30, "mousedown", 1)
    game = dict(game, pause_run="run-3", close={"EndGame": dict(run="run-3")})
    tasks(game)
    ping(106)
    xd("mouseup", 1)
    ping(107)
    navigate("y")
    expect(link, {"Pause": dict(id=game["id"], run="run-3", paused=True)}, 1)
    # A foreground pause commits Home underneath the same switcher. Selection
    # follows the run even after it loses the foreground flag.
    activation(2, False)
    tasks(dict(game, foreground=False, paused=True, subtitle="已暂停"))
    smoke["switcher_motion"](link, 2)
    ping(108)
    assert xd("getwindowfocus").strip() == str(window)
    navigate("y")
    expect(link, {"Pause": dict(id=game["id"], run="run-3", paused=False)}, 2)
    navigate("left")

    cards = [card(i) for i in range(14)]
    send(link, {"Tasks": cards})
    send(link, {"TaskMemory": dict(generation=2, system=None, entries=[
        dict(task=task["id"], anonymous=49152, swapped=0, estimated=False) for task in cards
    ])})
    navigate("down", "down", "right")
    ping(1)
    original = shot("switcher")
    send(link, {"TaskMemory": dict(generation=1, system=None, entries=[])})
    ping(109)
    assert original.tobytes() == shot("late-memory").tobytes()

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
    # A matching generation alone cannot refresh the covered grid.
    send(link, {"TaskMemory": dict(generation=2, system=None, entries=[])})
    ping(310)
    left = (0, 0, 610, 670)
    assert shot("covered-memory").crop(left).tobytes() == covered.crop(left).tobytes()
    xd("mouseup", 1)
    ping(31)
    xd("mousemove", 985, 24, "click", 1)
    send(link, {"Status": dict(clock="22:08", play_minutes=84, battery="84%", wifi_bars=2)})
    ping(311)
    updated = shot("nested-status")
    assert covered.crop((748, 0, 1280, 54)).tobytes() != updated.crop((748, 0, 1280, 54)).tobytes()
    navigate("left", "up", "up", "a")
    expect(link, {"Shelf": {"tab": "notices"}}, 2)
    expect(link, {"Open": "Power"}, 2)
    navigate("right", "left", "down", "right")
    expect(link, {"Shelf": {"tab": "controls"}}, 2)
    ping(32)
    assert covered.crop(left).tobytes() == original.crop(left).tobytes()
    assert covered.crop((800, 0, 1280, 670)).tobytes() != original.crop((800, 0, 1280, 670)).tobytes()

    # Neither pointer nor controller actions fall through to the visible cards.
    xd("mousemove", 180, 120, "click", 1)
    expect(link, "Quick", 2)
    navigate("a", "right")
    expect(link, {"Adjust": dict(revision=20, key="brightness", value="64", control_generation=8)}, 2)
    navigate("b", "rb")
    expect(link, {"Shelf": {"tab": "system"}}, 2)

    # Rebase without exposing an editor, even if a stale page still describes text controls.
    reordered = cards[1:3] + [cards[7]] + cards[3:7] + cards[8:]
    send(link, {"Status": {"keyboard_routing": True}})
    text = dict(page["fields"][0], key="label", label="旧文本字段", value="uneditable",
                control={"Text": {"limit": 64, "secret": False}})
    send(link, {"Page": dict(page, revision=21, id="rail.system", style="List", fields=[text], cursor="label")})
    ping(4)
    activation(3, True)
    send(link, {"Tasks": reordered})
    ping(41)
    text_page = shot("nested-no-editor")
    navigate("a")
    xd("mousemove", 975, 106, "click", 1)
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
    navigate("left", "down", "down")
    expect(link, {"Shelf": {"tab": "notices"}}, 3)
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
    xd("mousemove", 785, 111, "mousedown", 1)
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

    # A new tasks generation on the same host must discard both values
    # immediately, before a fresh sample or even a new list arrives.
    send(link, {"TaskMemory": dict(generation=4, entries=[
        dict(task=task["id"], anonymous=4194304, swapped=0, estimated=False)
        for task in reordered], system=dict(anonymous=1<<30, other=1<<30,
                                            compressed=None, available=3<<30))})
    ping(92)
    shown = shot("same-host-memory")
    activation(5, False)
    ping(93)
    cleared = shot("same-host-cleared")
    for box in (left, (750, 660, 1280, 720)):
        assert shown.crop(box).tobytes() != returned.crop(box).tobytes()
        assert cleared.crop(box).tobytes() == returned.crop(box).tobytes()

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


def exercise_grid_motion(link):
    motion = smoke["switcher_motion"]
    cards = [dict(card(i), close=None) for i in range(6)]
    anchor = cards[0]["id"]

    def fence(serial):
        send(link, {"Ping": serial})
        expect(link, {"Pong": serial})

    with smoke["motion_scanline"]() as red:
        width = len(red(.11))
        send(link, {"Tasks": cards})
        motion(link, 1, "hold_task", anchor, token=81)
        expect(link, {"TransitionDone": 81})
        motion(link, 1, "enter", anchor, anchor)
        time.sleep(.055)
        # Neither the moving substitute nor its hidden tile accepts a tap.
        xd("mousemove", width // 9, width // 12, "mousedown", 1, "mouseup", 1)
        fence(82)
        send(link, {"Tasks": [cards[1], cards[2], cards[0], *cards[3:]]})
        # The solid background above the title must arrive in the new
        # column before the static grid replaces the moving substitute.
        edge = width * 2 // 3
        end = time.monotonic() + .36
        spans = []
        while time.monotonic() < end:
            spans.append(red(.11)[edge:].count(37))
            time.sleep(.006)
        assert spans[-1] > width / 4, spans
        assert len({w for w in spans if 0 < w < spans[-1] - 2}) >= 2, spans

    # A press spanning a reorder must not activate either occupant.
    xd("mousedown", 1)
    send(link, {"Tasks": cards})
    fence(83)
    xd("mouseup", 1)
    fence(84)
    time.sleep(.12)
    xd("click", 1)
    expect(link, {"Switch": dict(id=anchor)})

    # Warm entries. Leave enough rows to scroll the source completely away.
    activate = smoke["activate_client"]
    cards.extend(dict(card(i), close=None) for i in range(6, 12))
    for generation, fraction in enumerate((.25, .5, .75), 2):
        activate(link, "switcher", generation - 1, active=False, visible=False)
        activate(link, "switcher", generation)
        send(link, {"Tasks": cards})
        token = 100 + generation
        motion(link, generation, "hold_task", anchor, token=token)
        expect(link, {"TransitionDone": token})
        motion(link, generation, "enter", anchor, anchor)
        time.sleep(.25 * fraction)
        if generation == 2:
            send(link, {"Tasks": [cards[1], cards[0], *cards[2:]]})
        else:
            for _ in range(3):
                send(link, {"Navigate": "down"})
            send(link, {"Navigate": "a"})
            expect(link, {"Switch": dict(id=cards[9]["id"])})
            if generation == 4:
                send(link, {"Tasks": cards[1:]})
        send(link, {"Navigate": "b"})
        expect(link, "Back")
        if generation < 4:
            motion(link, generation, "expand_task", anchor, anchor, anchor, token + 10)
            expect(link, {"TransitionDone": token + 10})
        else:
            # With the old source removed, the actual grid remains interactive.
            time.sleep(.27)
            send(link, {"Navigate": "a"})
            expect(link, {"Switch": dict(id=cards[9]["id"])})

    # A single moving tile must not expose the static selection's upper edge.
    activate(link, "switcher", 4, active=False, visible=False)
    activate(link, "switcher", 5)
    send(link, {"Tasks": cards[:1]})
    motion(link, 5, "hold_task", anchor, token=115)
    expect(link, {"TransitionDone": 115})
    with smoke["motion_scanline"]() as red:
        motion(link, 5, "enter", anchor, anchor)
        end = time.monotonic() + .36
        edges = []
        while time.monotonic() < end:
            # Read the edge first so a final settled frame between these
            # two reads never attributes its ring to a wider moving tile.
            edge = red(.006)[width // 6]
            span = red(.11).count(37)
            if span > width * .34:
                edges.append(edge)
            time.sleep(.006)
        assert edges and max(edges) <= 45, edges
        assert edge > 100, edge


def exercise_invalid_close(link):
    # The old confirmation is still visible when the task list changes.
    # Keyboard repeat and pointer release also belong to its original press.
    original = card(0)
    replacement = dict(card(1), pause_run="run-2")
    for serial, key in enumerate(("a", "y", "Return", "pointer"), 211):
        send(link, {"Tasks": [original, replacement]})
        send(link, {"Navigate": "left"})
        send(link, {"Navigate": "x"})
        time.sleep(.27)
        if key == "pointer":
            xd("mousemove", 785, 420, "mousedown", 1)
        send(link, {"Tasks": [replacement]})
        if key == "pointer":
            xd("mouseup", 1)
        elif key == "Return":
            xd("keydown", key)
            time.sleep(.75)
            xd("keyup", key)
        else:
            send(link, {"Navigate": key})
        time.sleep(.24)
        send(link, {"Ping": serial})
        expect(link, {"Pong": serial})
        if key == "y":
            send(link, {"Navigate": "y"})
            expect(link, {"Pause": dict(id=replacement["id"], run="run-2", paused=True)})
        else:
            if key == "Return":
                xd("key", key)
            else:
                send(link, {"Navigate": "a"})
            expect(link, {"Switch": dict(id=replacement["id"])})


def exercise_windows(link, output):
    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def fence(token):
        send(link, {"Ping": token})
        expect(link, {"Pong": token})

    def reply(request, revision):
        choices = [[20, "窗口 2"], [10, "窗口 1"], [30, "对话框 3"]]
        send(link, {"TaskWindows": dict(request=request, revision=revision,
                                        more=False, choices=choices)})

    def request():
        message = read(link)["command"]["TaskWindows"]
        assert message["id"] == multi["id"] and message["revision"] == 12, message
        return message["request"]

    multi = dict(card(0), windows=12, pause_run="run-1")
    single = dict(card(1), pause_run="run-2")
    send(link, {"Tasks": [multi, single]})
    time.sleep(.4)
    frame = ImageGrab.grab()
    if output is not None:
        frame.save(output / "window-hint.png")
    unit = min(frame.width / 960, frame.height / 540)
    xd("mousemove", round(158 * unit), frame.height - round(27 * unit), "click", 1)
    reply(request(), 12)
    time.sleep(.28)
    xd("mousemove", frame.width // 2, frame.height // 2 + round(46 * unit), "click", 1)
    expect(link, {"ChooseWindow": dict(id=multi["id"], revision=12, key=30)})
    nav("right", "select")
    fence(201)
    nav("left", "select")
    first = request()
    nav("b")
    reply(first, 12)
    nav("a")
    expect(link, {"Switch": dict(id=multi["id"])})
    xd("key", "Tab")
    second = request()
    assert first != second
    reply(second, 12)
    send(link, {"Tasks": [single, multi]})
    time.sleep(.26)
    if output is not None:
        ImageGrab.grab().save(output / "task-windows.png")
    xd("key", "Down", "Return")
    expect(link, {"ChooseWindow": dict(id=multi["id"], revision=12, key=10)})
    nav("select")
    reply(request(), 12)
    nav("b", "a")
    expect(link, {"Switch": dict(id=multi["id"])})
    # Losing the picker is not an explicit Back. A pending selection must
    # never turn into a switch or pause on the grid underneath it.
    for serial, (reason, key) in enumerate((
        ("removed", "a"), ("removed", "y"), ("revision", "a"),
        ("empty", "a"), ("removed", "Return"), ("removed", "pointer"),
    ), 202):
        send(link, {"Tasks": [multi, single]})
        nav("left", "select")
        token = request()
        if reason != "empty":
            reply(token, 12)
        time.sleep(.27)
        if key == "pointer":
            xd("mousemove", frame.width // 2, frame.height // 2, "mousedown", 1)
        if reason == "removed":
            send(link, {"Tasks": [single]})
        elif reason == "revision":
            send(link, {"Tasks": [single, dict(multi, windows=13)]})
        else:
            send(link, {"TaskWindows": dict(request=token, revision=12,
                                             more=False, choices=[])})
        if key == "pointer":
            xd("mouseup", 1)
        elif key == "Return":
            xd("keydown", key)
            time.sleep(.75)
            xd("keyup", key)
        else:
            nav(key)
        time.sleep(.24)
        fence(serial)
        target = single if reason == "removed" else multi
        if key == "y":
            nav("y")
            expect(link, {"Pause": dict(id=target["id"], run=target["pause_run"], paused=True)})
        else:
            if key == "Return":
                xd("key", key)
            else:
                nav("a")
            expect(link, {"Switch": dict(id=target["id"])})


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("switcher", type=Path)
    args.add_argument("--screenshots", type=Path)
    options = args.parse_args()
    if options.screenshots is not None:
        options.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-nested-sidebar-") as work:
        with client(options.switcher.resolve(), "switcher", Path(work), standby=True) as (link, _):
            link.settimeout(4)
            exercise_grid_motion(link)
        with client(options.switcher.resolve(), "switcher", Path(work)) as (link, window):
            link.settimeout(4)
            exercise_windows(link, options.screenshots)
            exercise_invalid_close(link)
        with client(options.switcher.resolve(), "switcher", Path(work)) as (link, window):
            link.settimeout(4)
            exercise(link, window, options.screenshots)
    print("Grid retargeting, window selection, task close and pause, nested sidebar input, card selection, old text rejection, and same-window transitions passed")


if __name__ == "__main__":
    main()
