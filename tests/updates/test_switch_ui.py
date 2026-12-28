#!/usr/bin/python3
"""Render Session's actual review in the Updates client on isolated X11."""
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

UI = runpy.run_path(str(Path(__file__).resolve().parents[2] / "tools/ui-smoke.py"))


def exercise(binary, page, output, light):
    send = UI["send"]
    theme = "light" if light else "dark"
    with UI["client"](binary, {"app": "updates"}, output) as (link, _):
        link.settimeout(4)
        send(link, {"Theme": dict(light=light, quiet=True, reduced=True)})
        send(link, {"Page": page})
        time.sleep(0.5)
        revision = page["revision"]
        expect = UI["expect_page_field"]
        # Keyboard and controller both start on Later, even for a long list.
        UI["key"]("Return")
        expect(link, revision, "cancel")
        send(link, {"Navigate": "b"})
        expect(link, revision, "cancel")
        UI["key"]("Up")
        start = UI["screenshot"](output, theme + "-first")
        UI["key"](*(["Down"] * 12))
        end = UI["screenshot"](output, theme + "-scroll")
        body = (370, 140, 900, 560)
        buttons = (360, 620, 918, 679)
        assert start.crop(body).tobytes() != end.crop(body).tobytes()
        assert start.crop(buttons).tobytes() == end.crop(buttons).tobytes()
        UI["xd"]("mousemove", 777, 645, "click", 1)
        expect(link, revision, "yes")
        time.sleep(0.45)
        send(link, {"Navigate": "y"})
        expect(link, revision, "yes")
        blocked = dict(page, revision=revision + 1, fields=[
            dict(field, disabled=True) if field["key"] == "yes" else field
            for field in page["fields"]
        ])
        send(link, {"Page": blocked})
        time.sleep(0.5)
        send(link, {"Navigate": "y"})
        UI["xd"]("mousemove", 777, 645, "click", 1)
        send(link, {"Ping": 12})
        assert UI["read"](link)["command"] == {"Pong": 12}


if __name__ == "__main__":
    assert os.environ.get("WD_ISOLATED") == "1"
    fixture = json.loads(Path(sys.argv[2]).read_bytes())
    assert fixture["cursor"] == "cancel" and fixture["style"] == "Confirm"
    assert sum(field["key"].startswith("switch.entry.") for field in fixture["fields"]) == 93
    with tempfile.TemporaryDirectory() as work:
        for is_light in (False, True):
            exercise(sys.argv[1], fixture, Path(work), is_light)
    print("Update review scrolling, fixed buttons, default focus and blocked actions passed")