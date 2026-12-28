"""Exercise Game and Saves on an isolated X server with a private socket.

Run via xvfb-run -a python3 -B apps/home/tests/management.py target/debug/wdeck-home
"""
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
read, write, reply = (smoke[key] for key in ("read", "write", "frame_reply"))
A = "app:00000000-0000-4000-8000-000000000001"
B = "app:00000000-0000-4000-8000-000000000002"
C = "app:00000000-0000-4000-8000-000000000003"
D = "app:00000000-0000-4000-8000-000000000004"


def page(task, revision, cursor, *, entry=1, movement="replay", reverse=False, secret=False):
    result = smoke["quick_page"](revision, 50, 50, 0, "shared", cursor)["Page"]
    template = result["fields"][2]
    rows = [dict(template, key=f"row-{i}", label=str(i), value="") for i in range(32)]
    options = ["two", "one"] if reverse else ["one", "two"]
    rows.append(dict(template, key="mode", value="", keep_edit=True, choice_values=options,
                     control={"Choice": dict(items=["Item", "Item"], index=options.index("one"))}))
    rows.append(dict(template, key="name", value="", keep_edit=True,
                     control={"Text": dict(secret=secret, limit=32)}))
    plan = dict(task=task, entry=entry, movement=movement)
    return dict(result, style="List", fields=rows, cursor_request=1, management_navigation=plan)


def exercise(link, role):
    def command():
        return read(link)["command"]

    def expect(expected):
        actual = command()
        assert actual == expected, (expected, actual)

    def fence():
        write(link, {"Ping": 42})
        expect({"Pong": 42})

    def nav(*buttons):
        for button in buttons:
            write(link, {"Navigate": button})

    def key(token, sequence, code):
        write(link, {"EditorContact": dict(token=token, sequence=sequence)})
        write(link, {"EditorKey": dict(token=token, sequence=sequence, code=code,
                                      ctrl=False, alt=False, shift=False)})

    def editor(task, revision, top=None):
        binding = command()["ManagementEditor"]
        if top is not None:
            assert binding["visible"] and binding.get("top", False) == top, binding
        assert binding["task"] == task, binding
        assert binding["revision"] == revision, binding
        assert binding["field"] == ("name" if revision else ""), binding
        return binding["token"]

    def activate(generation, task, projection, commit=True, stale_editor=None):
        target = dict(window=window, generation=generation, task=task, sidebar=False)
        write(link, {"PrepareFrame": target})
        reply(link, "FramePrepared", target)
        write(link, {"Activation": dict(generation=generation, active=True, visible=True, task=task)})
        if stale_editor is not None:
            key(stale_editor, 9, "z")
        write(link, {"Page": projection})
        frame = dict(target=target, content=1)
        write(link, {"PresentFrame": frame})
        reply(link, "FrameReady", frame)
        write(link, {"CommitFrame": frame} if commit else {"CancelFrame": target})

    write(link, {"Hello": dict(role={"app": role}, theme={},
                               status=dict(keyboard_routing=True, hud_enabled=True))})
    window = command()["Online"]["window"]
    smoke["xd"]("windowfocus", "--sync", window)
    activate(1, A, page(A, 1, "row-30"))
    nav("down", "a")
    expect({"Field": dict(revision=1, key="row-31", value="")})
    nav("down", "a", "down")
    write(link, {"ManagementBack": dict(revision=1)})
    fence()

    activate(2, B, page(B, 2, "name"))
    nav("a")
    old = editor(B, 2, top=False)
    # Move the local editor twice. The identity, task and field stay fixed.
    nav("down", "down", "right", "right", "a")
    assert editor(B, 2, top=True) == old
    nav("a")
    assert editor(B, 2, top=False) == old
    key(old, 1, "x")
    fence()
    write(link, {"SuspendPage": dict(revision=2)})
    key(old, 2, "z")
    # A is still valid at revision 1 despite B's later suspension.
    activate(3, A, page(A, 1, "row-30"))
    write(link, {"Page": page(A, 3, "row-30", reverse=True)})
    nav("a")
    expect({"Field": dict(revision=3, key="mode", value="two")})
    # Same-task activation must not force the initial cursor again.
    activate(4, A, page(A, 3, "row-30", reverse=True))
    nav("down", "a")
    token = editor(A, 3)
    key(old, 2, "z")
    key(token, 3, "enter")
    assert editor(A, 0) == token
    expect({"Field": dict(revision=3, key="name", value="")})

    activate(5, B, page(B, 4, "name"))
    token = editor(B, 4)
    assert token != old
    write(link, {"RetireManagement": dict(task=A)})
    write(link, {"Page": page(A, 99, "row-30")})
    key(old, 4, "z")
    key(token, 5, "enter")
    assert editor(B, 0) == token
    expect({"Field": dict(revision=4, key="name", value="x")})

    write(link, {"Page": page(B, 5, "row-30", entry=2, movement="push")})
    write(link, {"ManagementBack": dict(revision=4)})
    write(link, {"ManagementBack": dict(revision=5)})
    expect({"ManagementReturn": dict(revision=5, target=1)})
    write(link, {"Page": page(B, 6, "name", movement="back")})
    write(link, {"Page": None})
    write(link, {"Page": page(B, 6, "row-30")})
    nav("a")
    fence()
    write(link, {"RetireManagement": dict(task=B)})
    write(link, {"Page": page(B, 7, "row-30")})
    nav("a")
    fence()

    activate(6, C, page(C, 8, "name", secret=True))
    nav("a")
    secret = editor(C, 8)
    key(secret, 6, "s")
    fence()
    write(link, {"Activation": dict(generation=7, active=False, visible=False, task=C)})
    activate(8, C, page(C, 9, "name", secret=True))
    fence()
    nav("a")
    fresh = editor(C, 9)
    assert fresh != secret
    key(fresh, 7, "enter")
    assert editor(C, 0) == fresh
    expect({"Field": dict(revision=9, key="name", value="")})

    # A first frame may draw the requested entry and then lose verification.
    # Returning must renew only the draft from the last committed entry.
    activate(9, D, page(D, 10, "name"))
    nav("a")
    original = editor(D, 10)
    key(original, 8, "x")
    fence()
    activate(10, D, page(D, 11, "row-30", entry=2, movement="open"),
             commit=False, stale_editor=original)
    fence()
    activate(11, D, page(D, 12, "name"))
    restored = editor(D, 12)
    assert restored != original
    key(original, 10, "z")
    key(restored, 11, "enter")
    assert editor(D, 0) == restored
    expect({"Field": dict(revision=12, key="name", value="x")})
    write(link, {"ManagementBack": dict(revision=12)})
    expect({"ManagementReturn": dict(revision=12, target=None)})


def main(binary):
    for role in ("game", "saves"):
        with tempfile.TemporaryDirectory(prefix="wdeck-management-") as tmp:
            link, child = socket.socketpair()
            link.settimeout(10)
            with link, child, subprocess.Popen(
                [binary], stdin=child, cwd=tmp, env=dict(os.environ, WDECK_PIPE="stdin")
            ) as process:
                child.close()
                try:
                    exercise(link, role)
                    write(link, "Exit")
                    assert process.wait(timeout=5) == 0
                finally:
                    if process.poll() is None:
                        process.terminate()


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
