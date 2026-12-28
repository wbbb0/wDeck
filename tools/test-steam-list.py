#!/usr/bin/env python3
"""Launch from Home and exercise a Session projection in the separate Steam list host."""
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent / "check-focus"))
from host_smoke import client, driver, hello

smoke = SimpleNamespace(**driver)
home, fixture = map(Path, sys.argv[1:])


def activate_list(link, window, task, generation, page):
    target = dict(window=window, task=task, sidebar=False, generation=generation)
    smoke.write(link, {"PrepareFrame": target})
    smoke.frame_reply(link, "FramePrepared", target)
    smoke.write(link, {"Activation": dict(generation=generation, active=True,
                                         visible=True, task=task)})
    # The actor exports the grant. Bind it to this test host just as the
    # management transport does when projecting the current instance.
    movement = "open" if generation == 1 else "replay"
    plan = dict(task=task, entry=1, movement=movement)
    smoke.write(link, {"Page": dict(page, management_navigation=plan)})
    frame = dict(target=target, content=1)
    smoke.write(link, {"PresentFrame": frame})
    smoke.frame_reply(link, "FrameReady", frame)
    smoke.write(link, {"CommitFrame": frame})
    smoke.browse_applied(link)


with tempfile.TemporaryDirectory(prefix="wdeck-steam-list-ui-") as workspace:
    with smoke.client(home, "home", Path(workspace)) as (link, home_window):
        smoke.send(link, {"Library": {"games": [], "apps": []}})
        smoke.send(link, {"HomeTab": "library"})
        smoke.send(link, {"Navigate": "x"})
        smoke.browse_applied(link)
        smoke.key(*(["Down"] * 7), "Return")
        command = smoke.read(link)["command"]
        assert command == {"Open": "SteamList"}, command
        role = {"app": "steam_list"}
        with client(home, workspace, hello(role)) as (_, link):
            window = smoke.read(link)["command"]["Online"]["window"]
            assert window != home_window
            smoke.windows[link] = window
            smoke.xd("windowfocus", "--sync", window)
            task = "app:39ec4273-260e-401b-9362-49f64e9dc62a"
            page = json.loads(fixture.read_text())
            activate_list(link, window, task, 1, page)
            smoke.send(link, {"SuspendPage": {"revision": page["revision"]}})
            smoke.send(link, {"Activation": dict(generation=2, active=False,
                                                 visible=False, task=task)})
            page["revision"] += 1
            activate_list(link, window, task, 3, page)
            smoke.send(link, {"Navigate": "rb"})
            request = smoke.read(link)
            assert request["generation"] == 3, request
            assert request["command"] == {
                "Field": {"revision": page["revision"], "key": "list-next", "value": ""}
            }, request
            smoke.key("Escape")
            command = smoke.read(link)["command"]
            assert command == "Back" or command == {
                "Field": {"revision": page["revision"], "key": "list-back", "value": ""}
            }, command
print("Home entry, independent Steam list host, resumed pagination and keyboard cancellation passed")
