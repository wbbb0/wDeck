"""Original desktop assets across Home, refresh, launch and task fallback."""
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

from PIL import Image, ImageGrab

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
send, read = smoke["send"], smoke["read"]
PINK, GREEN, BLUE = (239, 17, 139), (7, 221, 71), (26, 63, 251)


def rendered(out, label, *colors, absent=()):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        frame = ImageGrab.grab().convert("RGB")
        counts = dict((rgb, count) for count, rgb in frame.getcolors(frame.width * frame.height))
        if all(counts.get(c, 0) > 80 for c in colors) and not any(counts.get(c, 0) for c in absent):
            break
        time.sleep(.04)
    else:
        frame.save(out / f"{label}-failed.png")
        raise AssertionError((label, [counts.get(c) for c in (PINK, GREEN, BLUE)]))
    frame.save(out / f"{label}.png")


def exercise(bin_dir, tmp, out):
    root = tmp / "share"
    os.environ.update(HOME=str(tmp), XDG_DATA_HOME=str(root), XDG_DATA_DIRS=str(tmp / "empty"),
                      XDG_CONFIG_HOME=str(tmp / "config"))
    icons = root / "icons/hicolor/48x48/apps"
    icons.mkdir(parents=True)
    Image.new("RGB", (64, 64), PINK).save(icons / "client.png")
    (icons / "alias.png").symlink_to("client.png")
    (icons / "sample.png").write_bytes(b"bad png")
    (icons / "sample.svg").write_text(
        '<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20">'
        '<rect width="40" height="20" fill="#07dd47"/></svg>')
    steam = dict(id=":steam", title="Steam", icon="alias", running=False, frequent=True,
                 last_access=10, summary="")
    apps = [dict(id=f"fixture-{i}", title=f"Test {i}", icon=icon, running=False, frequent=i < 2,
                 last_access=0, summary="") for i, icon in enumerate(["sample", "missing"] + ["sample"] * 120)]
    model = dict(apps=[steam, *apps], icons=dict(revision=1), blurred_apps=[])

    with smoke["client"](bin_dir / "wdeck-home", "home", tmp) as (link, _):
        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        send(link, {"Library": dict(games=[], **model)})
        send(link, {"HomeTab": "apps"})
        rendered(out, "frequent", PINK, GREEN, absent=[BLUE])
        nav("a")
        assert read(link)["command"] == {"Open": "Steam"}
        nav("right", "x")
        assert read(link)["command"] == "Refresh"
        Image.new("RGB", (64, 64), BLUE).save(icons / "client.png")
        Image.new("RGB", (64, 64), BLUE).save(icons / "missing.png")
        model["icons"]["revision"] = 2
        send(link, {"Applications": model})
        send(link, {"Theme": dict(light=True, reduced=True)})
        rendered(out, "refreshed", BLUE, GREEN, absent=[PINK])
        nav("a")
        assert read(link)["command"] == {"LaunchApplication": dict(id="fixture-0")}
        nav(*(["down"] * 7))
        rendered(out, "scrolled", GREEN, absent=[BLUE, PINK])
        nav(*(["up"] * 7))
        rendered(out, "restored", GREEN, BLUE)
        nav("x", "left", "a")
        assert read(link)["command"] == {"Open": "Steam"}
        visual = dict(kind="launch_waiting", source="home", anchor="steam",
                      launch=dict(title="Steam", status="正在启动…", art=dict(icon="alias")))
        send(link, {"Transition": dict(generation=1, token=0, destination="", direction=0,
                                       visual=visual)})
        rendered(out, "launch", BLUE, absent=[GREEN])
        steam["icon"] = "sample"
        model["icons"]["revision"] = 3
        send(link, {"Applications": model})
        rendered(out, "launch-refresh", GREEN, absent=[BLUE])

    with smoke["client"](bin_dir / "wdeck-switcher", "switcher", tmp) as (link, _):
        cards = [dict(id=key, title=key, subtitle="", art=icon, foreground=False,
                      attention=False, icon_revision=2, paused=i == 1)
                 for i, (key, icon) in enumerate([("steam", "alias"), ("app:fixture-0", "sample")])]
        send(link, {"Tasks": cards})
        rendered(out, "tasks", BLUE, GREEN)


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    output = Path(sys.argv[2]).resolve()
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(sys.argv[1]).resolve(), Path(directory), output)
