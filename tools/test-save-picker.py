#!/usr/bin/env python3
"""Exercise real Files picker and Home save confirmations on a private display."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile

spec = importlib.util.spec_from_file_location("ui_smoke", Path(__file__).with_name("ui-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
home, files, fixtures = map(Path, sys.argv[1:])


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

    with smoke.client(home, "home", location) as (link, _):
        for name in ("review", "restore"):
            page = json.loads((fixtures / f"{name}.json").read_text())
            smoke.send(link, {"Page": page})
            smoke.browse_applied(link)
            navigate(link, "rb")
            pagination = smoke.read(link)["command"]
            assert pagination == {"Field": {
                "revision": page["revision"], "key": "exchange-next", "value": "",
            }}, pagination
            commands = ("a", "y") if name == "review" else ("b", "y")
            for button in commands:
                navigate(link, button)
                request = smoke.read(link)["command"]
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

print("Real Home and Files save picker, receive and restore confirmations passed")
