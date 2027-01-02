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
        expect(link, 1, "online")
        send(link, {"Navigate": "y"})
        expect(link, 1, "updates.refresh")
        UI["key"]("Down", "Return")
        expect(link, 1, "version.wdeck")
        show("install", 2)
        UI["key"]("Return")
        expect(link, 2, "frontend.install")
        # Changing the rows above the recovery link must not move its focus.
        UI["key"]("Down", "Down")
        show("blocked", 3)
        send(link, {"Navigate": "a"})
        expect(link, 3, "frontend.advanced")
        UI["key"]("Up", "Return")
        expect(link, 3, "frontend.blocked")
        UI["key"]("Down")
        send(link, {"Navigate": "y"})
        expect(link, 3, "updates.refresh")
        show("resume", 4)
        send(link, {"Navigate": "a"})
        expect(link, 4, "frontend.advanced")
        UI["key"]("Up", "Return")
        expect(link, 4, "frontend.continue")
        show("recovery", 5)
        show("discard", 6)
        UI["key"]("Return")
        expect(link, 6, "cancel")
        send(link, {"Navigate": "b"})
        expect(link, 6, "cancel")
        UI["xd"]("mousemove", width * 777 // 1280, height * 430 // 720, "click", 1)
        expect(link, 6, "yes")
        show("warning", 7)
        send(link, {"Navigate": "a"})
        expect(link, 7, "component.plasma")
        UI["key"]("Down")
        show("components", 8)
        send(link, {"Navigate": "a"})
        expect(link, 8, "component.startup")
        UI["key"]("Up", "Return")
        expect(link, 8, "component.plasma")
        show("repair", 9)
        UI["key"]("Return")
        expect(link, 9, "cancel")
        send(link, {"Navigate": "y"})
        expect(link, 9, "yes")
        show("managed", 10)
        send(link, {"Navigate": "a"})
        expect(link, 10, "steam.open")
        send(link, {"Navigate": "y"})
        expect(link, 10, "updates.refresh")
        show("incomplete", 11)
        UI["xd"]("mousemove", width // 2, height * 165 // 720, "click", 1)
        expect(link, 11, "steam.open")
        show("downloading", 12)
        show("pending", 13)
        UI["key"]("Return")
        expect(link, 13, "steam.open")
        show("absent", 14)
        send(link, {"Navigate": "y"})
        expect(link, 14, "updates.refresh")
        show("armDesktop", 15)
        send(link, {"Navigate": "y"})
        expect(link, 15, "online")
        UI["xd"]("mousemove", width // 2, height * 414 // 720, "click", 1)
        expect(link, 15, "armada.advanced")
        show("armRead", 16)
        send(link, {"Navigate": "y"})
        expect(link, 16, "updates.refresh")
        show("armReady", 17)
        UI["key"]("Down", "Return")
        expect(link, 17, "install")
        show("armConfirm", 18)
        UI["key"]("Return")
        expect(link, 18, "cancel")
        show("armChanged", 19)
        send(link, {"Navigate": "b"})
        expect(link, 19, "cancel")
        show("armAdvanced", 20)
        show("armUnknown", 21)
        send(link, {"Navigate": "y"})
        expect(link, 21, "online")
        show("setupLink", 22)
        send(link, {"Navigate": "a"})
        expect(link, 22, "component.maintenance")
        UI["xd"]("mousemove", width // 2, height * 175 // 720, "click", 1)
        expect(link, 22, "component.maintenance")
        show("setup", 23)
        send(link, {"Navigate": "b"})
        expect(link, 23, "cancel")
        show("setupChanged", 24)
        UI["key"]("Escape")
        expect(link, 24, "cancel")
        show("setupRepair", 25)
        show("setupReview", 26)
        show("setupStale", 27)
        send(link, {"Navigate": "b"})
        expect(link, 27, "cancel")


if __name__ == "__main__":
    assert os.environ.get("WD_ISOLATED") == "1"
    fixtures = json.loads(Path(sys.argv[2]).read_bytes())
    with tempfile.TemporaryDirectory() as work:
        for light in (False, True):
            exercise(sys.argv[1], fixtures, Path(work), light)
    print("Updates and component repair focus, refresh, pointer and confirmations passed")
