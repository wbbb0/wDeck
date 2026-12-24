"""Exercise real wdeck-import text editing through a private X server and socket."""
from contextlib import contextmanager
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

spec = importlib.util.spec_from_file_location("ui_smoke", sys.argv[1])
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
app, clipboard_binary = sys.argv[2:]


@contextmanager
def clipboard(text, expected_reads):
    owner = subprocess.Popen([clipboard_binary, text], stdout=subprocess.PIPE, text=True)
    assert owner.stdout.readline().strip() == "ready"
    try:
        yield
    finally:
        owner.terminate()
        reads = owner.communicate(timeout=4)[0].splitlines()
        assert len(reads) == expected_reads, reads


def page(link, revision, name, value="", secret=False, identity="import:fixture", keep=False):
    data = smoke.quick_page(revision, 42, 40, 0, identity, name)["Page"]
    item = dict(data["fields"][0], key=name, label=name, icon="", value=value)
    item["control"] = {"Text": {"limit": 1024, "secret": secret}}
    item["keep_edit"] = keep
    data.update(fields=[item], style="List")
    smoke.send(link, {"Page": data})
    ping(link, revision)


def navigate(link, button):
    smoke.send(link, {"Navigate": button})
    time.sleep(0.16)


def ping(link, value):
    smoke.send(link, {"Ping": value})
    assert smoke.read(link)["command"] == {"Pong": value}


def expect(link, revision, name, value):
    actual = smoke.read(link)["command"]
    assert actual == {"Field": {"revision": revision, "key": name, "value": value}}, actual


with tempfile.TemporaryDirectory() as directory:
    with smoke.client(app, "import", Path(directory)) as (link, _window):
        link.settimeout(4)
        title = "月の記憶、简体中文！［体験版］"
        page(link, 1, "name", "untouched")
        with clipboard(title, 2):
            navigate(link, "a")
            navigate(link, "lt")
            navigate(link, "b")
            ping(link, 11)
            navigate(link, "a")
            navigate(link, "y")
            expect(link, 1, "name", "untouched")
            navigate(link, "a")
            navigate(link, "lt")
            navigate(link, "y")
            expect(link, 1, "name", title)
        name = "長いファイル名・" * 48 + "【最終版】.exe"
        page(link, 2, "entry-path")
        with clipboard(name, 1):
            navigate(link, "a")
            navigate(link, "lt")
            navigate(link, "y")
            expect(link, 2, "entry-path", name)
        page(link, 3, "password", secret=True)
        with clipboard("fixture-clipboard-sentinel", 0):
            navigate(link, "a")
            navigate(link, "lt")
            smoke.key("ctrl+v", "shift+Insert")
            smoke.xd("mousemove", 540, 147, "click", 2)
            smoke.xd("type", "typed-fixture")
            navigate(link, "y")
            expect(link, 3, "password", "typed-fixture")
        page(link, 4, "name")
        navigate(link, "a")
        navigate(link, "y")
        expect(link, 4, "name", "")

        # An in-flight progress update must preserve only the same draft.
        page(link, 20, "name", keep=True)
        navigate(link, "a")
        smoke.xd("type", "unsent")
        page(link, 21, "name", keep=True)
        navigate(link, "y")
        expect(link, 21, "name", "unsent")
        for index, operation in enumerate(("inactive", "cancel", "task"), 1):
            rev = 30 + index * 2
            page(link, rev, "password", secret=True)
            navigate(link, "a")
            smoke.xd("type", "private-fixture")
            if operation == "cancel":
                navigate(link, "b")
            else:
                for active in (False, True):
                    smoke.send(link, {"Activation": dict(generation=rev + active, active=active,
                        visible=active, task="import" if operation=="inactive" or not active else "import:next")})
                    ping(link, 100 + rev + active)
            page(link, rev+1, "name", identity="import:next")
            navigate(link, "a")
            smoke.key("ctrl+z")
            navigate(link, "y")
            expect(link, rev+1, "name", "")

        if os.environ.get("XCOMPOSEFILE"):
            page(link, 5, "name")
            navigate(link, "a")
            smoke.key("Multi_key", "j", "a")
            navigate(link, "y")
            expect(link, 5, "name", "入力法漢字かな！")
            print("Real X11 XIM Compose Unicode commit passed without clipboard")

print("Real X11 Unicode clipboard, long filenames, cancellation, and password isolation passed")
