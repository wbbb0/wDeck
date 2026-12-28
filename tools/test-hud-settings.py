#!/usr/bin/env python3
"""Replay Session's synthetic HUD editor pages in a real Settings window on Xvfb."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import sys
import tempfile

from PIL import ImageGrab

sys.path.insert(0, str(Path(__file__).resolve().with_name("check-focus")))
import host_smoke as host

# The host helper accepts the typed management role. Its UI driver provides
# the normal framing, command queue, X11 input and redraw fences.
ui = host.driver
send, read, xd = ui["send"], ui["read"], ui["xd"]


def exercise(link, window, x, size, pages, output):
    width, height = size
    unit = min(width / 960, height / 536)
    task = "app:00000000-0000-4000-8000-000000000001"
    target = dict(window=window, task=task, sidebar=False, generation=1)
    frame = dict(target=target, content=1)
    send(link, {"PrepareFrame": target})
    ui["frame_reply"](link, "FramePrepared", target)
    send(link, {"Activation": dict(task=task, active=True, visible=True, generation=1)})
    send(link, {"Page": pages[0]})
    send(link, {"PresentFrame": frame})
    ui["frame_reply"](link, "FrameReady", frame)
    send(link, {"CommitFrame": frame})
    ui["browse_applied"](link)

    current = pages[0]
    replies = iter(pages[1:])

    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def expect(key, value=""):
        nonlocal current
        command = read(link)["command"]
        wanted = {"Field": dict(revision=current["revision"], key=key, value=value)}
        assert command == wanted, (command, wanted)
        current = next(replies)
        send(link, {"Page": current})
        ui["browse_applied"](link)  # A duplicated command must fail this fence.

    def move(px, py):
        return ("mousemove", "--window", window, round(px * unit), round(py * unit))

    def click(px, py):
        xd(*move(px, py), "click", 1, "sleep", .08)

    def preview(layout, save=False):
        assert current["hud_editor"]["layout"] == layout
        # Exclude the tabs, focus ring and footer. The panel itself must
        # change when the catalog order changes, and survive a round trip.
        region = ((280, 150, 680, 202) if layout == "horizontal" else
                  (14, 148, 306, height / unit - 62))
        box = tuple(round(p * unit) for p in region)
        ui["settled_content"](box)
        assert x.keyboard() == window
        image = ImageGrab.grab(bbox=(0, 0, width, height)).convert("RGB")
        assert image.size == size, image.size
        panel = image.crop(box)
        low, high = panel.convert("L").getextrema()
        assert high - low > 40, (layout, "missing preview")
        if save and output:
            image.save(output / f"hud-settings-{width}x{height}-{layout}.png")
        return panel.tobytes()

    # Select GPU, then touch the noninteractive preview. While held,
    # neither a shoulder command nor the center tab may change pages.
    horizontal = preview("horizontal", save=True)
    nav("down")
    ui["browse_applied"](link)
    click(480, 176)
    assert x.keyboard() == window
    nav("x", "up", "rb")
    ui["browse_applied"](link)
    click(480, 88)
    ui["browse_applied"](link)
    nav("x")
    expect("hud.gpu", "before:hud.fps")
    moved = preview("horizontal")
    assert moved != horizontal, "horizontal preview ignored the reordered readings"

    # Leave CPU selected on the first tab. The compact template uses a
    # left-hand preview and a smaller, board-local pair of columns.
    nav("down", "down", "rb")
    expect("hud.tab.1")
    compact = preview("compact", save=True)
    # Drag the first hidden row by its handle into slot two on the left.
    xd(*move(903, 191), "mousedown", 1)
    try:
        xd("sleep", .06, *move(816, 206), "sleep", .06, *move(478, 251), "sleep", .08)
        nav("lb")
        ui["browse_applied"](link)
    finally:
        xd("mouseup", 1)
    expect("hud.gpu_frame", "before:hud.frame_time")
    added = preview("compact")
    assert added != compact, "cross-column drop did not update the compact preview"

    click(682, 88)  # Direct pointer selection on the third tab.
    expect("hud.tab.2")
    vertical = preview("vertical", save=True)
    assert vertical != added, "compact projection leaked into the curve tab"
    # Enable all four hidden rows from the bottom. Exercise both new chip
    # temperatures alongside the old battery reading, then undo each move.
    extra = ["gpu_temperature", "cpu_temperature", "battery", "temperature"]
    for key in extra:
        nav("right", "rt", "a")
        expect(f"hud.{key}")
    assert current["hud_editor"]["items"][-4:] == extra
    assert preview("vertical") != vertical
    for key in reversed(extra):
        nav("left", "rt", "a")
        expect(f"hud.{key}")
    assert preview("vertical") == vertical
    send(link, {"Page": pages[1]})  # Delayed reply for a different template.
    ui["browse_applied"](link)
    nav("lb")
    expect("hud.tab.1")
    assert preview("compact") == added
    click(160, height / (2 * unit) + 43)
    assert x.keyboard() == window
    nav("a")  # The dragged reading must still be selected.
    expect("hud.gpu_frame")
    assert preview("compact") == compact

    click(151, 88)  # Click the shared LB prompt.
    expect("hud.tab.0")
    assert preview("horizontal") == moved
    nav("up", "x", "up", "x")  # CPU -> FPS, then move FPS before GPU.
    expect("hud.fps", "before:hud.gpu")
    assert preview("horizontal") == horizontal
    assert next(replies, None) is None
    ui["browse_applied"](link)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("fixture", type=Path, help="WD_HUD_SETTINGS_FIXTURE from sidebar_actor_hud_settings")
    parser.add_argument("output", type=Path, nargs="?", help="optional temporary screenshot directory")
    parser.add_argument("--size", choices=("1024x768", "1280x720"), help="expected Xvfb screen")
    args = parser.parse_args()
    if os.environ.get("WD_ISOLATED") != "1":
        parser.error("requires the isolated Xvfb environment from tools/check-linux")
    pages = json.loads(args.fixture.read_text(encoding="utf-8"))
    assert pages and all(p["id"].startswith("hud.editor.") and p["hud_editor"] for p in pages)
    assert all(a["revision"] < b["revision"] for a, b in zip(pages, pages[1:]))
    size = tuple(map(int, xd("getdisplaygeometry").split()))
    assert size in ((1024, 768), (1280, 720)), size
    if args.size:
        assert args.size == f"{size[0]}x{size[1]}", (args.size, size)
    if args.output:
        args.output.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-hud-settings-") as tmp, closing(
        host.X11(os.environ["DISPLAY"])
    ) as x, host.client(args.home.resolve(strict=True), tmp, host.hello({"app": "settings"})) as (proc, link):
        window = read(link)["command"]["Online"]["window"]
        assert x.word(window, "_NET_WM_PID") == proc.pid
        assert x.word(window, "_WDECK_CLIENT") == 902617
        xd("windowfocus", "--sync", window)
        attrs = x.attrs(window)
        assert (attrs.x, attrs.y, attrs.width, attrs.height) == (0, 0, *size)
        exercise(link, window, x, size, pages, args.output)
    assert proc.returncode == 0, proc.returncode
    print(f"Settings HUD tabs, catalog drag, preview and focus passed at {size[0]}x{size[1]}")


if __name__ == "__main__":
    main()
