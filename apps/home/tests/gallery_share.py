"""WD_ISOLATED=1 xvfb-run -a python3 -B apps/home/tests/gallery_share.py target/debug/wdeck-home output

Real Gallery client with Session event fixtures; no HTTP server or real grants.
This checks presentation and emitted requests, not Session authorization or transfers.
"""
import os
from pathlib import Path
import sys
import tempfile

from gallery import pictures, page, smoke, read, send, xd


def exercise(app, tmp, out, width, height, light):
    art = pictures(tmp)
    suffix = f"{width}-{'light' if light else 'dark'}"
    task = smoke["management_task"]()
    with smoke["client"](app, {"app": "gallery"}, tmp,
                         page=page(1, art), task=task) as (link, win):
        xd("windowsize", "--sync", win, width, height)
        send(link, {"Theme": dict(light=light, reduced=True)})

        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def fence():
            send(link, {"Ping": 91})
            assert read(link)["command"] == {"Pong": 91}

        def frame(name):
            fence()
            return smoke["screenshot"](out, f"gallery-share-{suffix}-{name}")

        def opened():
            nav("lb")
            request = read(link)["command"]["Share"]["Gallery"]
            assert request["revision"] == 2 and request["snapshot"] == 1, request
            assert request["selection"]["all"] is False, request
            assert sorted(request["selection"]["exceptions"]) == ["id-0", "id-1"], request
            return request["id"]

        def view(ident, **changes):
            state = dict(id=ident, closed=False, networks=[["fixture", "测试网络"]],
                         selected="fixture", address="http://192.0.2.1:19091/synthetic-only/",
                         hotspot=None, note="仅供隔离渲染测试", free=None, transfers=[])
            state.update(changes)
            send(link, {"Share": state})

        nav("x")
        frozen = read(link)["command"]["Gallery"]
        assert frozen["action"] == {"Freeze": True}, frozen
        send(link, {"Page": page(2, art, serial=frozen["serial"], frozen=True)})
        fence()
        nav("right", "a")
        frame("selected")
        first = opened()
        frame("preparing")
        view(first)
        qr = frame("qr")
        # The synthetic pictures contain neither pure black nor pure white.
        # Inspect the QR rail, excluding the sheet and its text on the right.
        region = qr.crop((0, 0, width // 2, height))
        pixels = list(region.getdata())
        assert pixels.count((0, 0, 0)) > 500, "QR black modules did not render"
        assert pixels.count((255, 255, 255)) > 500, "QR white modules did not render"
        nav("b")
        assert read(link)["command"] == {"Share": {"Close": dict(id=first)}}
        returned = frame("returned")
        # A late reply for a closed scope must not resurrect its QR or dialog.
        view(first)
        stale = frame("stale-closed")
        assert returned.tobytes() == stale.tobytes(), "closed scope repainted the Gallery"
        second = opened()  # Also proves B preserved the complete selection.
        assert second != first
        view(first, closed=True)
        fence()
        view(second)
        frame("reopened")
        # Mouse outside the shared sheet uses the same closure as gamepad B.
        xd("mousemove", 3, height // 2, "click", 1)
        assert read(link)["command"] == {"Share": {"Close": dict(id=second)}}
        frame("mouse-returned")
        third = opened()
        view(third)
        fence()
        send(link, {"SuspendPage": dict(revision=2)})
        assert read(link)["command"] == {"Share": {"Close": dict(id=third)}}
        view(third)
        nav("lb", "a", "y")
        frame("suspended")  # fence rejects any action leaking out of suspension.
    print(f"Gallery share selection, QR, closure and stale events passed: {suffix}")


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    if len(sys.argv) != 3:
        raise SystemExit("usage: gallery_share.py /path/to/wdeck-home /path/to/screenshots")
    app = str(Path(sys.argv[1]).resolve())
    out = Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    for width, height in ((1280, 720), (960, 540)):
        for light in (False, True):
            with tempfile.TemporaryDirectory() as directory:
                exercise(app, Path(directory), out, width, height, light)
