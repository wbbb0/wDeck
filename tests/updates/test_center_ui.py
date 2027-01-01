#!/usr/bin/python3
"""Display synthetic session projections in the real Updates client on isolated X11."""
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

UI = runpy.run_path(str(Path(__file__).resolve().parents[2] / "tools/ui-smoke.py"))


def exercise(binary, pages, output, light, width=1280, height=720):
    send, expect = UI["send"], UI["expect_page_field"]
    theme = "light" if light else "dark"
    with UI["client"](binary, {"app": "updates"}, output) as (link, win):
        link.settimeout(4)
        UI["xd"]("windowsize", "--sync", win, width, height)
        send(link, {"Theme": dict(light=light, quiet=True, reduced=True)})

        def show(name, revision):
            send(link, {"Page": dict(pages[name], revision=revision)})
            time.sleep(0.42)
            UI["screenshot"](output, f"{theme}-{name}")

        show("hub", 1)
        send(link, {"Navigate": "a"})
        expect(link, 1, "frontend.install")
        show("install", 2)
        UI["key"]("Return")
        expect(link, 2, "frontend.install")
        # A new retained-material state replaces the offer. Keep the user's
        # existing position on Components across a same-page refresh.
        UI["key"]("Down", "Down")
        show("resume", 3)
        send(link, {"Navigate": "a"})
        expect(link, 3, "frontend.components")
        UI["key"]("Up", "Return")
        expect(link, 3, "frontend.continue")
        show("recovery", 4)
        show("discard", 5)
        UI["key"]("Return")
        expect(link, 5, "cancel")
        send(link, {"Navigate": "b"})
        expect(link, 5, "cancel")
        UI["xd"]("mousemove", width * 777 // 1280, height * 430 // 720, "click", 1)
        expect(link, 5, "yes")
        show("components", 6)
        rows = pages["components"]["fields"]
        position = next(i for i, field in enumerate(rows) if field["key"] == "component.plasma")
        UI["key"](*(["Down"] * position))
        send(link, {"Navigate": "a"})
        expect(link, 6, "component.plasma")
        show("repair", 7)
        UI["key"]("Return")
        expect(link, 7, "cancel")
        send(link, {"Navigate": "y"})
        expect(link, 7, "yes")


if __name__ == "__main__":
    assert os.environ.get("WD_ISOLATED") == "1"
    fixtures = json.loads(Path(sys.argv[2]).read_bytes())
    with tempfile.TemporaryDirectory() as work:
        for light in (False, True):
            exercise(sys.argv[1], fixtures, Path(work), light)
    print("Updates and component repair focus, refresh, pointer and confirmations passed")
