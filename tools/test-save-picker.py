#!/usr/bin/env python3
"""Exercise real Files picker and per-installation Saves confirmations on a private display."""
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

host, files, fixtures = map(Path, sys.argv[1:])


def navigate(link, button):
    smoke.send(link, {"Navigate": button})


with tempfile.TemporaryDirectory(prefix="wdeck-save-picker-") as workspace:
    location = Path(workspace)
    with smoke.client(files, "files", location) as (link, _):
        listing = smoke.read(link)["command"]["Browse"]
        smoke.browse_reply(link, listing, [])
        smoke.browse_applied(link)

        folder = dict(name="transfer", path="/exchange/transfer", directory=True, size=None, detail="", icon="")
        package = dict(name="test.wdsave", path="/exchange/test.wdsave", directory=False, size=64, detail="", icon="")
        purpose = {"LocalFile": 17}
        listing = smoke.file_request(link, 17, purpose, "/exchange")
        smoke.browse_reply(link, listing, [folder, package])
        smoke.browse_applied(link)
        navigate(link, "y")
        smoke.browse_applied(link)
        navigate(link, "down")
        smoke.browse_applied(link)
        smoke.key("Return")
        smoke.finish_file_request(link, 17, listing, {"Row": 1})
        smoke.browse_applied(link)

        purpose = {"LocalDirectory": 18}
        listing = smoke.file_request(link, 18, purpose, "/exchange")
        smoke.browse_reply(link, listing, [package, folder])
        smoke.browse_applied(link)
        navigate(link, "y")
        smoke.browse_applied(link)
        navigate(link, "down")
        navigate(link, "y")
        smoke.finish_file_request(link, 18, listing, {"Row": 1})
        smoke.browse_applied(link)

        purpose = {"LocalFile": 19}
        listing = smoke.file_request(link, 19, purpose, "/exchange")
        smoke.browse_reply(link, listing, [package])
        smoke.browse_applied(link)
        navigate(link, "close")
        smoke.finish_file_request(link, 19, listing)

    greeting = host_smoke.hello({"app": "saves"})
    with host_smoke.client(host.resolve(), location, greeting) as (_, link):
        window = smoke.read(link)["command"]["Online"]["window"]
        smoke.windows[link] = window
        smoke.xd("windowfocus", "--sync", window)
        for generation, name in enumerate(("review", "restore", "review"), 1):
            # Two different installations share the host. Return to the
            # first one with a new permit after reviewing the second.
            task = "app:00000000-0000-4000-8000-00000000000" + str(generation % 2)
            target = dict(generation=generation, window=window, task=task, sidebar=False)
            smoke.write(link, {"PrepareFrame": target})
            smoke.frame_reply(link, "FramePrepared", target)
            smoke.write(link, {"Activation": dict(generation=generation, active=True,
                                                  visible=True, task=task)})
            page = json.loads((fixtures / f"{name}.json").read_text())
            if name == "restore":
                page["id"] = "saves:10000000-0000-4000-8000-000000000002"
            page["revision"] = generation
            smoke.write(link, {"Page": page})
            frame = dict(target=target, content=1)
            smoke.write(link, {"PresentFrame": frame})
            smoke.frame_reply(link, "FrameReady", frame)
            smoke.write(link, {"CommitFrame": frame})
            smoke.browse_applied(link)
            navigate(link, "rb")
            reply = smoke.read(link)
            assert reply["generation"] == generation, reply
            pagination = reply["command"]
            assert pagination == {"Field": {
                "revision": page["revision"], "key": "exchange-next", "value": "",
            }}, pagination
            commands = ("a", "y") if name == "review" else ("b", "y")
            for button in commands:
                navigate(link, button)
                reply = smoke.read(link)
                assert reply["generation"] == generation, reply
                request = reply["command"]
                if button == "y":
                    assert request == {"Field": {
                        "revision": page["revision"], "key": "exchange-confirm", "value": "",
                    }}, request
                else:
                    assert request == "Back" or request == {"Field": {
                        "revision": page["revision"], "key": "exchange-back", "value": "",
                    }}, request
                    smoke.send(link, {"Page": page})
                    smoke.browse_applied(link)

print("Real Saves and Files picker, receive and restore confirmations passed")
