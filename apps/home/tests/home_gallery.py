"""Exercise Home system entries and the application grid on a private Xvfb display."""
import os
from pathlib import Path
import runpy
import sys
import tempfile

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
send, read, key, xd = (smoke[k] for k in ("send", "read", "key", "xd"))


def exercise(link, win, out):
    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def opened(route):
        actual = read(link, anchors=True)["command"]
        assert actual == {"Open": route}, (route, actual)

    def fence():
        send(link, {"Ping": 17})
        actual = read(link)["command"]
        assert actual == {"Pong": 17}, actual

    steam = dict(id=":steam", title="Steam", icon="", summary="", running=False,
                 frequent=True, last_access=0)
    send(link, {"Library": dict(games=[], apps=[steam])})
    send(link, {"Theme": dict(light=False, reduced=True)})
    nav("rb", "rb", "a")
    opened("Layouts")
    for direction, route in [
        ("right", "Updates"), ("down", "System"), ("left", {"Files": None}),
        ("down", "Disk"), ("right", "Gallery"),
    ]:
        nav(direction, "a")
        opened(route)

    # Returning to the same Home surface must retain the gallery focus.
    smoke["activate_client"](link, "home", 2, active=False, visible=False)
    nav("a")
    fence()
    smoke["activate_client"](link, "home", 3)
    # X11 input and socket events are independent. Wait for CommitFrame.
    fence()
    key("Return")
    opened("Gallery")
    for light in (False, True):
        send(link, {"Theme": dict(light=light, reduced=True)})
        nav("lt", "right", "down", "down")
        fence()
        frame = smoke["screenshot"](out, "system-light" if light else "system-dark")
        x, y = smoke["header_coordinates"](frame, (720, 400))
        nav("left")
        fence()
        xd("mousemove", x, y, "mousedown", 1, "mousemove", x, y - 50,
           "sleep", .06, "mousemove", x, y, "mouseup", 1)
        fence()
        xd("click", 1)
        opened("Gallery")
        xd("click", 5)
        key("Return")
        opened("Gallery")
        xd("click", 4)
        key("Down", "Return")
        opened("Downloads")
        smoke["screenshot"](out, "downloads-light" if light else "downloads-dark")
        x, y = smoke["header_coordinates"](frame, (250, 410))
        xd("mousemove", x, y, "click", 3)
        fence()
        xd("click", 1)
        opened("Downloads")
        nav("lt", "right", "down", "down", "a")
        opened("Gallery")

    # Neither system shortcut has a context menu. A still opens the same tool.
    for point, route in [((720, 400), "Gallery"), ((250, 280), {"Files": None})]:
        if route != "Gallery":
            nav("up", "left")
        nav("y")
        fence()
        x, y = smoke["header_coordinates"](frame, point)
        xd("mousemove", x, y, "click", 3)
        fence()
        nav("a")
        opened(route)
    nav("b", "lb")
    for all_apps in (False, True):
        if all_apps:
            nav("x")
            assert read(link)["command"] == "Refresh"
        nav("right", "right")
        fence()
        smoke["screenshot"](out, "all-apps" if all_apps else "frequent-apps")
        nav("a")
        assert read(link)["command"] == {"Open": "Steam"}
    nav("y", "down", "a")
    assert read(link)["command"] == {"PreviewBlur": dict(id=":steam", blurred=True)}
    nav("y", "a")
    assert read(link)["command"] == {"ShowInFrequent": dict(id=":steam", show=False)}
    steam["frequent"] = False
    send(link, {"Applications": dict(apps=[steam], blurred_apps=[":steam"])})
    nav("x", "down", "rt", "y", "a")
    fence()
    frame = smoke["screenshot"](out, "empty-frequent")
    x, y = smoke["header_coordinates"](frame, (80, 145))
    xd("mousemove", x, y, "click", 1, "click", 3, "click", 5)
    fence()
    nav("x")
    assert read(link)["command"] == "Refresh"
    fence()
    xd("click", 3)
    key("Return")
    assert read(link)["command"] == {"ShowInFrequent": dict(id=":steam", show=True)}
    steam["frequent"] = True
    send(link, {"Applications": dict(apps=[steam], blurred_apps=[":steam"])})
    nav("x", "a")
    assert read(link)["command"] == {"Open": "Steam"}

    # A visit can move a tile away and back during a single pointer press.
    other = dict(steam, id="other.desktop", title="Other", last_access=1)
    send(link, {"Applications": dict(apps=[other, steam], blurred_apps=[])})
    fence()
    with smoke["browser_press"](link, win, x, y):
        for i, app in enumerate((steam, other), 2):
            send(link, {"ApplicationVisited": dict(id=app["id"], at=i)})
    fence()
    nav("a")
    assert read(link)["command"] == {"Open": "Steam"}
    xd("click", 1)
    assert read(link)["command"] == {"LaunchApplication": dict(id="other.desktop")}
    send(link, {"ApplicationVisited": dict(id=":steam", at=4)})
    nav("y")
    fence()
    smoke["screenshot"](out, "app-menu")
    nav("a")
    assert read(link)["command"] == {"ShowInFrequent": dict(id="other.desktop", show=False)}
    other["frequent"] = False
    send(link, {"Applications": dict(apps=[steam, other], blurred_apps=[])})
    nav("a")
    assert read(link)["command"] == {"Open": "Steam"}
    nav("rb", "rb", "rb")
    fence()
    nav("a")
    opened({"Files": None})
    nav("right", "down", "a")
    opened("Gallery")
    nav("x")
    opened("Power")


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    with tempfile.TemporaryDirectory() as directory:
        out = Path(sys.argv[2]).resolve()
        out.mkdir(parents=True, exist_ok=True)
        with smoke["client"](Path(sys.argv[1]).resolve(), "home", Path(directory)) as (sock, win):
            exercise(sock, win, out)
