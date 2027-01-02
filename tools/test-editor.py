"""Exercise real wdeck-import text editing through a private X server and socket."""
from contextlib import contextmanager
import importlib.util
import os
from pathlib import Path
from PIL import ImageGrab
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


def page(link, revision, name, value="", secret=False, identity="import:fixture", keep=False, limit=1024):
    data = smoke.quick_page(revision, 42, 40, 0, identity, name)["Page"]
    item = dict(data["fields"][0], key=name, label=name, icon="", value=value)
    item["control"] = {"Text": {"limit": limit, "secret": secret}}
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


def pad(link, token, nav, pressed=True):
    smoke.send(link, {"KeyboardPad": dict(token=token, nav=nav, pressed=pressed)})


def editor_state(link, visible, token=None):
    state = smoke.read(link)["command"]["Editor"]
    assert state["visible"] == visible, state
    if token is None:
        assert state["token"] > 0, state
    else:
        assert state["token"] == token, state
    return state["token"]


def editor_key(link, token, code, sequence=None, **modifiers):
    if sequence is None:
        sequence = time.monotonic_ns()
        smoke.send(link, {"EditorContact": dict(token=token, sequence=sequence)})
    options = dict(ctrl=False, alt=False, shift=False)
    options.update(modifiers)
    smoke.send(link, {"EditorKey": dict(token=token, sequence=sequence, code=code, **options)})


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
            smoke.key("ctrl+v")
            navigate(link, "b")
            navigate(link, "b")
            ping(link, 11)
            navigate(link, "a")
            navigate(link, "y")
            expect(link, 1, "name", "untouched")
            navigate(link, "a")
            smoke.key("ctrl+v")
            navigate(link, "y")
            expect(link, 1, "name", title)
        name = "長いファイル名・" * 48 + "【最終版】.exe"
        page(link, 2, "entry-path")
        with clipboard(name, 1):
            navigate(link, "a")
            smoke.key("ctrl+v")
            navigate(link, "y")
            expect(link, 2, "entry-path", name)
        page(link, 3, "password", secret=True)
        with clipboard("fixture-clipboard-sentinel", 0):
            navigate(link, "a")
            smoke.key("ctrl+v", "ctrl+shift+v", "shift+Insert")
            smoke.xd("mousemove", 540, 260, "click", 2)
            smoke.xd("type", "typed-fixture")
            navigate(link, "y")
            expect(link, 3, "password", "typed-fixture")
        page(link, 4, "name")
        navigate(link, "a")
        navigate(link, "y")
        expect(link, 4, "name", "")

        # An unchanged dropdown keeps its cursor and submits the new revision.
        data = smoke.quick_page(15, 42, 40, 0, "editor/fixture/1", "category")["Page"]
        choice = dict(data["fields"][4], key="category", keep_edit=True,
                      control={"Choice": {"items": ["ADV", "RPG", "ACT"], "index": 0}})
        data.update(fields=[choice], style="Wizard", progress="已复制 1 MiB")
        smoke.send(link, {"Page": data})
        ping(link, 15)
        navigate(link, "a")
        navigate(link, "down")
        data.update(revision=16, progress="已复制 2 MiB")
        smoke.send(link, {"Page": data})
        ping(link, 16)
        navigate(link, "a")
        expect(link, 16, "category", "1")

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

        # Compose in the Import query through the real editor. Confirm once
        # to insert the candidate and a second time to submit the form.
        page(link, 40, "query", "以前の作品名", keep=True)
        navigate(link, "a")
        smoke.key("F3", "n", "i", "h", "a", "o", "Return")
        ping(link, 401)
        smoke.key("Return")
        expect(link, 40, "query", "你好")

        page(link, 41, "query")
        navigate(link, "a")
        smoke.key("F3", "F3")
        smoke.xd("type", "toukyou")
        smoke.key("Right", "Right", "Return")
        ping(link, 411)
        navigate(link, "y")
        expect(link, 41, "query", "東京")

        page(link, 42, "query", "初始")
        navigate(link, "a")
        smoke.key("F3", "s", "h", "i", "Escape")
        ping(link, 421)
        navigate(link, "y")
        expect(link, 42, "query", "初始")

        page(link, 43, "password", secret=True)
        navigate(link, "a")
        smoke.key("F3", "n", "i", "h", "a", "o", "Return")
        expect(link, 43, "password", "nihao")

        # Route a collapsed Pocket DS editor through the real command envelope.
        smoke.send(link, {"Status": dict(keyboard_routing=True, bottom_keyboard=True)})
        page(link, 44, "query", "未提交的原文", keep=True)
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.key("F3")
        for letter in "youxi":
            editor_key(link, token, letter)
        editor_key(link, token - 1, "enter")
        page(link, 45, "query", "未提交的原文", keep=True)
        # Press lower Enter, commit the candidate above, then lift the
        # original finger below. The form must remain open.
        held = time.monotonic_ns()
        smoke.send(link, {"EditorContact": dict(token=token, sequence=held)})
        ping(link, 450)  # Process the press before the independent X11 event.
        smoke.key("space")
        time.sleep(.12)
        editor_key(link, token, "enter", sequence=held)
        ping(link, 451)
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 45, "query", "游戏")

        page(link, 46, "query")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        for _ in range(2):
            pad(link, token, "select")
            pad(link, token, "a")
            pad(link, token, "a")
            pad(link, token, "a", False)
            pad(link, token, "select", False)
        for code in "nihongox":
            editor_key(link, token, code)
        pad(link, token, "x")
        pad(link, token, "x", False)
        pad(link, token, "rb")
        pad(link, token, "y")
        pad(link, token, "y")
        pad(link, token, "y", False)
        ping(link, 465)
        pad(link, token, "y")
        editor_state(link, False, 0)
        expect(link, 46, "query", "ニホンゴ")
        print("Chinese, kana and kanji by controller, lower screen and physical keyboard passed")

        page(link, 50, "primary", "untouched")
        navigate(link, "a")
        token = editor_state(link, False)
        # A key from the current lower screen replaces the selected draft.
        editor_key(link, token - 1, "escape")
        editor_key(link, token, "a", shift=True)
        editor_key(link, token, "b")
        # The explicit main-keyboard button is available with automatic showing disabled.
        smoke.xd("mousemove", 174, 421, "click", 1)
        editor_state(link, True, token)
        pad(link, token, "rt")
        pad(link, token, "rt")  # Hold must not switch back.
        smoke.send(link, "ToggleKeyboard")  # Repeating Fn+Up must preserve the Fn layer.
        ping(link, 500)
        pad(link, token, "rt", False)
        pad(link, token, "rt")
        pad(link, token, "rt", False)
        pad(link, token, "lt")
        pad(link, token, "lb")  # Select b.
        pad(link, token, "lt", False)
        pad(link, token - 1, "x")  # Stale capability cannot erase the selection.
        pad(link, token, "a")  # F position is unchanged by lower display input.
        pad(link, token, "a", False)
        pad(link, token, "b")
        editor_state(link, False, token)
        pad(link, token, "right")  # A press queued just before capture ended cannot reopen it.
        ping(link, 501)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        pad(link, token, "lt")
        smoke.send(link, {"KeyboardReset": {"token": token}})
        editor_state(link, False, token)
        navigate(link, "a")
        editor_state(link, True, token)
        editor_key(link, token, "num1")
        pad(link, token, "rb")
        pad(link, token, "rb")
        pad(link, token, "x")
        pad(link, token, "x")
        pad(link, token, "y")
        editor_state(link, False, 0)
        expect(link, 50, "primary", "A")

        page(link, 51, "password", secret=True)
        navigate(link, "a")
        token = editor_state(link, False)
        with clipboard("must-stay-in-clipboard", 0):
            editor_key(link, token, "v", ctrl=True)
            editor_key(link, token, "insert", shift=True)
            editor_key(link, token, "x", shift=True)
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 51, "password", "X")

        # Only synthetic input. Compare the visible preview, never save a password screenshot.
        page(link, 51, "password", secret=True)
        navigate(link, "a")
        token = editor_state(link, False)
        def region(box):
            time.sleep(.16)
            return ImageGrab.grab().crop(box).tobytes()
        def toggle():
            for button in ("select", "a"):
                pad(link, token, button)
            for button in ("a", "select"):
                pad(link, token, button, False)
        editor_key(link, token, "minus", shift=True)
        editor_key(link, token, "a")
        smoke.xd("mousemove", 320, 414, "click", 1)
        # Dialog expands with a separate preview. The password input remains protected.
        visible = region((112, 365, 194, 399))
        with clipboard("not-a-password", 0):
            smoke.key("ctrl+a", "ctrl+c", "ctrl+x", "ctrl+v", "End")
            smoke.key("F2")
            assert region((112, 365, 194, 399)) != visible
            smoke.key("F2")
            assert region((112, 365, 194, 399)) == visible
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        # The editor moves with the 175 ms keyboard entrance. Compare reveal
        # states at the final position, not a frame of the slide.
        time.sleep(.1)
        opened = region((112, 227, 194, 263))
        toggle()
        assert region((112, 227, 194, 263)) != opened
        toggle()
        assert region((112, 227, 194, 263)) == opened
        shift_key = (951, 377, 995, 422)
        plain = region(shift_key)
        pad(link, token, "lt")
        assert region(shift_key) != plain
        smoke.xd("mousemove", 967, 401, "click", 1)
        pad(link, token, "lt", False)
        # The input receipt precedes presentation. Wait for the released key
        # to match its original pixels before clicking it a second time.
        ping(link, 511)
        deadline = time.monotonic() + 2
        while region(shift_key) != plain:
            assert time.monotonic() < deadline, "virtual shift remained active after LT release"
        smoke.xd("mousemove", 967, 401, "click", 1)
        for code in ["grave", *["num"+n for n in "1234567890"], "minus", "equal"]:
            editor_key(link, token, code, shift=True)
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 51, "password", "_a_-~!@#$%^&*()_+")
        page(link, 52, "limited", limit=3)
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.xd("type", "four")
        editor_key(link, token, "enter")
        ping(link, 520)
        editor_key(link, token, "backspace")
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 52, "limited", "fou")

        page(link, 53, "moved", "untouched")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        time.sleep(.25)
        smoke.xd("mousemove", 40, 60, "click", 1)  # Lower modal backdrop, not the hide key.
        ping(link, 530)
        smoke.xd("mousemove", 824, 670, "click", 1)
        smoke.key("ctrl+a")
        smoke.xd("type", "moved")
        smoke.xd("mousemove", 1130, 528, "click", 1)
        editor_state(link, False, 0)
        expect(link, 53, "moved", "moved")

        page(link, 54, "covered", "untouched")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        time.sleep(.25)
        smoke.xd("type", "retained")
        pad(link, token, "lt")
        smoke.xd("mousemove", 220, 460, "mousedown", 1)
        smoke.send(link, {"Activation": dict(generation=54, active=False, visible=True, task="import:next")})
        ping(link, 541)
        smoke.xd("mouseup", 1)
        smoke.xd("type", "blocked")
        smoke.send(link, {"Activation": dict(generation=55, active=True, visible=True, task="import:next")})
        editor_state(link, True, token)
        editor_key(link, token, "end")
        pad(link, token, "a")
        navigate(link, "y")
        editor_state(link, False, 0)
        expect(link, 54, "covered", "retainedf")

        # Slow device refresh after closing the sidebar. Confirm must not
        # dismiss or submit a draft under its revoked revision.
        page(link, 60, "seconds", "60", keep=True)
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.xd("type", "45")
        smoke.send(link, {"SuspendPage": {"revision": 60}})
        smoke.send(link, {"Activation": dict(generation=61, active=False, visible=True, task="import:next")})
        smoke.send(link, {"Activation": dict(generation=62, active=True, visible=True, task="import:next")})
        editor_state(link, False, token)
        editor_key(link, token, "enter")
        ping(link, 620)
        page(link, 63, "seconds", "60", keep=True)
        smoke.send(link, {"SuspendPage": {"revision": 60}})
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 63, "seconds", "45")

        # An intervening write invalidates the saved original, even if a
        # later snapshot happens to show its old value again.
        page(link, 64, "seconds", "60", keep=True)
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.xd("type", "35")
        smoke.send(link, {"SuspendPage": {"revision": 64}})
        smoke.send(link, {"Activation": dict(generation=65, active=False, visible=False, task="import:next")})
        page(link, 65, "seconds", "90", keep=True)
        smoke.send(link, {"Activation": dict(generation=66, active=True, visible=True, task="import:next")})
        editor_state(link, False, token)
        editor_key(link, token, "enter")
        ping(link, 660)
        page(link, 67, "seconds", "60", keep=True)
        editor_key(link, token, "enter")
        ping(link, 670)
        navigate(link, "b")
        editor_state(link, False, 0)
        navigate(link, "a")
        fresh = editor_state(link, False)
        assert fresh != token
        editor_key(link, fresh, "enter")
        editor_state(link, False, 0)
        expect(link, 67, "seconds", "60")

        # Holding the main Enter key while another surface selects a word
        # must not submit the form on release.
        page(link, 70, "query")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        smoke.key("F3")
        for code in "nihao":
            editor_key(link, token, code)
        ping(link, 701)
        time.sleep(.15)
        smoke.xd("mousemove", 1160, 535, "mousedown", 1)
        time.sleep(.10)
        pad(link, token, "y")
        pad(link, token, "y", False)
        ping(link, 702)
        smoke.xd("mouseup", 1)
        time.sleep(.16)
        ping(link, 703)
        # Verify the same point really is Enter.
        smoke.xd("mousemove", 1160, 535, "click", 1)
        editor_state(link, False, 0)
        expect(link, 70, "query", "你好")

        # A new generation can reactivate the same editor without ever
        # deactivating the host. Drop the spelling and held confirmation.
        page(link, 71, "query", "draft")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.key("F3", "n", "i")
        smoke.xd("mousemove", 1130, 428, "mousedown", 1)
        time.sleep(.10)
        smoke.send(link, {"Activation": dict(generation=71, active=True, visible=True, task="import:next")})
        editor_state(link, False, token)
        smoke.xd("mouseup", 1)
        time.sleep(.16)
        ping(link, 711)
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 71, "query", "draft")

        page(link, 72, "query")
        navigate(link, "a")
        token = editor_state(link, False)
        smoke.xd("mousemove", 1130, 414, "mousedown", 1)
        time.sleep(.10)
        smoke.send(link, {"KeyboardReset": {"token": token}})
        ping(link, 721)
        smoke.xd("mouseup", 1)
        time.sleep(.14)
        ping(link, 722)
        smoke.key("F3", "F3")
        editor_key(link, token, "minus", shift=True)
        editor_key(link, token, "a")
        editor_key(link, token, "apostrophe", shift=True)
        editor_key(link, token, "enter")
        editor_state(link, False, 0)
        expect(link, 72, "query", '_"')
        page(link, 73, "first")
        navigate(link, "a")
        old = editor_state(link, False)
        held = time.monotonic_ns()
        smoke.send(link, {"EditorContact": dict(token=old, sequence=held)})
        navigate(link, "b")
        editor_state(link, False, 0)
        page(link, 74, "second")
        navigate(link, "a")
        new = editor_state(link, False)
        assert old != new
        editor_key(link, old, "a", sequence=held)
        editor_key(link, new, "b", sequence=held)
        pad(link, old, "x")
        editor_key(link, new, "c")
        editor_key(link, new, "enter")
        editor_state(link, False, 0)
        expect(link, 74, "second", "c")

        auto = dict(keyboard_routing=True, auto_keyboard=True)
        manual = dict(keyboard_routing=True, bottom_keyboard=True)
        smoke.send(link, {"Status": auto})
        page(link, 75, "automatic")
        navigate(link, "a")
        token = editor_state(link, True)
        smoke.send(link, {"Status": manual})
        editor_state(link, False, token)
        smoke.send(link, "ToggleKeyboard")
        editor_state(link, True, token)
        smoke.send(link, {"Status": auto})
        smoke.send(link, "ToggleKeyboard")
        smoke.send(link, {"Status": manual})
        editor_key(link, token, "escape")
        ping(link, 751)
        pad(link, token, "b")
        editor_state(link, False, token)
        navigate(link, "b")
        editor_state(link, False, 0)

        # A permit can be retired before the window loses focus. A secret
        # editor must disappear immediately, with an empty new input buffer.
        page(link, 76, "password", secret=True)
        navigate(link, "a")
        token = editor_state(link, False)
        editor_key(link, token, "x")
        smoke.send(link, {"SuspendPage": {"revision": 76}})
        editor_state(link, False, 0)
        editor_key(link, token, "enter")
        ping(link, 761)
        page(link, 77, "password", secret=True)
        navigate(link, "a")
        fresh = editor_state(link, False)
        assert fresh != token
        editor_key(link, fresh, "enter")
        editor_state(link, False, 0)
        expect(link, 77, "password", "")
        print("Mixed touch and controller commits, renewed activation and virtual shift passed")

print("Real X11 clipboard, long names, password isolation, direct keys, and popup routing passed")
