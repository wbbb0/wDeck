#!/usr/bin/env python3
"""Check the real Home feature entry and a Session-generated import preview."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile

spec = importlib.util.spec_from_file_location("ui_smoke", Path(__file__).with_name("ui-smoke.py"))
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
home, fixture = map(Path, sys.argv[1:])

with tempfile.TemporaryDirectory(prefix="wdeck-steam-list-ui-") as workspace:
    with smoke.client(home, "home", Path(workspace)) as (link, _):
        smoke.send(link, {"Library": {"games": [], "apps": []}})
        smoke.send(link, {"HomeTab": "library"})
        smoke.send(link, {"Navigate": "x"})
        smoke.browse_applied(link)
        smoke.key(*(["Down"] * 7), "Return")
        command = smoke.read(link)["command"]
        assert command == {"Open": "SteamList"}, command
        page = json.loads(fixture.read_text())
        smoke.send(link, {"Page": page})
        smoke.browse_applied(link)
        smoke.send(link, {"Navigate": "rb"})
        assert smoke.read(link)["command"] == {
            "Field": {"revision": page["revision"], "key": "list-next", "value": ""}
        }
        smoke.key("Escape")
        command = smoke.read(link)["command"]
        assert command == "Back" or command == {
            "Field": {"revision": page["revision"], "key": "list-back", "value": ""}
        }, command
print("Steam list real Home menu, preview pagination and keyboard cancellation passed")
