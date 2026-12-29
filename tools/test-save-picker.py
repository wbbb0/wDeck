#!/usr/bin/env python3
"""Exercise the shared folder picker and the per-installation save confirmation."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile

spec = importlib.util.spec_from_file_location("ui_smoke", Path(__file__).with_name("ui-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
sys.path.insert(0, str(Path(__file__).with_name("check-focus")))
import host_smoke

host, fixtures = map(Path, sys.argv[1:])


def navigate(link, button):
    smoke.send(link, {"Navigate": button})


with tempfile.TemporaryDirectory(prefix="wdeck-save-picker-") as workspace:
    location = Path(workspace)
    greeting = host_smoke.hello({"app": "saves"})
    with host_smoke.client(host.resolve(), location, greeting) as (_, link):
        window = smoke.read(link)["command"]["Online"]["window"]
        smoke.windows[link] = window
        smoke.xd("windowfocus", "--sync", window)
        for generation, name in enumerate(("folder", "clear", "folder"), 1):
            # Two different installations share the host. Return to the
            # first one with a new permit after reviewing the second.
            task = "app:00000000-0000-4000-8000-00000000000" + str(generation % 2)
            target = dict(generation=generation, window=window, task=task, sidebar=False)
            smoke.write(link, {"PrepareFrame": target})
            smoke.frame_reply(link, "FramePrepared", target)
            smoke.write(link, {"Activation": dict(generation=generation, active=True,
                                                  visible=True, task=task)})
            page = json.loads((fixtures / f"{name}.json").read_text())
            if name == "clear":
                page["id"] = "saves:10000000-0000-4000-8000-000000000002"
            page["revision"] = generation
            smoke.write(link, {"Page": page})
            frame = dict(target=target, content=1)
            smoke.write(link, {"PresentFrame": frame})
            smoke.frame_reply(link, "FrameReady", frame)
            smoke.write(link, {"CommitFrame": frame})
            smoke.browse_applied(link)
            navigate(link, "a")
            reply = smoke.read(link)
            assert reply["generation"] == generation, reply
            command = reply["command"]
            if name == "folder":
                assert command == {"Patch": {"Act": {
                    "ticket": page["patch"]["ticket"], "action": "Current",
                }}}, command
            else:
                assert command == "Back" or command == {"Field": {
                    "revision": generation, "key": "cancel", "value": "",
                }}, command

print("Save folder picker and default cancellation passed")
