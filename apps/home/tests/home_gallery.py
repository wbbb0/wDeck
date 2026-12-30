"""Exercise Home system entries and the application grid on a private Xvfb display."""
import os
from pathlib import Path
import runpy
import sys
import tempfile

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
send, read, key, xd = (smoke[k] for k in ("send", "read", "key", "xd"))


def exercise(link, out):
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

    send(link, {"Library": dict(games=[], apps=[])})
    send(link, {"Theme": dict(light=False, reduced=True)})
    nav("rb", "rb", "a")
    opened("Layouts")
    for direction, route in [
        ("right", "Updates"), ("down", "System"), ("left", {"Files": None}),
        ("down", "Disk"), ("right", "Gallery"),
    ]:
        nav(direction, "a")
        opened(route)

    # Returning to the same Home surface must retain the bottom-right focus.
    smoke["activate_client"](link, "home", 2, active=False, visible=False)
    nav("a")
    fence()
    smoke["activate_client"](link, "home", 3)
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
        opened("Gallery")

    nav("y")
    fence()
    nav("up", "left", "y")
    fence()
    smoke["screenshot"](out, "files-menu")
    nav("a")
    assert read(link)["command"] == {"PreviewBlur": dict(id=":files", blurred=True)}
    send(link, {"Applications": dict(apps=[], blurred_apps=[":files"])})
    nav("right")
    fence()
    x, y = smoke["header_coordinates"](frame, (250, 280))
    xd("mousemove", x, y, "click", 3)
    key("Return")
    assert read(link)["command"] == {"PreviewBlur": dict(id=":files", blurred=False)}
    nav("b", "lb")
    for all_apps in (False, True):
        if all_apps:
            nav("x")
            assert read(link)["command"] == "Refresh"
        nav("right", "right")
        fence()
        smoke["screenshot"](out, "all-apps" if all_apps else "pinned-apps")
        nav("a")
        assert read(link)["command"] == {"Open": "Steam"}
    nav("y", "a")
    assert read(link)["command"] == {"PreviewBlur": dict(id=":steam", blurred=True)}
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
        with smoke["client"](Path(sys.argv[1]).resolve(), "home", Path(directory)) as (sock, _):
            exercise(sock, out)
