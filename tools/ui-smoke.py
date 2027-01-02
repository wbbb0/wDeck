#!/usr/bin/env python3
"""Drive the real UI over a private test socket. Run on an isolated X server."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid
import weakref
from collections import deque
from PIL import ImageGrab, Image, ImageChops, ImageDraw

def read_exact(link, size):
    # Timeout-mode sockets may return just the version before the length arrives.
    data = bytearray()
    while len(data) < size:
        chunk = link.recv(size - len(data))
        assert chunk, f"client closed after {len(data)} of {size} bytes"
        data.extend(chunk)
    return data

PROTOCOL = 2
snapshot_serials = weakref.WeakKeyDictionary()
windows = weakref.WeakKeyDictionary()
pending = weakref.WeakKeyDictionary()
# Some actor fixtures drive PrepareFrame/Activation via write() themselves.
# Scope the current binding to the registered socket, never to the binary.
management_tasks = weakref.WeakKeyDictionary()
settings_hosts = weakref.WeakSet()


def packet(link):
    header = read_exact(link, 6)
    version, size = struct.unpack("<HI", header)
    assert version == PROTOCOL and 0 < size <= 131072
    return json.loads(read_exact(link, size))


def read(link, anchors=False):
    while True:
        queued = pending.get(link)
        request = queued.popleft() if queued else packet(link)
        if anchors or "LaunchAnchor" not in request["command"]:
            return request


def management_task():
    return f"app:{uuid.uuid4()}"


def management_page(page, task, entry=1, movement="replay"):
    """Bind a copy of a service fixture to one instance and navigation entry."""
    assert isinstance(task, str) and task.startswith("app:") and task[4:], task
    assert type(entry) is int and 0 < entry < 1 << 64, entry
    assert movement in ("open", "push", "back", "replay", "category"), movement
    return dict(page, management_navigation=dict(task=task, entry=entry, movement=movement))


def write(link, obj):
    if isinstance(obj, dict) and link in windows and link not in settings_hosts:
        active = obj.get("Activation")
        if active and active["active"]:
            task = active["task"]
            if task.startswith("app:"):
                management_tasks[link] = task
            else:
                management_tasks.pop(link, None)
        page = obj.get("Page")
        if (page is not None and link in management_tasks
                and "management_navigation" not in page and "settings_navigation" not in page):
            # Unadorned actor fixtures are replays of one root entry. Keep an
            # explicit plan (even null or a stale task) intact for negative tests.
            obj = {"Page": management_page(page, management_tasks[link])}
    data = json.dumps(obj).encode()
    block = 256 * 1024 - 17
    if isinstance(obj, dict) and ("Library" in obj or "Applications" in obj) and len(data) > block:
        serial = snapshot_serials.get(link, 0)
        snapshot_serials[link] = serial + 1
        assert len(data) <= 192 * block
        for part, offset in enumerate(range(0, len(data), block)):
            body = data[offset:offset + block]
            header = struct.pack("<HIQBBB", PROTOCOL | 0x8000, len(body), serial,
                                 "Library" in obj, part, offset + block >= len(data))
            link.sendall(header + body)
        return
    link.sendall(struct.pack("<HI", PROTOCOL, len(data)) + data)


def frame_reply(link, key, expected):
    while True:
        request = packet(link)
        command = request["command"]
        if isinstance(command, dict) and any(k.startswith("Frame") for k in command):
            assert command == {key: expected}, (key, command)
            if key == "FrameReady":
                assert request["generation"] == expected["target"]["generation"]
            return
        pending.setdefault(link, deque()).append(request)


def send(link, obj, *, page=None):
    active = obj.get("Activation") if isinstance(obj, dict) else None
    if not active or not active["active"] or link not in windows:
        assert page is None, "a first-frame page requires an active registered window"
        return write(link, obj)
    target = dict(window=windows[link], task=active["task"], sidebar=active.get("sidebar", False),
                  generation=active["generation"])
    write(link, {"PrepareFrame": target})
    frame_reply(link, "FramePrepared", target)
    write(link, obj)
    if page is not None:
        write(link, {"Page": page})
    frame = dict(target=target, content=int(page is not None))
    write(link, {"PresentFrame": frame})
    frame_reply(link, "FrameReady", frame)
    write(link, {"CommitFrame": frame})


def activate_client(link, task, generation, *, active=True, visible=True, page=None):
    send(link, {"Activation": dict(task=task, generation=generation, active=active,
                                   visible=visible)}, page=page)


def expect_page_field(link, revision, key, value="", *, generation=None):
    request = read(link)
    expected = {"Field": dict(revision=revision, key=key, value=value)}
    if generation is not None:
        assert request["generation"] == generation, request
    assert request["command"] == expected, (expected, request)


def xd(*args):
    return subprocess.check_output(["xdotool",*map(str,args)], text=True)

def key(*keys):
    xd("key","--delay","72",*keys)
    time.sleep(0.27)

def screenshot(dir,name):
    time.sleep(0.12)
    frame=ImageGrab.grab().convert("RGB")
    assert frame.getextrema()[0][1]>35,"frame did not render"
    preview=frame.copy()
    preview.thumbnail((1152,648))
    preview.save(dir / (name + ".png"))
    return frame

def header_coordinates(frame, coordinates):
    scale=min(frame.width/960, frame.height/536)
    return tuple(round(value*scale) for value in coordinates)

def brand_marks(frame):
    background=frame.getpixel(header_coordinates(frame, (13, 30)))
    marks={}
    for name, box in [("logo", (26, 20, 55, 40)), ("wordmark", (56, 14, 141, 47))]:
        left, top, right, bottom=header_coordinates(frame, box)
        marks[name]=[]
        for y in range(top, bottom):
            for x in range(left, right):
                pixel=frame.getpixel((x, y))
                if max(abs(a-b) for a,b in zip(pixel, background))>64:
                    marks[name].append(((x, y), pixel))
        assert len(marks[name])>30, f"missing home {name}"
    return marks

def assert_brand(frame, marks, visible):
    for name, ink in marks.items():
        matches=sum(
            max(abs(a-b) for a,b in zip(frame.getpixel(point), color))<=12
            for point, color in ink
        )
        assert (matches/len(ink)>=0.75)==visible, (name, visible, matches, len(ink))

def fixtures(tmp):
    names=["旅路の記憶","星のかけら","水色図書館","Beside the Sea","Autumn","青い夜","午後の風","Notes","雨の街"]
    entries=[]
    for i, title in enumerate(names):
        art=Image.new("RGB",(720,420))
        d=ImageDraw.Draw(art)
        for y in range(420):
            d.line((0,y,719,y),fill=(20+i*13+int(y*.23),53+int(y*.21),65+i*5+int(y*.19)))
        d.ellipse((301,85,402,186),fill=(242,225,170))
        d.polygon([(0,230),(90,193),(220,259),(415,203),(615,310),(720,177),(720,420),(0,420)],fill=(28,56,63))
        d.polygon([(0,314),(248,259),(420,302),(720,248),(720,420),(0,420)],fill=(14,33,44))
        file=tmp/f"{i}.png"
        art.save(file)
        entries.append(dict(id=f"fixture-{i}",name=title,developer="ひかり工房",runner="proton",
                            favorite=i%3==2,available=True,last_played=0 if i in (1, 4) else 99-i,
                            added=99-i if i in (1, 4) else 1,
                            art=dict(cover=str(file),hero=str(file))))
    return entries

@contextmanager
def client(app, role, tmp, *, task=None, page=None, standby=False, before_show=None):
    """Start the requested host. Activation uses its instance task, never a role object."""
    if task is None:
        task = management_task() if isinstance(role, dict) else role
    assert isinstance(task, str) and task, task
    if isinstance(role, dict):
        assert set(role) == {"app"} and task.startswith("app:") and task[4:], (role, task)
    link,child=socket.socketpair()
    link.settimeout(10)
    env=dict(os.environ,WDECK_PIPE="stdin")
    if standby:
        env["WDECK_SWITCHER_STANDBY"]="1"
    p=subprocess.Popen([app],env=env,stdin=child,cwd=tmp)
    child.close()
    try:
        send(link,{"Hello":dict(role=role,theme={},status={"clock":"17:40","wifi":True,"battery":"78%","bluetooth":True})})
        if standby:
            # Standby consumes real messages and health probes with no surface.
            send(link, {"Tasks": []})
            send(link, {"Ping": 241})
            assert read(link)["command"] == {"Pong": 241}
            assert subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(p.pid)],
                                  stdout=subprocess.DEVNULL).returncode == 1
            if before_show:
                before_show(link)
            send(link, "ShowSwitcher")
        win=read(link)["command"]["Online"]["window"]
        if role in ("shell", "switcher"):
            # The real compositor maps these layers after registration.
            xd("windowmap", "--sync", win)
        xd("windowfocus","--sync",win)
        windows[link] = win
        if role == {"app": "settings"}:
            settings_hosts.add(link)
        activate_client(link, task, 1, page=page)
        if role == "files":
            send(link, "OpenFiles")
        if role == "switcher" and not standby:
            switcher_motion(link, 1)
        yield link, win
    finally:
        try: send(link,"Exit")
        except OSError:pass
        windows.pop(link, None)
        management_tasks.pop(link, None)
        settings_hosts.discard(link)
        pending.pop(link, None)
        link.close()
        try: p.wait(timeout=4)
        except subprocess.TimeoutExpired:
            p.terminate()
            p.wait()
        if p.returncode: print("client status",p.returncode,file=sys.stderr)


def exercise_frame_gate(app, tmp):
    with client(app, "home", tmp) as (link, window):
        write(link, {"Library": dict(games=[], apps=[])})

        def blocked(serial):
            write(link, {"Navigate": "x"})
            write(link, {"Ping": serial})
            assert read(link)["command"] == {"Pong": serial}, "Home acted before commit"

        for generation in (2, 3):
            target = dict(generation=generation, window=window, task="home", sidebar=False)
            write(link, {"PrepareFrame": target})
            frame_reply(link, "FramePrepared", target)
            write(link, {"Activation": dict(generation=generation, active=True,
                                             visible=True, task="home")})
            write(link, {"HomeTab": "system"})
            # Physical fragments must not advance the content counter.
            write(link, {"Applications": dict(apps=[], blurred_apps=["a" * 300000])})
            blocked(generation)
            frame = dict(target=target, content=2)
            write(link, {"PresentFrame": frame})
            frame_reply(link, "FrameReady", frame)
            if generation == 2:
                write(link, {"CancelFrame": target})
                cancelled = frame
                continue
            write(link, {"CommitFrame": cancelled})
            blocked(4)
            write(link, {"CommitFrame": frame})
            write(link, {"Navigate": "x"})
            assert read(link)["command"] == {"Open": "Power"}

        # Keep the same window, generation and item through the wake reply.
        # An X11 click commits at release, after Session has reopened input.
        page = quick_page(22, 42, 40, 0, "settings", "")["Page"]
        page.update(title="设置", style="List")
        page["fields"] = [dict(page["fields"][2], key=f"f{i}", label=f"设置 {i+1}", icon="")
                          for i in range(30)]
        send(link, {"Page": page})
        time.sleep(.4)
        width, height = ImageGrab.grab().size
        xd("mousemove", "--window", window, 8, 8, "sleep", .08)
        for ticket, already_held in [(12, False), (13, True)]:
            if already_held:
                xd("mousedown", 1, "sleep", .08)
            send(link, {"MainInput": dict(ticket=ticket, blocked=True)})
            assert read(link)["command"] == {"MainInputClosed": dict(ticket=ticket)}
            send(link, {"MainInput": dict(ticket=ticket-1, blocked=False)})
            send(link, {"Navigate": "a"})
            if not already_held:
                xd("mousemove", "--window", window, int(width*.33), int(height*.52),
                   "mousedown", 1, "sleep", .08)
            send(link, {"MainInput": dict(ticket=ticket, blocked=False)})
            send(link, {"Ping": ticket})
            assert read(link)["command"] == {"Pong": ticket}
            xd("mouseup", 1, "sleep", .08)
            send(link, {"Ping": ticket+1})
            assert read(link)["command"] == {"Pong": ticket+1}, "wake press activated a field"
            xd("click", 1)
            expect_page_field(link, 22, "f3", generation=3)

        # A held key continues to generate real X repeat events after wake.
        for ticket, held in [(14, "Down"), (15, "BackSpace")]:
            fields = list(page["fields"])
            if held == "BackSpace":
                fields[0] = dict(fields[0], control={"Text": dict(secret=False, limit=64)},
                                 value="abcdefghijklmnopqrst")
            send(link, {"Page": dict(page, id=f"wake-{held}", revision=ticket+10,
                                     cursor="f0", fields=fields)})
            time.sleep(.25)
            if held == "BackSpace":
                xd("key", "Return", "sleep", .18, "key", "End")
            send(link, {"MainInput": dict(ticket=ticket, blocked=True)})
            assert read(link)["command"] == {"MainInputClosed": dict(ticket=ticket)}
            xd("keydown", held, "sleep", .1)
            send(link, {"MainInput": dict(ticket=ticket, blocked=False)})
            xd("sleep", .96, "keyup", held, "key", held, "key", "Return")
            if held == "Down":
                expect_page_field(link, ticket+10, "f1")
            else:
                expect_page_field(link, ticket+10, "f0", "abcdefghijklmnopqrs")


def exercise_catalog_recovery(app, tmp):
    with client(app, "home", tmp) as (link, _):
        games = [dict(id=str(i), name=f"Game {i:05}", developer="x" * 720,
                      available=True, favorite=True) for i in range(23000)]
        for serial in (1, 2):
            write(link, {"Library": dict(games=games, apps=[])})
            write(link, {"GameVisited": dict(id="22999", at=123)})
            write(link, {"GameState": dict(id="22999", state=dict(running=True))})
            write(link, {"Navigate": "rb"})
            write(link, {"Navigate": "lb"})
            write(link, {"Ping": serial})
            assert read(link)["command"] == {"Pong": serial}
        write(link, {"SnapshotFailed": dict(library=True)})
        write(link, {"GameVisited": dict(id="0", at=999)})
        write(link, {"Navigate": "a"})
        assert read(link)["command"] == {"ReloadCatalog": dict(library=True)}
        write(link, {"Library": dict(games=[dict(id="fresh", name="New", available=True)], apps=[])})
        write(link, {"Navigate": "a"})
        assert read(link)["command"] == {"Game": dict(id="fresh", action="Play")}


def exercise_home_composition(app, tmp):
    with client(app, "home", tmp) as (link, _):
        games = fixtures(tmp)
        games[3]["name"] = "東京の夜"
        send(link, {"Library": dict(games=games, apps=[])})
        send(link, {"Status": {"keyboard_routing": True}})
        send(link, {"HomeTab": "library"})
        send(link, {"Navigate": "search"})
        token = read(link)["command"]["Editor"]["token"]
        assert token > 0
        time.sleep(.20)
        key("F3", "F3")
        xd("type", "toukyou")
        time.sleep(.16)
        # The third candidate is the kanji spelling. Point at the actual
        # candidate bar, not the third key on the keyboard.
        screen = ImageGrab.grab()
        unit = min(screen.width / 960, screen.height / 536)
        width = min(screen.width - 40 * unit, 840 * unit)
        left = (screen.width - width) / 2
        offered = width/unit - 32 - 136 - 35*2 - 55 - 7*6
        x = left + (16 + 136 + 35 + 5*6 + 2.5*offered/4) * unit
        y = (screen.height * .49 - (10 + 183 - 91 - 18) * unit)
        xd("mousemove", round(x), round(y), "click", 1)
        time.sleep(.12)
        send(link, {"Navigate": "y"})
        send(link, {"Ping": 83})
        assert read(link)["command"] == {"Editor": dict(token=0, visible=False)}
        assert read(link)["command"] == {"Pong": 83}
        send(link, {"Navigate": "a"})
        assert read(link)["command"] == {"Game": {"id": "fixture-3", "action": "Play"}}
        print("Home native editor, touch candidate and filtered game selection passed")


def exercise_home_tab_handoff(app, tmp):
    with client(app, "home", tmp) as (link, _):
        link.settimeout(4)

        def activation(generation, active):
            send(link, {"Activation": dict(generation=generation, active=active,
                                           visible=True, task="home")})

        def ping(serial):
            send(link, {"Ping": serial})
            assert read(link)["command"] == {"Pong": serial}

        def navigate(button):
            send(link, {"Navigate": button})

        def editor(visible, token=None):
            command = read(link)["command"]["Editor"]
            assert command["visible"] == visible, command
            assert command["token"] == token if token is not None else command["token"] > 0
            return command["token"]

        def destination(tab, page, generation):
            activation(generation - 1, False)
            send(link, {"HomeTab": tab})
            send(link, {"Page": page})
            activation(generation, True)
            ping(generation)

        def target(revision, name):
            result = quick_page(revision, 42, 40, 0, name, "check")["Page"]
            action = dict(result["fields"][0], key="check", label=name, icon="", control="Action")
            return dict(result, style="List", fields=[action])

        send(link, {"Library": dict(games=fixtures(tmp), apps=[])})
        send(link, {"Status": {"keyboard_routing": True}})
        send(link, {"HomeTab": "library"})
        navigate("search")
        token = editor(True)
        xd("type", "unsent-draft")
        ping(10)
        time.sleep(.18)
        text_area = (119, 220, 193, 251)
        draft = ImageGrab.grab().crop(text_area)
        activation(2, False)
        ping(11)
        activation(3, True)
        editor(True, token)
        ping(12)
        time.sleep(.18)
        assert ImageGrab.grab().crop(text_area).tobytes() == draft.tobytes()

        destination("system", target(21, "system fixture"), 5)
        send(link, {"KeyboardPad": dict(token=token, nav="a", pressed=True)})
        navigate("a")
        assert read(link)["command"] == {"Field": dict(revision=21, key="check", value="")}

        destination("library", None, 7)
        navigate("search")
        editor(True)
        ping(13)
        time.sleep(.18)
        assert ImageGrab.grab().crop(text_area).tobytes() != draft.tobytes()
        navigate("b")
        editor(False)
        navigate("b")
        editor(False, 0)

        time.sleep(.18)
        modal_area = (365, 235, 915, 485)
        before = ImageGrab.grab().crop(modal_area)
        navigate("y")
        game_menu(link, "fixture-0", 17)
        ping(14)
        time.sleep(.24)
        assert ImageGrab.grab().crop(modal_area).tobytes() != before.tobytes()
        destination("library", target(22, "library fixture"), 9)
        navigate("a")
        assert read(link)["command"] == {"Field": dict(revision=22, key="check", value="")}
        page = target(23, "device.audio")
        destination("system", page, 11)
        time.sleep(.25)
        header = (20, 6, 345, 60)
        before = ImageGrab.grab().crop(header).tobytes()
        send(link, {"SuspendPage": {"revision": 23}})
        activation(12, False)
        ping(23)
        time.sleep(.15)
        assert ImageGrab.grab().crop(header).tobytes() == before, "sidebar removed the settings sheet"
        activation(13, True)
        navigate("a")
        ping(24)
        send(link, {"Page": dict(page, revision=24)})
        navigate("a")
        assert read(link)["command"] == {"Field": dict(revision=24, key="check", value="")}
        print("Suspended device page remained visible and accepted only renewed actions")
        print("Home focus return keeps its draft and explicit navigation clears old drafts and menus")


def steam_application():
    return dict(id=":steam", title="Steam", icon="", summary="",
                frequent=True, last_access=0, running=False)


def exercise(app,dir,tmp):
    with client(app, "home", tmp) as (link, win):
        assert xd("getwindowname", win).strip()=="wDeck · 主页"
        send(link,{"Library":{"games":[],"apps":[]}})
        time.sleep(.4)
        screenshot(dir,"empty")
        check_volume_indicator(link, "home")
        games = fixtures(tmp)
        apps = [dict(id=f"app-{i}", title=f"应用 {i}", icon=games[i%9]["art"]["cover"],
                     summary="", frequent=True, last_access=0, running=False) for i in range(42)]
        apps.insert(0, steam_application())
        send(link,{"Library":{"games":games,"apps":apps}})
        time.sleep(.55)
        brand=brand_marks(screenshot(dir,"home"))
        def click(x, y=40):
            xd("mousemove", x, y, "click", 1)
            time.sleep(.22)

        link.settimeout(3)
        click(430)
        assert_brand(screenshot(dir,"favorites"), brand, True)
        click(240)
        assert_brand(screenshot(dir,"applications"), brand, True)
        key("Return")
        assert read(link)["command"] == {"Open": "Steam"}
        click(520)
        key("Return")
        assert read(link)["command"] == {"Open": "Layouts"}
        page = quick_page(22, 42, 40, 0, "settings", "")["Page"]
        page.update(title="系统设置", style="List")
        page["fields"] = [dict(page["fields"][2], key=f"f{i}", label=f"设置 {i+1}", icon="")
                          for i in range(30)]
        send(link, {"Page":page})
        time.sleep(.2)
        key(*(["Down"]*10))
        frame=screenshot(dir, "settings-scroll")
        assert_brand(frame, brand, False)
        left=frame.crop(header_coordinates(frame, (124, 13, 300, 48)))
        assert all(lo==hi for lo,hi in left.getextrema()), "caption next to back button"
        title=frame.crop(header_coordinates(frame, (420, 13, 540, 48)))
        assert any(lo!=hi for lo,hi in title.getextrema()), "missing centered page title"
        click(420, 604)
        assert read(link)["command"] == {"Field":{"revision":22,"key":"f10","value":""}}
        key("Page_Up")
        xd("mousemove", 260, 535, "mousedown", 1, "mousemove", 260, 404,
           "sleep", .06, "mousemove", 260, 269, "sleep", .14, "mouseup", 1)
        time.sleep(.3)
        screenshot(dir, "settings-drag")
        key("Return")
        request = read(link)["command"]
        assert request == {"Field":{"revision":22,"key":"f4","value":""}}, request
        key("Page_Up")
        xd("mousemove", 260, 535, "mousedown", 1, "sleep", .025,
           "mousemove", 260, 404, "sleep", .045, "mousemove", 260, 269, "mouseup", 1)
        time.sleep(.7)
        key("Return")
        request = read(link)["command"]["Field"]
        assert request["revision"] == 22 and int(request["key"][1:]) > 4, request
        page.update(title="同一设置页", cursor="f0", progress="正在加载")
        send(link, {"Page":page})
        time.sleep(.22)
        xd("mousemove", 260, 535, "mousedown", 1, "mousemove", 260, 404)
        send(link, {"Page":dict(page, revision=23, title="设置", progress="正在刷新")})
        # A background catalog update can even reorder apps without replacing this settings sheet.
        send(link, {"Library":{"games":[dict(game, running=True) for game in games], "apps":apps[::-1]}})
        send(link, {"Ping":4})
        assert read(link)["command"] == {"Pong":4}
        xd("mousemove", 260, 269, "sleep", .14, "mouseup", 1)
        key("Return")
        request = read(link)["command"]["Field"]
        assert request == {"revision":23,"key":"f4","value":""}, request

        def refresh_held(revision):
            send(link, {"Page": dict(page, revision=revision)})
            send(link, {"Ping": revision})
            assert read(link)["command"] == {"Pong": revision}

        # The first motion can arrive after the page update. A vertical pan
        # still belongs to this sheet, but a pending tap cannot borrow a new permit.
        key("Page_Up")
        xd("mousemove", 260, 535, "mousedown", 1, "sleep", .04)
        refresh_held(24)
        xd("mousemove", 260, 269, "sleep", .14, "mouseup", 1)
        key("Return")
        request = read(link)["command"]
        assert request == {"Field": dict(revision=24, key="f4", value="")}, request
        key("Page_Up")
        xd("mousemove", 420, 375, "mousedown", 1, "sleep", .04)
        refresh_held(25)
        xd("mouseup", 1)
        key("Return")
        request = read(link)["command"]
        assert request == {"Field": dict(revision=25, key="f0", value="")}, request

        # Reacquiring the same window must not resurrect the previous drag.
        xd("mousemove", 260, 535, "mousedown", 1, "sleep", .04)
        for generation, active in [(2, False), (3, True)]:
            send(link, {"Activation": dict(generation=generation, active=active,
                                            visible=True, task="home")})
        refresh_held(26)
        xd("mousemove", 260, 269, "sleep", .14, "mouseup", 1)
        key("Return")
        request = read(link)["command"]
        assert request == {"Field": dict(revision=26, key="f0", value="")}, request
        send(link, {"Ping":1})
        assert read(link)["command"] == {"Pong":1}
        click(80)
        assert read(link)["command"] == "Back"
        send(link,{"Page":None})
        time.sleep(.2)
        click(330)
        assert_brand(screenshot(dir,"library-return"), brand, True)
        key("Down")
        screenshot(dir,"grid")
        key("Menu")
        game_menu(link, "fixture-4", 32)
        screenshot(dir,"menu")
        choose_favorite(link, 32)
        key("e","e")
        assert_brand(screenshot(dir,"system"), brand, True)
        key("Return")
        assert read(link)["command"]=={"Open":"Layouts"}
        send(link,{"Theme":{"light":True,"accent":4}})
        key("q","q","Page_Up")
        screenshot(dir,"light")
        key("space")
        screenshot(dir,"library-menu")
        key("Escape","ctrl+f")
        screenshot(dir,"editor")
        key("Escape")
        print("Home UI smoke passed")
        return brand


def game_menu(link, game_id, revision, patch=False):
    command = read(link)["command"]
    assert command == {"Game": {"id": game_id, "action": "Menu"}}, command
    page = quick_page(revision, 42, 40, 0, "game.menu." + game_id, "")["Page"]
    row = page["fields"][2]
    fields = [dict(row, key="favorite", label="加入收藏", icon="favorite", value="", control="Action"),
              dict(row, key="settings", label="游戏管理", icon="settings", value=""),
              dict(row, key="profile", label="输入布局", icon="gamepad", value="默认")]
    if patch:
        fields.append(dict(row, key="patch", label="安装补丁", icon="download", value="", control="Action"))
    send(link, {"Page": dict(page, title="示例游戏", style="Dialog", fields=fields)})
    browse_applied(link)


def choose_favorite(link, revision):
    key("Return")
    expect_page_field(link, revision, "favorite")
    send(link, {"Page": None})
    browse_applied(link)


def quick_page(revision, brightness, volume, profile, page_id, cursor):
    def field(key, label, icon="", value="", control="Link"):
        return dict(key=key, label=label, detail="", value=value, icon=icon,
                    control=control, disabled=False, primary=False)

    def slider(key, label, icon, minimum, step, value):
        return field(key, label, icon, control={"Range": {
            "min": minimum, "max": 100, "step": step, "value": value,
        }})

    return {"Page": dict(
        id=page_id, revision=revision, title="快速控制", note="", art="", style="Quick",
        fields=[slider("volume", "音量", "volume", 0, 5, volume),
                slider("brightness", "主屏亮度", "sun", 1, 1, brightness),
                field("wifi", "Wi-Fi", "wifi", "开"), field("bluetooth", "蓝牙", "bluetooth", "关"),
                field("profile", "性能档位", control={"Choice": {
                    "items": ["均衡", "性能", "节能"], "index": profile,
                }}),
                field("quiet", "免打扰", control={"Toggle": False}),
                field("display", "显示与亮度", "sun"), field("audio", "音频设备", "volume")],
        cursor=cursor, primary="", secondary="", steps=[], step=0, error="",
    )}


def browse_reply(link, request, entries=(), **fields):
    page = dict(serial=request["serial"], browser=request["browser"],
                path=request["path"], entries=list(entries), error="", truncated=False)
    page.update(fields)
    send(link, {"Browse":page})


def local_selection(request, purpose, row, scope=0):
    return {"Select": dict(purpose=purpose, browser=request["browser"], serial=request["serial"],
                           choice={"Row": row}, scope=scope)}


def browse_applied(link):
    # The X11 key queue can beat a page update from the IPC reader.
    # Require the client's receipt before acting on a synthetic listing.
    send(link, {"Ping":90})
    event = read(link)["command"]
    assert event == {"Pong":90}, event


def file_request(link, ticket, purpose, path):
    send(link, {"FileRequest": dict(request=ticket, purpose={"Pick": purpose}, path=path)})
    opened = read(link)["command"]["FileTab"]["Opened"]
    listing = read(link)["command"]["Browse"]
    assert opened == dict(request=ticket, browser=listing["browser"]), opened
    assert listing["path"] == path, listing
    assert read(link)["command"] == {"FileTab": {"Current": dict(browser=listing["browser"])}}
    return listing


def finish_file_request(link, ticket, listing, selection=None, pending=False):
    command = read(link)["command"]
    assert command == {"FileTab": {"Finish": dict(request=ticket, browser=listing["browser"],
                                                  serial=listing["serial"], selection=selection)}}, command
    send(link, {"RetireFileRequest": ticket})
    if pending:
        assert read(link)["command"] == {"CancelBrowse": dict(browser=listing["browser"],
                                                               serial=listing["serial"])}
    assert read(link)["command"] == {"FileTab": {"Closed": dict(request=ticket, empty=False)}}


def network_operation(link, kind, browser, request=None):
    operation = read(link)["command"]["Network"][kind]
    assert operation["browser"] == browser and operation["serial"] > 0, (kind, browser)
    if kind == "Save":
        assert operation["request"] == request, (browser, request)
    return operation


def network_closed(link, browser):
    command = read(link)["command"]
    assert command == {"Network": {"Close": dict(browser=browser)}}, command


def open_delegated_tab(link, ticket, purpose, path=""):
    # FileTab lifecycle receipts can precede the frame commit. Directory reads cannot.
    send(link, {"FileRequest": dict(request=ticket, purpose=purpose, path=path)})
    send(link, {"Ping": ticket})
    command = read(link)["command"]
    assert "Opened" in command.get("FileTab", {}), ("missing FileTab.Opened", ticket, command)
    opened = command["FileTab"]["Opened"]
    browser = opened["browser"]
    assert browser > 0 and opened == dict(request=ticket, browser=browser), opened
    assert read(link)["command"] == {"FileTab": {"Current": dict(browser=browser)}}
    assert read(link)["command"] == {"Pong": ticket}
    return browser


def retire_network_tab(link, ticket, browser):
    send(link, {"RetireFileRequest": ticket})
    network_closed(link, browser)
    assert read(link)["command"] == {"FileTab": {"Closed": dict(request=ticket, empty=False)}}


def exercise_files_frame_setup(app, tmp):
    with client(app, "files", tmp) as (link, window):
        initial = read(link)["command"]["Browse"]
        browse_reply(link, initial)
        browse_applied(link)

        def prepare(generation):
            target = dict(window=window, task="files", generation=generation, sidebar=False)
            write(link, {"PrepareFrame": target})
            frame_reply(link, "FramePrepared", target)
            write(link, {"Activation": dict(generation=generation, active=True,
                                             visible=True, task="files")})
            return dict(target=target, content=0)

        def present(frame):
            write(link, {"PresentFrame": frame})
            frame_reply(link, "FrameReady", frame)
            serial = frame["target"]["generation"]
            write(link, {"Ping": serial})
            assert read(link)["command"] == {"Pong": serial}, "setup escaped before commit"

        cancelled = prepare(2)
        picker = open_delegated_tab(link, 1, {"Pick": "Root"}, "/tmp")
        assert picker != initial["browser"]
        present(cancelled)
        write(link, {"CancelFrame": cancelled["target"]})
        retry = prepare(3)
        present(retry)
        write(link, {"CommitFrame": retry})
        reply = read(link)
        request = reply["command"]["Browse"]
        assert reply["generation"] == 3 and request["browser"] == picker and request["path"] == "/tmp"
        browse_reply(link, request)
        browse_applied(link)
        write(link, {"Navigate": "close"})
        finish_file_request(link, 1, request)

        # Session binds the network request to the temporary browser only after Opened.
        cancelled = prepare(4)
        browser = open_delegated_tab(link, 2, {"Network": 41})
        add = {"Network": {"Add": dict(request=41, browser=browser)}}
        write(link, {"Network": {"Catalog": []}})
        write(link, add)
        present(cancelled)
        write(link, {"CancelFrame": cancelled["target"]})
        retry = prepare(5)
        write(link, add)
        present(retry)
        write(link, {"CommitFrame": retry})
        write(link, {"Ping": 6})
        reply = read(link)
        query = reply["command"]["Network"]["Query"]
        assert reply["generation"] == 5 and query["browser"] == browser and query["serial"] > 0
        assert query["query"] == "Discover" and query["password"] is None
        assert read(link)["command"] == {"Pong": 6}, "cancelled discovery was replayed"
        write(link, {"Navigate": "b"})
        assert read(link)["command"] == {"Network": {"Cancel": query["serial"]}}
        assert read(link)["command"] == {"Network": {"EndDiscovery": query["serial"]}}
        assert read(link)["command"] == {"Network": {"CancelAdd": add["Network"]["Add"]}}
        retire_network_tab(link, 2, browser)


def exercise_patch_pickers(home, out, tmp):
    def nav(*keys):
        for button in keys:
            send(link, {"Navigate": button})

    def expect(ticket, action):
        command = read(link)["command"]
        assert command == {"Patch": {"Act": dict(ticket=ticket, action=action)}}, command

    with client(home, "home", tmp) as (link, win):
        game = dict(fixtures(tmp)[0], runner="steam")
        send(link, {"Library": {"games": [game], "apps": []}})
        browse_applied(link)
        nav("y")
        game_menu(link, game["id"], 41, patch=True)
        nav("down", "down", "down", "a")
        expect_page_field(link, 41, "patch")

    files = home.with_name("wdeck-files")
    with client(files, "files", tmp) as (link, win):
        root = read(link)["command"]["Browse"]
        folder = dict(path="/mods", name="Mods", directory=True, size=None, detail="", icon="")
        browse_reply(link, root, [folder])
        browse_applied(link)
        nav("a")
        listing = read(link)["command"]["Browse"]
        browse_reply(link, listing, [dict(folder, path="Data", name="Data")],
                     start=96, total=97, patch_rows=[0], parent="/mods")
        browse_applied(link)
        nav("y", "down", "a")
        command = read(link)["command"]
        assert command == {"Patch": {"FromFiles": dict(browser=listing["browser"],
                                                       serial=listing["serial"], row=0)}}, command
        ticket = dict(request=3, step=7, revision=1)
        games = [dict(id=g["id"], name=g["name"], detail="Steam · /library",
                      unavailable="游戏正在运行" if i == 0 else "", favorite=g["favorite"],
                      cover=g["art"]["cover"]) for i, g in enumerate(fixtures(tmp))]
        query = dict(text="", favorites=False, sort="Recent")
        picker = dict(title="选择游戏", subtitle="Data", note="", start=0, total=len(games),
                      cursor=0, ticket=ticket, content={"Games": dict(games=games, query=query)})
        send(link, {"Patch": picker})
        browse_applied(link)
        time.sleep(.4)
        frame = screenshot(out, "patch-games")
        nav("a", "y", "rb", "right", "a")
        expect(ticket, {"Select": 1})
        x, y = header_coordinates(frame, (410, 165))
        xd("mousemove", x, y, "click", 1)
        browse_applied(link)
        xd("mousedown", 1)
        try:
            browse_reply(link, listing, error="stale under picker")
            send(link, {"Network": "DiscoveryReset"})
            browse_applied(link)
        finally:
            xd("mouseup", 1)
        expect(ticket, {"Select": 2})
        # A prefetched page must retire old presses but keep the user's
        # local filter menu and unsubmitted search text on the same query.
        nav("x", "down")
        ticket = dict(ticket, revision=2)
        send(link, {"Patch": dict(picker, ticket=ticket)})
        nav("a")
        expect(ticket, {"Query": dict(query, favorites=True)})
        nav("x", "a")
        browse_applied(link)
        time.sleep(.2)
        xd("type", "123")
        time.sleep(.1)
        ticket = dict(ticket, revision=3)
        send(link, {"Patch": dict(picker, ticket=ticket)})
        nav("y")
        expect(ticket, {"Query": dict(query, text="123")})
        nav("x", "a")
        browse_applied(link)
        activate_client(link, "files", 2, active=False, visible=False)
        activate_client(link, "files", 3)
        nav("b")
        expect(ticket, "Back")
        send(link, {"Patch": None})
        browse_applied(link)

        # A later ordinary tab B must not become the patch return target.
        send(link, {"OpenPath": "/second"})
        other = read(link)["command"]["Browse"]
        assert other["browser"] != listing["browser"]
        browse_reply(link, other)
        browse_applied(link)
        send(link, {"RestoreFileTab": listing["browser"]})
        restored = read(link)["command"]["Browse"]
        assert restored["path"] == "/mods" and restored["browser"] == listing["browser"]
        assert restored["serial"] != listing["serial"] and restored["focus"]["path"] == "/mods/Data"
        browse_reply(link, listing, [dict(folder, path="stale")], parent="/mods")
        nav("a")
        browse_applied(link)
        browse_reply(link, restored, [dict(folder, path="Data", name="Data")], parent="/mods")
        browse_applied(link)
        nav("a")
        child = read(link)["command"]["Browse"]
        assert child["path"] == "/mods/Data"
        browse_reply(link, child)
        browse_applied(link)
        nav("close")
        network_closed(link, listing["browser"])
        # Neither a missing A nor a delegated target can recreate a tab or
        # adopt its old request. Use B and leave the delegate to its owner.
        send(link, {"RestoreFileTab": listing["browser"]})
        fallback = read(link)["command"]["Browse"]
        assert fallback["browser"] == other["browser"] and fallback["path"] == "/second"
        browse_reply(link, fallback)
        browse_applied(link)
        delegated = file_request(link, 601, "Source", "/picker")
        browse_reply(link, delegated)
        browse_applied(link)
        send(link, {"RestoreFileTab": delegated["browser"]})
        assert read(link)["command"] == {"FileTab": {"Current": dict(browser=other["browser"])}}
        fallback = read(link)["command"]["Browse"]
        assert fallback["browser"] == other["browser"]
        browse_reply(link, fallback)
        browse_applied(link)
        retire_network_tab(link, 601, delegated["browser"])

    def page(revision, mode="Members", **options):
        ticket = dict(request=8, step=5, revision=revision)
        rows = [dict(name="Data" if i == 0 else f"patch-{i:03}.xp3", detail="",
                     directory=i == 0, selectable=True, selected=i == 1) for i in range(20)]
        data = dict(mode=mode, rows=rows, current=mode != "Members", select_all=True,
                    all_selected=False, done=True, hidden=False)
        data.update(options)
        picker = dict(ticket=ticket, title="选择补丁内容", subtitle="Game", note="已选 1 项",
                      start=96, total=120, cursor=96, content={"Rows": data})
        return dict(id="patch.picker", revision=revision, title="安装补丁", note="", art="",
                    style="List", fields=[], cursor="", primary="", secondary="", steps=[],
                    step=0, error="", patch=picker)

    first = page(1)
    with client(home, {"app": "game"}, tmp, page=first) as (link, win):
        ticket = first["patch"]["ticket"]
        frame = screenshot(out, "patch-members")
        nav("a", "y", "down", "a", "rb", "x", "b")
        for expected in [{"Open": 96}, {"Select": 96}, {"Select": 97}, "SelectAll", "Done", "Back"]:
            expect(ticket, expected)
        # Both pointer regions must survive drag and projection replacement.
        x, y = header_coordinates(frame, (875, 124))
        xd("mousemove", x, y, "click", 1)
        expect(ticket, {"Select": 96})
        xd("mousemove", x // 3, y, "click", 1)
        expect(ticket, {"Open": 96})
        xd("mousemove", x, y, "mousedown", 1, "mousemove", x, y + 110, "mouseup", 1)
        browse_applied(link)
        xd("mousemove", x, y, "mousedown", 1)
        send(link, {"Page": page(2)})
        browse_applied(link)
        xd("mouseup", 1)
        browse_applied(link)
        source = page(3, "Source")
        send(link, {"Page": source})
        browse_applied(link)
        nav("up", "a")
        expect(source["patch"]["ticket"], "Current")
        # A blocked descendant may still be browsed, never selected.
        locked = page(4, select_all=False, done=False)
        for row in locked["patch"]["content"]["Rows"]["rows"]:
            row["selectable"] = False
        send(link, {"Page": locked})
        browse_applied(link)
        nav("y", "rb", "x", "a")
        expect(locked["patch"]["ticket"], {"Open": 96})
        preview = dict(locked, id="patch.preview", revision=5, patch=None, fields=[
            dict(key="patch.install", label="安装补丁", detail="", value="", icon="",
                 control="Action", disabled=False, primary=False, footer=dict(nav="y", emphasis="Danger"))
        ])
        send(link, {"Page": preview})
        browse_applied(link)
        nav("a")
        browse_applied(link)
        time.sleep(.5)
        nav("y", "y")
        expect_page_field(link, 5, "patch.install")
        browse_applied(link)
        # There is no selectable body row on the result page. Escape, the
        # pointer and controller must use the same current footer grant.
        back = dict(preview["fields"][0], key="back", label="返回",
                    footer=dict(nav="b", emphasis="Normal"))
        result = dict(preview, id="patch.result", title="补丁安装结果", revision=6,
                      fields=[back], error="游戏安装已变化")
        send(link, {"Page": result})
        browse_applied(link)
        nav("b")
        expect_page_field(link, 6, "back")
        key("Escape")
        expect_page_field(link, 6, "back")
        width, height = map(int, xd("getdisplaygeometry").split())
        unit = min(width / 960, height / 536)
        xd("mousemove", "--window", win, round(48 * unit), height - round(26 * unit),
           "mousedown", 1, "sleep", .08)
        send(link, {"Page": dict(result, revision=7)})
        browse_applied(link)
        xd("mouseup", 1)
        browse_applied(link)
        xd("click", 1)
        expect_page_field(link, 7, "back")
        browse_applied(link)
    print("Patch picker ownership, row choices, locked selections and preview guard passed")


@contextmanager
def browser_press(link, win, x, y):
    xd("mousemove", "--window", win, x, y, "mousedown", 1, "sleep", .08)
    try:
        yield
        browse_applied(link)
        time.sleep(.11)
    finally:
        xd("mouseup", 1)
    time.sleep(.1)


def exercise_browser_scroll(app, role, tmp):
    """The second half of the same drag must still reach the foreground list."""
    files = role == "files"
    with client(app, role, tmp, task="files" if files else "import:slow") as (link, win):
        def pick(path):
            send(link, {"Pick": dict(purpose="Source", path=path)})
        if not files:
            pick("/slow")
        slow = read(link)["command"]["Browse"]
        if files:
            send(link, {"OpenPath": "/live"})
        else:
            activate_client(link, "import:live", 2)
            pick("/live")
        live = read(link)["command"]["Browse"]
        assert slow["browser"] != live["browser"]
        rows = [dict(name=f"Directory {i:03}", path=f"/live/{i}", directory=True,
                     size=None, detail="", icon="") for i in range(60)]
        browse_reply(link, live, rows)
        browse_applied(link)
        time.sleep(.25)
        xd("mousemove", "--window", win, 340, 547, "mousedown", 1,
           "mousemove", 340, 390, "sleep", .12)
        try:
            browse_reply(link, slow, [dict(rows[0], path="/slow/sub")])
            browse_reply(link, live, error="stale duplicate")
            send(link, {"Network": {"Result": dict(serial=slow["serial"], result={"Ok": []})}})
            send(link, {"Network": "DiscoveryReset"})
            send(link, "LocationsChanged")
            if not files:
                # Session can also renew the parent while the picker is open.
                parent = quick_page(71, 42, 40, 0, "import:live", "wifi")["Page"]
                send(link, {"Page": dict(parent, style="List")})
            browse_applied(link)
            xd("mousemove", 340, 220, "sleep", .14)
        finally:
            xd("mouseup", 1)
        send(link, {"Navigate": "a"})
        reply = read(link)["command"]["Browse"]
        assert reply["path"] == "/live/4", (role, reply)
        if not files:
            send(link, {"ImportPickerClosed": dict(task="import:live")})
            network_closed(link, live["browser"])
            assert read(link)["command"] == {"CancelBrowse": dict(browser=live["browser"], serial=reply["serial"])}
            send(link, {"Navigate": "a"})
            expect_page_field(link, 71, "wifi", generation=2)

    if files:
        # Identical row numbers in two tabs are not the same click target.
        with client(app, role, tmp) as (link, win):
            root = read(link)["command"]["Browse"]
            browse_reply(link, root, [dict(rows[0], path="/other")])
            send(link, {"Navigate": "a"})
            other = read(link)["command"]["Browse"]
            assert other["path"] == "/other"
            browse_reply(link, other, [dict(row, name=f"Other {i:03}", path=f"/other/{i}")
                                       for i, row in enumerate(rows)])
            send(link, {"OpenPath": "/live"})
            live = read(link)["command"]["Browse"]
            browse_reply(link, live, rows)
            browse_applied(link)
            # Compare only row labels, excluding the tab strip and path.
            xd("mousemove", 1, 1)
            labels = (130, 185, 660, 570)
            original = settled_content(labels)
            send(link, {"Navigate": "lb"})
            browse_applied(link)
            assert settled_content(labels) != original
            send(link, {"Navigate": "rb"})
            browse_applied(link)
            assert settled_content(labels) == original
            with browser_press(link, win, 340, 202):
                send(link, {"Navigate": "lb"})
            browse_applied(link)
            xd("click", 1)
            chosen = read(link)["command"]["Browse"]
            assert chosen["path"] == "/other/0"
            browse_reply(link, chosen, rows)
            browse_applied(link)

            # The same footer shortcut is valid across an unrelated reply,
            # but a press cannot migrate to a different tab.
            with browser_press(link, win, 74, 684):
                send(link, {"Navigate": "rb"})
            browse_applied(link)
            with browser_press(link, win, 74, 684):
                browse_reply(link, other, error="retired request")
            fresh = read(link)["command"]["Browse"]
            assert fresh["path"] == "" and fresh["browser"] not in (live["browser"], other["browser"])


def exercise_files_share(app, tmp):
    with client(app, "files", tmp) as (link, win):
        listing = read(link)["command"]["Browse"]
        entry = dict(path="/local", name="目录", directory=True, size=None, detail="", icon="")
        browse_reply(link, listing, [entry])
        browse_applied(link)

        def nav(button):
            send(link, {"Navigate": button})

        def begin():
            send(link, {"Ping": 42})
            command = read(link)["command"]
            assert "PrivateSurface" in command, "Files did not request preview protection"
            token = command["PrivateSurface"]["Begin"]
            assert read(link)["command"] == {"Pong": 42}, "shared before protection"
            return token

        def confirm(token, request):
            send(link, {"PreviewShielded": token})
            assert read(link)["command"] == {"Share": {"Files": dict(
                id=token, browser=request["browser"])}}
            send(link, {"PreviewShielded": token})
            browse_applied(link)

        def view(token, closed=False):
            send(link, {"Share": dict(id=token, closed=closed, networks=[], selected="",
                                      address="", hotspot=None, note="已打开", free=None, transfers=[])})

        def closed(token):
            assert read(link)["command"] == {"Share": {"Close": dict(id=token)}}
            assert read(link)["command"] == {"PrivateSurface": {"End": token}}
            send(link, {"PreviewShielded": token})
            browse_applied(link)

        nav("down")
        nav("a")
        first = begin()
        confirm(first, listing)
        view(first)
        activate_client(link, "files", 2, active=False)
        activate_client(link, "files", 3)
        browse_applied(link)
        nav("b")
        closed(first)

        # Covering the opening page must invalidate late privacy and admission replies.
        for generation, shield in ((4, False), (6, True)):
            nav("a")
            pending = begin()
            if shield:
                confirm(pending, listing)
            activate_client(link, "files", generation, active=False)
            closed(pending)
            activate_client(link, "files", generation + 1)
            send(link, {"PreviewShielded": pending})
            if shield:
                view(pending)
            browse_applied(link)

        # An asynchronous network row inserted above the focused command
        # must preserve its identity. Never accept the previous shield.
        send(link, {"Network": {"Catalog": []}})
        browse_applied(link)
        key("Return")
        second = begin()
        assert first != second
        send(link, {"PreviewShielded": first})
        browse_applied(link)
        confirm(second, listing)
        view(second)
        view(pending)
        view(pending, closed=True)
        send(link, "OpenFiles")
        browse_applied(link)
        nav("b")
        closed(second)

        # The pointer activates the same row even with the focus elsewhere.
        nav("up")
        browse_applied(link)
        xd("mousemove", "--window", win, 340, 348, "click", 1)
        third = begin()
        confirm(third, listing)
        send(link, {"OpenPath": "/local"})
        assert read(link)["command"] == {"Share": {"Close": dict(id=third)}}
        assert read(link)["command"] == {"PrivateSurface": {"End": third}}
        other = read(link)["command"]["Browse"]
        assert other["browser"] != listing["browser"]
        browse_reply(link, other, [entry])
        browse_applied(link)
        nav("lb")
        nav("a")
        fourth = begin()
        # Withhold protection. The timeout must retire the page and a late
        # receipt must not open a service, including during the next attempt.
        closed(fourth)
        nav("a")
        retry = begin()
        confirm(retry, listing)
        # Protection succeeded but Session never acknowledged opening.
        closed(retry)
        nav("a")
        restored = begin()
        confirm(restored, listing)
        view(restored)
        activate_client(link, "files", 8, active=False)
        activate_client(link, "files", 9)
        send(link, {"FileAction": "Available"})
        send(link, "OpenFiles")
        assert read(link)["command"]["FileAction"] == {"Browser": listing["browser"]}
        refreshed = read(link)["command"]["Browse"]
        assert refreshed["browser"] == listing["browser"]
        browse_reply(link, refreshed, [entry])
        browse_applied(link)
        nav("b")
        closed(restored)
        print("Files sharing, focus after catalog changes, protection timeout and re-entry passed")


def exercise_file_visit(app, tmp):
    with client(app, "files", tmp) as (link, _):
        link.settimeout(3)
        def listing(path, child):
            request = read(link)["command"]["Browse"]
            assert request["path"] == path, request
            browse_reply(link, request, [dict(path=child, name=Path(child).name, directory=True,
                                              size=None, detail="", icon="")])
            browse_applied(link)
            return request["browser"]

        browser = listing("", "/folder")
        key("Return")
        assert listing("/folder", "/folder/sub") == browser
        send(link, {"VisitFiles": dict(request=41, path="/folder", reveal=False)})
        assert listing("/folder", "/folder/sub") == browser
        key("Return")
        listing("/folder/sub", "/folder/sub/more")
        key("Escape")
        listing("/folder", "/folder/sub")
        send(link, {"Navigate": "b"})
        assert read(link)["command"] == {"FileTab": {"Return": {"request": 41}}}
        send(link, "EndFileVisit")
        key("Escape")
        assert listing("", "/folder") == browser

        send(link, {"VisitFiles": dict(request=42, path="/folder/file", reveal=True)})
        assert listing("/folder", "/folder/sub") != browser
        key("Escape")
        assert read(link)["command"] == {"FileTab": {"Return": {"request": 42}}}
        key("ctrl+t")
        listing("", "/elsewhere")
        send(link, {"Navigate": "lb"})
        browse_applied(link)
        key("Escape")
        listing("", "/folder")
        print("File visits respect the landing, ordinary history and manual tab changes")


def exercise_files(app, out, tmp, brand):
    exercise_file_visit(app, tmp)
    exercise_files_share(app, tmp)
    with client(app, "files", tmp) as (link, win):
        assert xd("getwindowname", win).strip()=="wDeck · 文件管理"
        link.settimeout(3)
        for name in ["first", "second", "third", "fourth"]:
            request=read(link)["command"]["Browse"]
            entry=dict(path="/"+name, name=name, directory=True, size=None, detail="", icon="")
            browse_reply(link, request, [entry])
            time.sleep(.26)
            if name!="fourth":
                key("ctrl+t")
        assert_brand(screenshot(out,"file-tabs"), brand, False)
        xd("mousemove", "--window", win, 80, 40, "click", 1)
        key("Left", "Right")
        send(link, {"Ping":1})
        assert read(link)["command"] == {"Pong":1}, "arrows entered or left the root"
        key("Return")
        request=read(link)["command"]["Browse"]
        assert request["path"]=="/first", request
        entries=[dict(entry, name=f"测试目录 {i:03}", path=f"/first/{i}") for i in range(60)]
        browse_reply(link, request, entries)
        time.sleep(.4)
        xd("mousemove", 340, 547, "mousedown", 1, "mousemove", 340, 390, "sleep", .08,
           "mousemove", 340, 220, "sleep", .14, "mouseup", 1)
        time.sleep(.3)
        screenshot(out, "files-drag")
        send(link, {"Navigate":"left"})
        send(link, {"Navigate":"right"})
        send(link, {"Ping":3})
        assert read(link)["command"] == {"Pong":3}, "drag activated a file"
        key("Return")
        request=read(link)["command"]["Browse"]
        assert request["path"]=="/first/4", request
        browse_reply(link, request, path="", error="无法浏览该位置")
        browse_applied(link)
        key("Escape")
        restored=read(link)["command"]["Browse"]
        assert restored["path"]=="/first" and restored["focus"]["path"]=="/first/4", restored
        # An error from the old page must leave the restored focus actionable.
        browse_reply(link, restored, entries[:8], start=96, total=104, focus=100)
        browse_reply(link, request, path="", error="迟到的结果")
        browse_applied(link)
        key("Return")
        request=read(link)["command"]["Browse"]
        assert request["path"]=="/first/4", request
        exe=dict(entry, path="/first/4/Test.EXE", name="Test.EXE", directory=False)
        browse_reply(link, request, [exe])
        browse_applied(link)
        key("Return", "Return", "Escape")
        send(link, {"Ping":4})
        assert read(link)["command"] == {"Pong":4}, "cancelled scope selection sent an import"
        key("Return", "Return", "Return")
        selected=read(link)["command"]
        assert selected == local_selection(request, "Source", 0, scope=0), selected
        key("Return", "Down", "Return")
        request=read(link)["command"]["Browse"]
        assert request["file"]=="Test.EXE" and request["path"]=="/first/4", request
        browse_reply(link, request, [dict(exe, path="Test.EXE", size=4096)], parent="/first/4")
        browse_applied(link)
        browse_reply(link, request, error="stale under properties")
        send(link, {"Network": "DiscoveryReset"})
        browse_applied(link)
        key("Escape")
        send(link, {"Ping":5})
        assert read(link)["command"]=={"Pong":5}, "closing file properties changed the browser"
        # A root change invalidates synthetic locations in background tabs.
        # It must not restart a regular directory, touch NAS or accept stale replies.
        send(link, "LocationsChanged")
        send(link, {"Ping":6})
        assert read(link)["command"] == {"Pong":6}
        for generation in [7, 8]:
            send(link, {"Navigate":"rb"})
            pending = read(link)["command"]["Browse"]
            assert pending["path"] == ""
            send(link, "LocationsChanged")
            latest = read(link)["command"]["Browse"]
            assert latest["browser"] == pending["browser"] and latest["serial"] > pending["serial"]
            browse_reply(link, latest, [dict(entry, name="游戏", path=f"/new/{generation}")])
            browse_reply(link, pending, [dict(entry, name="游戏", path="/stale")])
            send(link, {"Ping":generation})
            assert read(link)["command"] == {"Pong":generation}
            send(link, {"Navigate":"a"})
            request = read(link)["command"]["Browse"]
            assert request["path"] == f"/new/{generation}", request
            browse_reply(link, request)
        cancel = file_request(link, 1, "Root", "/tmp")
        send(link, {"Navigate": "close"})
        finish_file_request(link, 1, cancel, pending=True)
        print("File tabs, location refresh, pending picker cancellation, and EXE scope passed")
    with client(app, "files", tmp) as (link, _):
        ordinary = []
        for index in range(9):
            if index:
                send(link, {"Navigate": "new"})
            listing = read(link)["command"]["Browse"]
            ordinary.append(listing["browser"])
            browse_reply(link, listing)
        assert len(set(ordinary)) == 9
        browse_applied(link)
        first = file_request(link, 1, "Root", "/tmp")
        second = file_request(link, 2, {"LocalDirectory": 53}, "/tmp")
        assert first["browser"] != second["browser"]
        send(link, {"FileRequest": dict(request=3, purpose={"Pick": "Root"}, path="/tmp")})
        assert read(link)["command"] == {"FileTab": {"Busy": dict(request=3)}}
        send(link, {"RetireFileRequest": 3})
        assert read(link)["command"] == {"FileTab": {"Closed": dict(request=3, empty=False)}}
        for generation, active in ((2, False), (3, True)):
            send(link, {"Activation": dict(generation=generation, active=active, visible=active, task="files")})
        browse_applied(link)
        send(link, {"Navigate": "close"})
        finish_file_request(link, 2, second, pending=True)
        assert read(link)["command"] == {"FileTab": {"Current": dict(browser=first["browser"])}}
        send(link, {"Navigate": "lb"})
        assert read(link)["command"] == {"FileTab": {"Current": dict(browser=ordinary[-1])}}
        send(link, {"Navigate": "rb"})
        assert read(link)["command"] == {"FileTab": {"Current": dict(browser=first["browser"])}}
        send(link, {"Navigate": "close"})
        finish_file_request(link, 1, first, pending=True)
        for browser in reversed(ordinary):
            send(link, {"Navigate": "close"})
            network_closed(link, browser)
        assert read(link)["command"] == "Exit"
        print("Nine ordinary tabs and two temporary tabs survived reverse completion and reactivation")
    with client(app, "files", tmp) as (link, win):
        link.settimeout(3)
        request=read(link)["command"]["Browse"]
        browse_reply(link, request, [])
        browse_applied(link)
        key("Escape")
        screenshot(out, "files-back-confirm")
        browse_applied(link)
        key("Escape")
        browse_applied(link)
        send(link, {"Navigate":"b"})
        send(link, {"Navigate":"y"})
        assert read(link)["command"] == {"Open":"Library"}
        key("ctrl+t")
        pending=read(link)["command"]["Browse"]
        send(link, {"Navigate":"close"})
        network_closed(link, pending["browser"])
        assert read(link)["command"]=={"CancelBrowse":dict(browser=pending["browser"],serial=pending["serial"])}
        key("ctrl+w")
        network_closed(link, request["browser"])
        assert read(link)["command"]=="Exit"

def exercise_file_actions(app, tmp):
    with client(app, "files", tmp) as (link, _):
        link.settimeout(4)
        request = read(link)["command"]["Browse"]
        browse_reply(link, request)
        browse_applied(link)
        send(link, {"OpenPath": "/fixture"})
        request = read(link)["command"]["Browse"]
        entry = dict(path="note.txt", name="note.txt", directory=False, size=25,
                     detail="", icon="")
        browse_reply(link, request, [entry])
        browse_applied(link)
        send(link, {"FileAction": "Available"})
        registration = read(link)["command"]["FileAction"]
        request = read(link)["command"]["Browse"]
        assert registration == {"Browser": request["browser"]}, registration
        browse_reply(link, request, [entry])
        browse_applied(link)
        grant = dict(browser=request["browser"], serial=request["serial"], token=231,
                     rows=[True])
        send(link, {"FileAction": {"Permit": grant}})
        browse_applied(link)
        send(link, {"Navigate": "y"})
        send(link, {"Navigate": "a"})
        action = read(link)["command"]["FileAction"]
        assert action == {"Start": {"permit": 231, "row": 0, "kind": "Rename"}}, action

        page = quick_page(42, 60, 40, 0, "organize-confirm", "")["Page"]
        confirm = dict(page["fields"][2], key="organize-confirm", label="确认重命名",
                       value="", icon="", control="Action",
                       footer=dict(nav="y", emphasis="Primary"))
        page = dict(page, id="organize", title="重命名", style="Confirm",
                    fields=[confirm], cursor="", note="note.txt → renamed.txt")
        send(link, {"FileAction": {"Page": page}})
        browse_applied(link)
        send(link, {"Navigate": "y"})
        action = read(link)["command"]["FileAction"]
        assert action == {"Field": {"revision": 42, "key": "organize-confirm", "value": ""}}, action

        send(link, {"FileAction": {"Page": None}})
        browse_applied(link)
        send(link, {"Navigate": "rb"})
        changed = read(link)["command"]["FileAction"]
        refreshed = read(link)["command"]["Browse"]
        assert changed == {"Browser": refreshed["browser"]}, changed
        browse_reply(link, refreshed)
        send(link, {"FileAction": {"Permit": grant}})
        browse_applied(link)
        send(link, {"Navigate": "y"})
        browse_applied(link)
        print("File actions delivered-row grant, dialog confirmation, and tab invalidation passed")


def open_private_editor(link, delayed=False):
    token = read(link)["command"]["PrivateSurface"]["Begin"]
    assert token > 0
    if delayed:
        # A stale receipt, typing, F2 and Enter must not open, reveal, or submit.
        send(link, {"PreviewShielded": token+1})
        xd("type", "discarded")
        key("F2", "Return")
        browse_applied(link)
    send(link, {"PreviewShielded": token})
    browse_applied(link)
    return token


def close_private_editor(link, token):
    key("Return")
    assert read(link)["command"] == {"PrivateSurface": {"End": token}}


def exercise_network(app, out, tmp):
    ep=dict(host="fixture",port=445,base=[],user="",remember_session=False,
            protocol={"Smb":{"share":"games","domain":""}})
    server=dict(ep,protocol={"Smb":{"share":"","domain":""}})
    shares=[dict(name=name,directory=True) for name in ("Archive","Library")]
    info=dict(key="c1",revision=1,label="局域网游戏",pinned=True,save_password=False,endpoint=ep)
    catalog={"Network":{"Catalog":[dict(info=info,connected=False,busy=False)]}}
    def nav(*directions):
        for direction in directions:
            send(link,{"Navigate":direction})
            time.sleep(.13)
    def root(items, cancelling=None):
        request = read(link)["command"]["Browse"]
        assert request["browser"] > 0 and request["path"] == ""
        if cancelling is not None:
            assert command() == {"Cancel": cancelling["serial"]}
        send(link, items)
        browse_reply(link, request)
        browse_applied(link)
        return request["browser"]
    def command():
        return read(link)["command"]["Network"]
    def answer(q,items,omitted=0):
        send(link,{"Network":{"Result":dict(serial=q["serial"], omitted=omitted, result={"Ok":items})}})
        browse_applied(link)
    folder=dict(name="Game",directory=True)
    exe=dict(name="Start.exe",directory=False)
    # Unpinning a connection should return focus to Network Storage, even
    # when a second pin or the file sharing action now occupies its row.
    with client(app, "files", tmp) as (link, _):
        second = dict(info, key="c2", label="第二个连接")
        def pins(*rows):
            return {"Network": {"Catalog": [dict(info=row, connected=False, busy=False)
                                             for row in rows]}}
        root(pins(info, second))
        for remaining in ([second], []):
            nav("down")
            send(link, pins(*remaining))
            browse_applied(link)
            nav("a")
            browse_applied(link)
            nav("b")
            browse_applied(link)
    # A Result carries only a serial. Deliver both replies in reverse order
    # while the ordinary tab / original wizard is in the background.
    for role in ("files", "import"):
        files = role == "files"
        task = "files" if files else "import:original"
        with client(app.with_name("wdeck-" + role), role, tmp, task=task) as (link, _):
            if not files:
                send(link, {"Pick": dict(purpose="Source", path="")})
            first = root(catalog)
            nav("down", "a")
            old = network_operation(link, "Query", first)
            if files:
                request = file_request(link, 1, "Source", "")
                second = request["browser"]
                send(link, catalog)
                browse_reply(link, request)
                browse_applied(link)
            else:
                activate_client(link, "import:second", 2)
                send(link, {"Pick": dict(purpose="Source", path="")})
                second = root(catalog)
            nav("down", "a")
            fresh = network_operation(link, "Query", second)
            assert first != second and old["serial"] < fresh["serial"]
            for query, name in ((fresh, "Second"), (old, "Original"), (fresh, "Duplicate")):
                result = dict(serial=query["serial"], result={"Ok": [dict(folder, name=name)]})
                send(link, {"Network": {"Result": result}})
            browse_applied(link)
            nav("a")
            assert network_operation(link, "Query", second)["query"]["List"]["parts"] == ["Second"]
            if files:
                nav("lb")
                assert read(link)["command"] == {"FileTab": {"Current": dict(browser=first)}}
            else:
                page = quick_page(7, 42, 40, 0, task, "")["Page"]
                activate_client(link, task, 3, page=dict(page, style="List"))
            nav("a")
            assert network_operation(link, "Query", first)["query"]["List"]["parts"] == ["Original"]
    with client(app, "files", tmp) as (link, win):
        original = root(catalog)
        nav("down", "a")
        q = network_operation(link, "Query", original)
        answer(q, [folder])
        time.sleep(.2)
        with browser_press(link, win, 340, 202):
            send(link, {"Network": {"Catalog": []}})
            assert command() == {"Release": dict(browser=original, snapshot=q["serial"])}
            answer(q, [folder])  # A late duplicate cannot restore the revoked snapshot.
        browse_applied(link)
        nav("a", "a")
        assert network_operation(link, "Query", original)["query"] == "Discover"
    with client(app,"files",tmp) as (link,win):
        link.settimeout(3)
        original = root({"Network":{"Catalog":[]}})
        nav("a","a")
        screenshot(out,"network-new")
        q = network_operation(link, "Query", original)
        assert q["query"]=="Discover" and q["password"] is None
        host=dict(host="192.0.2.10",port=1445,name="Atlas",details="Linux · DiskStation",protocol="Smb")
        other=dict(host,host="192.0.2.11",port=445,name="Studio",details="Mac mini")
        send(link,{"Network":{"Discovered":dict(serial=q["serial"],result={"Ok":[host,other]})}})
        browse_applied(link)
        screenshot(out,"network-discovery")
        # Even after Discover completed, the unnumbered reset retires these hosts.
        send(link, {"Network": "DiscoveryReset"})
        browse_applied(link)
        nav("x")
        old = q
        q = network_operation(link, "Query", original)
        assert q["query"] == "Discover" and q["serial"] != old["serial"]
        send(link, {"Network": {"Discovered": dict(serial=q["serial"], result={"Ok": [host, other]})}})
        browse_applied(link)
        for retry in (lambda: nav("x"), lambda: key("space")):
            retry()
            assert command()=={"EndDiscovery":q["serial"]}
            old=q
            q = network_operation(link, "Query", original)
            assert q["query"]=="Discover" and q["serial"]!=old["serial"]
            nav("x")  # Coalesce repeats while discovery is pending.
            send(link,{"Network":{"Discovered":dict(serial=old["serial"],result={"Ok":[]})}})
            send(link,{"Network":{"Discovered":dict(serial=q["serial"],result={"Ok":[host,other]})}})
            browse_applied(link)
        nav("lt","down","a")
        assert command()=={"EndDiscovery":q["serial"]}
        send(link,{"Ping":811})
        assert read(link)["command"]=={"Pong":811},"discovery connected without confirmation"
        screenshot(out,"network-prefill")
        nav("down","a","down","a","down","a")
        xd("type","fixture-user")
        key("Return")
        nav("right","a")
        token=open_private_editor(link)
        xd("type","fixture-only")
        # Even a closed password editor must not expose a network account.
        public = dict(window=win, frame=dict(client=7, generation=1, content=0, privacy=token))
        send(link, {"PresentPublicFrame": public})
        browse_applied(link)
        close_private_editor(link, token)
        send(link, {"PresentPublicFrame": public})
        browse_applied(link)
        screenshot(out,"network-account")
        nav("x")
        listing = network_operation(link, "Query", original)
        endpoint=listing["query"]["Probe"]["endpoint"]
        assert endpoint==dict(server,host=host["host"],port=1445,user="fixture-user")
        assert listing["password"]=="fixture-only"
        answer(listing,shares)
        nav("y")
        create = network_operation(link, "Save", original)
        assert create["info"]["label"]=="Atlas" and create["info"]["endpoint"]==endpoint
        assert create["login"]==dict(password="fixture-only") and create["info"]["save_password"]
        assert "fixture-only" not in json.dumps(create["info"])
        send(link,{"Network":{"Saved":dict(serial=create["serial"],result={"Err":"Vault"})}})
        browse_applied(link)
        nav("lt","down","right","a","y")
        retry = network_operation(link, "Save", original)
        assert retry["login"]==dict(password="fixture-only") and not retry["info"]["save_password"]
        send(link,{"Network":{"Saved":dict(serial=retry["serial"],result={"Err":"Denied"})}})
        browse_applied(link)
        nav("b","b")
        again = network_operation(link, "Query", original)
        assert again["query"]=="Discover"
        assert command()=={"Cancel":again["serial"]}
        assert command()=={"EndDiscovery":again["serial"]}
        send(link,catalog)
        browse_applied(link)
        nav("lt")
        screenshot(out,"network-connections")
        nav("y","down","down","down","down","a")
        screenshot(out,"network-editor")
        nav("x")
        probe = network_operation(link, "Query", original)
        assert probe["query"]=={"Probe":dict(endpoint=ep, configuration=dict(key="c1", revision=1, parts=[]))},probe
        answer(probe,[folder])
        nav("y","y")
        save = network_operation(link, "Save", original)
        assert save["info"] == info
        send(link,{"Ping":817})
        assert read(link)["command"]=={"Pong":817},"duplicate save"
        nav("new")
        temporary = root(catalog, cancelling=save)
        assert temporary != original
        nav("down","a")
        other = network_operation(link, "Query", temporary)
        send(link,{"Network":{"Saved":dict(serial=save["serial"],result={"Ok":"c1"})}})
        answer(other,[folder])
        nav("a")
        continued = network_operation(link, "Query", temporary)
        assert continued["query"]["List"]["parts"] == ["Game"]
        nav("close")
        assert command() == {"Release": dict(browser=temporary, snapshot=continued["serial"])}
        assert command() == {"Cancel": continued["serial"]}
        network_closed(link, temporary)
        nav("a")
        first = network_operation(link, "Query", original)
        assert first["query"]["List"]["parts"]==[]
        nav("x")
        sibling = root(catalog)
        assert sibling not in (original, temporary)
        nav("down","a")
        second = network_operation(link, "Query", sibling)
        assert first["serial"]!=second["serial"]
        answer(second,[folder])
        screenshot(out,"network-folder")
        answer(first,[dict(name="Other",directory=True)])
        nav("a")
        child = network_operation(link, "Query", sibling)
        assert child["query"]["List"]["parts"] == ["Game"]
        answer(child, [exe])
        nav("y", "a", "a")
        selected = network_operation(link, "Select", sibling)
        assert selected["serial"] > selected["snapshot"] == child["serial"]
        assert selected["source"] == dict(location=dict(key="c1", revision=1, parts=["Game", "Start.exe"]), directory=False)
        send(link, {"Network": {"Selected": dict(browser=sibling, serial=selected["serial"], result={"Ok": None})}})
        browse_applied(link)
        nav("lb","a")
        child = network_operation(link, "Query", original)
        assert child["query"]["List"]["parts"]==["Other"]
        nav("b")
        assert command()=={"Cancel":child["serial"]}
        answer(child,[exe])
        screenshot(out,"network-list")
        # A Files request and its network call use independent ID spaces.
        delegated = open_delegated_tab(link, 11, {"Network": 81})
        assert delegated not in (original, sibling)
        send(link, catalog)
        for wrong in [dict(request=11, browser=delegated), dict(request=81, browser=original)]:
            send(link, {"Network": {"Add": wrong}})
            browse_applied(link)  # Neither a file ticket nor an ordinary tab is a provider.
        binding = dict(request=81, browser=delegated)
        send(link, {"Network": {"Add": binding}})
        first = network_operation(link, "Query", delegated)
        assert first["query"] == "Discover" and first["password"] is None
        send(link, {"Network": {"Add": binding}})
        nav("x", "b")
        assert command() == {"Cancel": first["serial"]}
        assert command() == {"EndDiscovery": first["serial"]}
        assert command() == {"CancelAdd": binding}
        retire_network_tab(link, 11, delegated)

        replacement = open_delegated_tab(link, 12, {"Network": 82})
        assert replacement not in (original, sibling, delegated)
        send(link, catalog)
        send(link, {"Network": {"Add": binding}})
        send(link, {"Network": {"Add": dict(binding, browser=replacement)}})
        browse_applied(link)
        send(link, {"Network": {"Add": dict(request=82, browser=replacement)}})
        second = network_operation(link, "Query", replacement)
        assert second["query"] == "Discover" and second["password"] is None
        assert second["serial"] > first["serial"]
        nav("a", "right", "a")
        assert command() == {"Cancel": second["serial"]}
        assert command() == {"EndDiscovery": second["serial"]}
        xd("type", "fixture/games")
        key("Return")
        nav("y")
        save = network_operation(link, "Save", replacement, request=82)
        created = save["info"]
        assert created["endpoint"] == server and created["label"] == "fixture" and not created["key"], created
        added = dict(info=dict(created, key="c2", revision=1), connected=False, busy=False)
        updated = {"Network": {"Catalog": [*catalog["Network"]["Catalog"], added]}}
        send(link, updated)
        send(link, {"Network": {"Saved": dict(serial=save["serial"], result={"Ok": "c2"})}})
        retire_network_tab(link, 12, replacement)
        # The misaddressed Add must not have replaced the ordinary tab in the background.
        nav("a")
        restored = network_operation(link, "Query", original)
        assert restored["query"] == {"List": dict(key="c1", revision=1, parts=[])}
        answer(restored, [folder])
        nav("b")
        assert command() == {"Release": dict(browser=original, snapshot=restored["serial"])}
        browse_applied(link)
    with client(app,"files",tmp) as (link,win):
        link.settimeout(3)
        login=dict(info=dict(info,save_password=True,endpoint=dict(ep,user="fixture-user")),connected=False,busy=False)
        original = root({"Network":{"Catalog":[login]}})
        nav("down","a")
        q = network_operation(link, "Query", original)
        send(link,{"Network":{"Result":dict(serial=q["serial"],result={"Err":"Password"})}})
        token=open_private_editor(link)
        screenshot(out,"network-login")
        xd("type","testonly")
        close_private_editor(link, token)
        q = network_operation(link, "Query", original)
        assert q["query"]["Authenticate"]["remember"] and q["password"]=="testonly"
        send(link,{"Network":{"Result":dict(serial=q["serial"],result={"Err":"Denied"})}})
        browse_applied(link)
        screenshot(out,"network-denied")
        nav("lt","down","down","a")
        token=open_private_editor(link)
        xd("type","replaced")
        close_private_editor(link, token)
        q = network_operation(link, "Query", original)
        assert q["query"]["Authenticate"]["remember"] and q["password"]=="replaced"
        send(link,{"Network":{"Result":dict(serial=q["serial"],result={"Err":"Vault"})}})
        browse_applied(link)
        nav("lt","a")
        token=open_private_editor(link)
        xd("type","session")
        close_private_editor(link, token)
        q = network_operation(link, "Query", original)
        assert not q["query"]["Authenticate"]["remember"] and q["password"]=="session"
        answer(q,[folder],omitted=1)
        nav("a")
        child = network_operation(link, "Query", original)
        assert child["query"]["List"]["parts"]==["Game"]
        answer(child,[],omitted=2)
        nav("a")
        retry = network_operation(link, "Query", original)
        assert retry["query"]==child["query"]
        answer(retry,[exe])
    with client(app,"files",tmp) as (link,win):
        link.settimeout(3)
        login["info"]["save_password"]=False
        original = root({"Network":{"Catalog":[login]}})
        nav("down","y","down","a")
        token=open_private_editor(link, delayed=True)
        xd("type","temporary")
        key("F2","F2","F2")
        close_private_editor(link, token)
        q = network_operation(link, "Query", original)
        assert not q["query"]["Authenticate"]["remember"] and q["password"]=="temporary"
        # Replacing this connection retires a pending login, even though its
        # serial still matches. Its directory must not replace the catalog.
        changed = dict(login, info=dict(login["info"], revision=2))
        send(link, {"Network": {"Catalog": [changed]}})
        answer(q, [folder])
        nav("a")
        retry = network_operation(link, "Query", original)
        assert retry["query"] == {"List": dict(key="c1", revision=2, parts=[])}
    with client(app.with_name("wdeck-import"),"import",tmp) as (link,_):
        link.settimeout(3)
        send(link,{"Pick":dict(purpose="Source",path="")})
        picker = root(catalog)
        nav("a", "down", "a")
        cancelled = network_operation(link, "Add", picker)
        old = dict(request=81, browser=picker, serial=cancelled["serial"], result={"Err": "Cancelled"})
        send(link, {"Network": {"AddFinished": old}})
        assert command() == {"AckAdd": dict(request=81, browser=picker)}
        nav("a")
        add = network_operation(link, "Add", picker)
        assert add["serial"] > cancelled["serial"]
        receipt = dict(request=82, browser=picker, serial=add["serial"], result={"Ok": "c2"})
        # Wrong browser must not acknowledge. A late receipt for a previous call is
        # acknowledged for cleanup, but cannot consume the current picker request.
        send(link, {"Network": {"AddFinished": dict(receipt, browser=picker + 1)}})
        browse_applied(link)
        send(link, {"Network": {"AddFinished": old}})
        assert command() == {"AckAdd": dict(request=81, browser=picker)}
        nav("a")
        assert network_operation(link, "Add", picker) == add

        send(link, {"Activation": dict(generation=2, active=False, visible=False, task="import")})
        send(link, updated)
        send(link, {"Network": {"AddFinished": receipt}})
        assert command() == {"AckAdd": dict(request=82, browser=picker)}
        nav("a")
        browse_applied(link)  # A background return neither takes focus nor starts a listing.
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task="import")})
        nav("a")
        first = network_operation(link, "Query", picker)
        location = dict(key="c2", revision=1, parts=[])
        assert first["query"] == {"List": location}
        answer(first, shares)
        screenshot(out, "network-shares")
        nav("y")  # Y cannot import the entire share.
        browse_applied(link)
        nav("down", "a")
        child = network_operation(link, "Query", picker)
        assert child["query"] == {"List": dict(location, parts=["Library"])}
        answer(child, [folder])
        nav("b")
        parent = network_operation(link, "Query", picker)
        assert parent["query"] == first["query"]
        answer(parent, shares)
        nav("a")
        restored = network_operation(link, "Query", picker)
        assert restored["query"] == child["query"] and restored["serial"] > child["serial"]
        answer(restored, [folder])
        nav("y")
        selection = network_operation(link, "Select", picker)
        assert selection["serial"] > selection["snapshot"] == restored["serial"]
        assert selection["source"] == dict(location=dict(location, parts=["Library", "Game"]), directory=True)
        # A stale success must not dismiss this picker or allow a second submission.
        accepted = dict(browser=picker, serial=selection["serial"], result={"Ok": None})
        for wrong in (dict(accepted, browser=picker + 1), dict(accepted, serial=child["serial"])):
            send(link, {"Network": {"Selected": wrong}})
            nav("y")
            browse_applied(link)
        send(link, {"Network": {"Selected": dict(accepted, result={"Err": "Changed"})}})
        nav("y")
        retry = network_operation(link, "Select", picker)
        assert retry["serial"] > selection["serial"] and retry == dict(selection, serial=retry["serial"])
        send(link, {"Network": {"Selected": accepted}})
        browse_applied(link)
        send(link, {"Network": {"Selected": dict(accepted, serial=retry["serial"])}})
        assert command() == {"Release": dict(browser=picker, snapshot=restored["serial"])}
        network_closed(link, picker)
        browse_applied(link)
    print("Network editor, manual test, tabs, late replies, EXE scope and remote picker passed")


def exercise_network_protocols(app, out, tmp):
    def nav(*directions):
        for direction in directions:
            send(link, {"Navigate": direction})
            time.sleep(0.13)

    def command():
        return read(link)["command"]["Network"]

    def editor(position):
        request = read(link)["command"]["Browse"]
        send(link, {"Network": {"Catalog": []}})
        browse_reply(link, request)
        browse_applied(link)
        nav("a", "a")
        browser = request["browser"]
        assert browser > 0
        discovery = network_operation(link, "Query", browser)
        assert discovery["query"] == "Discover" and discovery["password"] is None
        nav(*(["down"] * position), "a")
        assert command() == {"Cancel": discovery["serial"]}
        assert command() == {"EndDiscovery": discovery["serial"]}
        return browser

    def apply_reply(query):
        send(link, {"Network": {"Result": dict(serial=query["serial"], result={"Ok": []})}})
        browse_applied(link)

    with client(app, "files", tmp) as (link, _):
        link.settimeout(3)
        browser = editor(1)
        nav("right", "a")
        xd("type", "https://fixture:4443/Inbox")
        key("Return")
        nav("x")
        query = network_operation(link, "Query", browser)
        assert query["query"] == {"Probe": {"endpoint": dict(
            host="fixture", port=4443, base=["Inbox"], user="",
            remember_session=False, protocol="WebDav",
        )}}
        apply_reply(query)
        screenshot(out, "network-webdav")

    with client(app, "files", tmp) as (link, _):
        link.settimeout(3)
        browser = editor(2)
        nav("right", "a")
        xd("type", "ftp://fixture:2121/Inbox")
        key("Return")
        nav("x")
        query = network_operation(link, "Query", browser)
        endpoint = query["query"]["Probe"]["endpoint"]
        assert endpoint["protocol"] == "Ftps"
        apply_reply(query)

        nav("lt", "down", "down", "a", "down", "a")
        nav("x")
        screenshot(out, "network-ftp-confirm")
        nav("b")
        send(link, {"Ping": 784})
        assert read(link)["command"] == {"Pong": 784}
        nav("x", "y")
        approved = network_operation(link, "Query", browser)
        scope = dict(host="fixture", port=2121, root=["Inbox"], user="")
        assert approved["query"]["Probe"]["endpoint"] == dict(
            endpoint, protocol={"Ftp": {"confirmed": scope}}
        )
        apply_reply(approved)

        # A successful test's temporary approval is revoked on focus loss.
        send(link, {"Activation": dict(generation=2, active=False, visible=False, task="files")})
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task="files")})
        nav("y")
        send(link, {"Ping": 785})
        assert read(link)["command"] == {"Pong": 785}
        # An unapplied confirmation must also expire when focus changes.
        send(link, {"Activation": dict(generation=4, active=False, visible=False, task="files")})
        send(link, {"Activation": dict(generation=5, active=True, visible=True, task="files")})
        nav("y")
        send(link, {"Ping": 786})
        assert read(link)["command"] == {"Pong": 786}
        nav("y")
        send(link, {"Ping": 787})
        assert read(link)["command"] == {"Pong": 787}, "the opening Y must not also confirm"
        time.sleep(0.5)
        nav("y")
        saved = network_operation(link, "Save", browser)
        assert not saved["info"]["save_password"]
        assert saved["info"]["endpoint"]["protocol"] == {"Ftp": {"confirmed": scope}}
    print("Network protocols, HTTPS and explicit FTPS default, scoped FTP cancel and save passed")

def exercise_import_icons(app, out, tmp):
    """Exercise the real full remote wizard. Local dialogs must consume their own B/A."""
    task = "import:icons"

    def wizard(revision, feedback=None, editing=False):
        tab = 1 if editing else 2
        cursor = "name" if editing else "exe-limit"
        page = quick_page(revision, 42, 40, 0, f"editor/fixture/{tab}", cursor)["Page"]
        field = dict(page["fields"][2], key=cursor, label="查看 EXE 图标读取限制",
                     value="", icon="", control="Action")
        if editing:
            field.update(label="游戏名称", control={"Text": dict(limit=100, secret=False)},
                         keep_edit=True, candidate_text=True)
        page.update(style="Wizard", title="编辑资料", tabs=True, metadata_editor=True,
                    steps=["资料来源", "基本资料", "图片素材", "预览"], step=tab,
                    fields=[field], exe_feedback=feedback)
        return page

    def limit(automatic, request=0):
        return {"Limit": dict(id=1 if automatic else 2, automatic=automatic, request=request,
                              title="暂时无法提取 EXE 图标" if automatic else "部分 EXE 图标无法读取",
                              message="Game.exe 的文件大小为 32 MiB，网络预读上限为 16 MiB。"
                              if automatic else "Game.exe 的单帧大小为 3 MiB，上限为 2 MiB。")}

    with client(app, "import", tmp, task=task, page=wizard(1)) as (link, _):
        def check(serial):
            send(link, {"Ping": serial})
            assert read(link)["command"] == {"Pong": serial}, "local feedback leaked input"

        def frame(name):
            time.sleep(.25)
            return screenshot(out, "import-icons-" + name)

        def toast_area(image):
            return image.crop(header_coordinates(image, (620, 426, 930, 468)))

        send(link, {"Theme": dict(reduced=True)})
        base = frame("gallery")
        send(link, {"Page": wizard(2, limit(True))})
        automatic = frame("automatic")
        assert ImageChops.difference(automatic, base).getbbox(), "missing automatic limit"
        send(link, {"Navigate": "b"})
        check(12)
        send(link, {"Page": wizard(3, limit(True))})
        send(link, {"Navigate": "a"})
        expect_page_field(link, 3, "exe-limit")
        send(link, {"Page": wizard(4, limit(False))})
        send(link, {"Navigate": "a"})
        expect_page_field(link, 4, "exe-limit")
        send(link, {"Page": wizard(5, limit(False, 5))})
        manual = frame("manual")
        assert ImageChops.difference(manual, automatic).getbbox(), "manual limit text unchanged"
        key("Return")
        check(15)
        send(link, {"Navigate": "a"})
        expect_page_field(link, 5, "exe-limit")

        # A hidden task is not eligible for a toast on its next activation.
        send(link, {"Page": wizard(6, editing=True)})
        quiet = toast_area(frame("quiet"))
        activate_client(link, task, 2, active=False, visible=False)
        send(link, {"Page": wizard(7, {"Available": 7}, editing=True)})
        check(17)
        activate_client(link, task, 3, page=wizard(7, {"Available": 7}, editing=True))
        assert toast_area(frame("resumed")).tobytes() == quiet.tobytes(), "stale toast replayed"

        send(link, {"Navigate": "a"})
        check(20)
        xd("type", "keep")
        send(link, {"Page": wizard(8, {"Available": 8}, editing=True)})
        check(18)
        before = toast_area(frame("typing"))
        send(link, {"Navigate": "y"})
        expect_page_field(link, 8, "name", "keep")
        shown = toast_area(frame("available"))
        assert shown.tobytes() != quiet.tobytes(), "missing deferred EXE toast"
        assert shown.tobytes() != before.tobytes(), "toast interrupted editing"
        time.sleep(3.5)
        send(link, {"Page": wizard(9, {"Available": 8}, editing=True)})
        assert toast_area(frame("expired")).tobytes() == quiet.tobytes(), "toast replayed"

        # A local menu remains the input owner across a late update. Closing
        # it may show the new limit, which consumes the second B itself.
        dropdown = wizard(10)
        dropdown["fields"][0].update(control={"Choice": dict(items=["A", "B"], index=0)},
                                      keep_edit=True)
        send(link, {"Page": dropdown})
        send(link, {"Navigate": "a"})
        later = limit(True)
        later["Limit"]["id"] = 3
        send(link, {"Page": dict(dropdown, revision=11, exe_feedback=later)})
        send(link, {"Navigate": "b"})
        check(21)
        title = header_coordinates(automatic, (280, 190, 600, 256))
        assert frame("after-dropdown").crop(title).tobytes() == (
            automatic.crop(title).tobytes()
        ), "the held limit did not appear after dismissing the menu"
        send(link, {"Navigate": "b"})
        check(22)
        send(link, {"Page": wizard(12, limit(False, 12))})
        send(link, {"Page": wizard(13)})
        send(link, {"Navigate": "a"})
        expect_page_field(link, 13, "exe-limit")
        print("Import wizard EXE dialogs, receipt deduplication, focus and deferred toast passed")


def exercise_import(app, out, tmp, brand):
    exercise_import_icons(app, out, tmp)
    with client(app, "import", tmp) as (link, win):
        assert xd("getwindowname", win).strip()=="wDeck · 导入游戏"
        page=quick_page(1, 42, 40, 0, "import:fixture", "")["Page"]
        page.update(title="导入资料", style="List")
        send(link, {"Page":page})
        send(link, {"Ping":1})
        assert read(link)["command"]=={"Pong":1}
        frame=screenshot(out, "import-header")
        assert_brand(frame, brand, False)
        left=frame.crop(header_coordinates(frame, (13, 13, 325, 48)))
        assert all(lo==hi for lo,hi in left.getextrema()), "import header still shows a caption"
        status=frame.crop(header_coordinates(frame, (825, 12, 944, 48)))
        assert any(lo!=hi for lo,hi in status.getextrema()), "missing import system status"
        header = dict(task="fixture", step=1, phase="复制中", done=1, total=4, details=True)
        with_header = dict(page, revision=2)
        with_header["import"] = header
        send(link, {"Page":with_header})
        send(link, {"Ping":120})
        assert read(link)["command"] == {"Pong":120}
        start = screenshot(out, "import-before-picker")
        parent="/fixture/one/two/three/four/five"
        entry=dict(path="Test.EXE", name="Test.EXE", directory=False, size=None, detail="", icon="")
        send(link, {"Pick":dict(purpose="Source", path=parent)})
        request=read(link)["command"]["Browse"]
        assert request["path"]==parent
        browse_reply(link, request, [entry], parent=parent)
        browse_applied(link)
        send(link, {"ImportProgress":dict(header, done=3)})
        send(link, {"Navigate":"lt"})
        key("Return", "Escape")
        send(link, {"Ping":2})
        result=read(link)["command"]
        assert result=={"Pong":2}, ("cancelled picker changed the draft",result)
        key("Return", "Down", "Down", "Down", "Down", "Return")
        selected=read(link)["command"]
        assert selected == local_selection(request, "Source", 0, scope=4), selected
        send(link, {"ImportPickerClosed": dict(task="import")})
        network_closed(link, request["browser"])
        browse_applied(link)
        updated = screenshot(out, "import-after-picker")
        bounds = header_coordinates(start, (13, 13, 195, 52))
        assert start.crop(bounds).tobytes() != updated.crop(bounds).tobytes(), "picker lost progress"
        send(link, {"Pick":dict(purpose="Entry", path=parent)})
        request=read(link)["command"]["Browse"]
        browse_reply(link, request, [entry], parent=parent)
        browse_applied(link)
        key("Return")
        selected=read(link)["command"]
        assert selected == local_selection(request, "Entry", 0), selected
        send(link, {"ImportPickerClosed": dict(task="import")})
        browse_applied(link)
        # A new draft must not resurrect draft A's picker or
        # scope dialog after it was closed through the switcher.
        for gen, task in [(2, "import:old"), (4, "import:new")]:
            if gen == 4:
                # The switcher can swap bases before handing focus to the new draft.
                send(link, {"Activation":dict(generation=3, active=False,visible=True,task=task)})
            send(link, {"Activation":dict(generation=gen, active=True,visible=True,task=task)})
            send(link, {"Page":dict(page, id=task + "/source",revision=gen)})
            if gen==2:
                send(link, {"Pick":dict(purpose="Source",path=parent)})
                request=read(link)["command"]["Browse"]
                assert request["path"] == parent
                browse_reply(link, request, [entry], parent=parent)
                send(link, {"Navigate":"a"})
                send(link, {"Ping":gen})
                assert read(link)["command"] == {"Pong":gen}
            else:
                send(link, {"Navigate":"b"})
                assert read(link)["command"]=="Back", "old picker consumed new draft navigation"
                send(link, {"Pick":dict(purpose="Source",path="")})
                request=read(link)["command"]["Browse"]
                browse_reply(link, request, [])
                browse_applied(link)
                key("Escape")
                network_closed(link, request["browser"])
                assert read(link)["command"]=="DismissPicker"
        print("Import header, EXE scope, isolated draft picker and direct launch entry passed")


def exercise_game_tabs(app, out, tmp):
    task = management_task()
    def tab(revision, index):
        page = quick_page(revision, 40, 40, 0, "game.fixture", "")["Page"]
        row = dict(page["fields"][2], icon="", value="", control="Action")
        page.update(style="List", title="示例游戏", tabs=True,
                    steps=["游戏信息", "运行设置", "安装管理"], step=index, fields=[
            dict(row, key="profile", label="输入布局"), dict(row, key="blur", label="模糊后台预览"),
            dict(row, key="tab-prev", label="上一页", footer=dict(nav="lb", emphasis="Normal", show_hint=False)),
            dict(row, key="tab-next", label="下一页", footer=dict(nav="rb", emphasis="Normal", show_hint=False)),
        ])
        return management_page(page, task, 77, "open" if revision == 1 else "push")

    with client(app, {"app": "game"}, tmp, task=task, page=tab(1, 1)) as (link, _):
        link.settimeout(4)
        send(link, {"Navigate": "lb"})
        expect_page_field(link, 1, "tab-prev")
        send(link, {"Page": tab(2, 0)})
        browse_applied(link)
        key("e")
        expect_page_field(link, 2, "tab-next")
        send(link, {"Page": tab(3, 1)})
        frame = screenshot(out, "game-tabs")
        xd("mousemove", *header_coordinates(frame, (682, 88)), "click", 1)
        expect_page_field(link, 3, "step-2")
        send(link, {"Theme": {"light": True}})
        send(link, {"Page": tab(4, 2)})
        screenshot(out, "game-tabs-install")
        send(link, {"Navigate": "down"})
        activate_client(link, task, 2, active=False, visible=False)
        activate_client(link, task, 3, page=dict(tab(5, 2),
            management_navigation=dict(task=task, entry=77, movement="replay")))
        send(link, {"Navigate": "a"})
        expect_page_field(link, 5, "blur")
        send(link, {"ManagementBack": dict(revision=5)})
        assert read(link)["command"] == {"ManagementReturn": dict(revision=5, target=None)}
    print("Game management kept one root across LB, keyboard and pointer tabs")


def exercise_management_instances(app, tmp):
    """Run the host's editor and frame checks, then switch installations using X11 input."""
    import runpy
    # The host fixture owns the editor wire contract, including token renewal,
    # secret drafts and cancellation between PrepareFrame and CommitFrame.
    suite = runpy.run_path(str(Path(__file__).resolve().parents[1] / "apps/home/tests/management.py"))
    suite["main"](app)

    a, b = management_task(), management_task()
    installations = {task: str(uuid.uuid4()) for task in (a, b)}
    root = (1 << 53) + 17  # Entry is u64, independent of both task and page revision.
    for kind, prefix, action, field, limit in (
        ("game", "settings.", "layout", "args", 2048),
        ("saves", "saves:", "manual-add", "manual-path", 1024),
    ):
        def projection(task, revision, movement="replay", entry=root):
            page = quick_page(revision, 40, 40, 0, prefix + installations[task], action)["Page"]
            row = dict(page["fields"][2], icon="", value="", control="Action")
            page.update(style="List", cursor_request=1, fields=[
                dict(row, key=action, label=action),
                dict(row, key=field, label=field, keep_edit=True,
                     control={"Text": dict(secret=False, limit=limit)}),
            ])
            return management_page(page, task, entry, movement)

        with client(app, {"app": kind}, tmp, task=a, page=projection(a, 1, "open")) as (link, _):
            send(link, {"Navigate": "down"})
            send(link, {"Navigate": "a"})
            browse_applied(link)
            key("x")
            send(link, {"SuspendPage": dict(revision=1)})
            activate_client(link, a, 2, active=False, visible=False)
            send(link, {"Navigate": "a"})
            browse_applied(link)  # no hidden submission
            activate_client(link, b, 3, page=projection(b, 9, "open"))
            send(link, {"Page": projection(a, 99)})  # newer, but from the wrong installation
            send(link, {"Navigate": "a"})
            expect_page_field(link, 9, action, generation=3)
            # B's higher revision cannot invalidate A's parked edit.
            activate_client(link, a, 4, page=projection(a, 2))
            browse_applied(link)
            key("Return")
            expect_page_field(link, 2, field, "x", generation=4)

            send(link, {"Page": projection(a, 3, "push", root + 1)})
            send(link, {"ManagementBack": dict(revision=2)})
            send(link, {"ManagementBack": dict(revision=3)})
            back = read(link)
            assert back["generation"] == 4, back
            assert back["command"] == {"ManagementReturn": dict(revision=3, target=root)}, back
            send(link, {"Page": projection(a, 4, "back")})
            send(link, {"RetireManagement": dict(task=b)})
            send(link, {"Page": projection(b, 100)})
            send(link, {"Navigate": "up"})
            send(link, {"Navigate": "a"})
            expect_page_field(link, 4, action, generation=4)
            send(link, {"RetireManagement": dict(task=a)})
            send(link, {"Page": projection(a, 101)})
            send(link, {"Navigate": "a"})
            browse_applied(link)
        print(kind, "isolated installation drafts, navigation and retirement passed")


def exercise_navigation(app, out, tmp):
    """A change of destination may only replace the icon in the same row slot."""
    with client(app, {"app": "updates"}, tmp) as (link, win):
        geo = dict(line.split("=", 1) for line in xd("getwindowgeometry", "--shell", win).splitlines())
        width, height = int(geo["WIDTH"]), int(geo["HEIGHT"])
        u = min(width / 960, height / 536)
        page = quick_page(1, 40, 50, 0, "updates.components", "entry")["Page"]
        row = dict(page["fields"][2], icon="settings", key="entry", label="网络代理",
                   detail="管理 Steam 客户端与更新代理", value="")
        page.update(title="组件详情", style="List")
        revision = 0

        def project(kind, status="", disabled=False):
            nonlocal revision
            revision += 1
            page.update(revision=revision, fields=[
                dict(row, control=kind, disabled=disabled, value=status),
                dict(row, key="version", label="版本与恢复", detail="", value="正在读取…", control="Link"),
                dict(row, key="more", label="更多", detail="", icon="", control="Menu"),
                dict(row, key="pause", label="暂停全部下载", detail="", icon="", control="Action"),
                dict(row, key="offline", label="下载助手", detail="暂时不可用", value="未连接",
                     control="Jump", disabled=True),
                dict(row, key="status", label="组件状态", detail="", value="已安装",
                     control="Read", disabled=True)])
            send(link, {"Page": page})
            browse_applied(link)
            time.sleep(.16)
            return ImageGrab.grab().convert("RGB")

        def shortcut(style, kind, disabled=False):
            nonlocal revision
            revision += 1
            title = "选择启动入口" if style == "List" else "更改安装目录与目标路径" * 6
            action = dict(row, key="target", label=title, control=kind, disabled=disabled,
                          footer=dict(nav="y", emphasis="Primary", show_hint=True))
            send(link, {"Page": dict(page, id="navigation." + style, revision=revision, style=style,
                                     fields=[dict(row, control="Action"), action])})
            browse_applied(link)
            time.sleep(.2)
            return ImageGrab.grab().convert("RGB")

        for theme in ("dark", "light"):
            xd("mousemove", 1, 1)
            send(link, {"Theme": dict(light=theme == "light", reduced=True, accent=3)})
            project("Action")
            child = project("Link")
            jump = project("Jump")
            region = (width // 2, round(64 * u), width, height - round(58 * u))
            box = ImageChops.difference(child, jump).crop(region).getbbox()
            assert box and 4*u <= box[2]-box[0] <= 19*u and 4*u <= box[3]-box[1] <= 19*u, box
            left, top = region[0] + box[0], region[1] + box[1]
            x, y = left + (box[2]-box[0])//2, top + (box[3]-box[1])//2
            slot = (left - 2, top - 2, left + box[2]-box[0] + 2, top + box[3]-box[1] + 2)
            assert left > width * .8
            long = project("Jump", "网络已连接，正在核验更新服务" * 8)
            assert jump.crop(slot).tobytes() == long.crop(slot).tobytes()
            long.save(out / f"navigation-{theme}.png")
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, "entry")
            key("Return")
            expect_page_field(link, revision, "entry")
            xd("mousemove", "--window", win, x, y, "click", 1)
            expect_page_field(link, revision, "entry")
            xd("mousemove", "--window", win, width//3, y, "click", 1)
            expect_page_field(link, revision, "entry")
            blocked = project("Jump", "不可用", True)
            assert blocked.crop(slot).tobytes() != long.crop(slot).tobytes()
            xd("mousemove", "--window", win, x, y, "click", 1)
            send(link, {"Navigate": "a"})
            browse_applied(link)
            project("Link", "更新中")
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, "entry")
            for style in ("List", "Dialog"):
                xd("mousemove", 1, 1)
                shortcut(style, "Action")
                child = shortcut(style, "Link")
                jump = shortcut(style, "Jump")
                jump.save(out / f"navigation-{style}-{theme}.png")
                # A dialog owns its buttons. A second glyph in the footer would enlarge the diff.
                region = (0, round(height * .2), width, height)
                box = ImageChops.difference(child, jump).crop(region).getbbox()
                assert box and 4*u <= box[2]-box[0] <= 19*u and 4*u <= box[3]-box[1] <= 19*u, (style, box)
                x, y = (box[0] + box[2]) // 2, region[1] + (box[1] + box[3]) // 2
                xd("mousemove", "--window", win, x, y, "click", 1)
                expect_page_field(link, revision, "target")
                send(link, {"Navigate": "y"})
                expect_page_field(link, revision, "target")
                shortcut(style, "Jump", disabled=True)
                xd("mousemove", "--window", win, x, y, "click", 1)
                send(link, {"Navigate": "y"})
                browse_applied(link)
        print("Navigation glyphs, shortcuts, dialog actions, activation and disabled rows passed")

    with client(app, {"app": "downloads"}, tmp) as (link, win):
        def button(key, nav, control):
            return dict(row, key=key, control=control, footer=dict(nav=nav, emphasis="Normal", show_hint=False))

        def download(key, title, label, target):
            return dict(row, key=key, label=title, detail="12 MiB / 30 MiB", value="进行中",
                        icon="download", control={"Download": dict(done=12, total=30, quick=label,
                                                                  quick_navigation=target)})

        page.update(id="downloads", title="下载管理", cursor="a", tabs=True,
                    steps=["下载中", "已完成"], fields=[
                        button("downloads.add", "new", "Link"), button("downloads.more", "select", "Menu"),
                        download("a", "游戏资源包" * 16 + ".zip", "更换链接", "Child"),
                        download("b", "运行环境", "定位", "Jump"),
                        download("c", "视频", "暂停", None)])
        for revision, theme in enumerate(("dark", "light"), 90):
            send(link, {"Theme": dict(light=theme == "light", reduced=True)})
            send(link, {"Page": dict(page, revision=revision)})
            browse_applied(link)
            time.sleep(.22)
            ImageGrab.grab().convert("RGB").save(out / f"download-navigation-{theme}.png")
            for nav, value in (("a", ""), ("y", "menu"), ("x", "quick")):
                send(link, {"Navigate": nav})
                expect_page_field(link, revision, "a", value)
            for offset, value in ((228, ""), (85, "quick")):
                xd("mousemove", "--window", win, width - round(offset*u), round(162*u), "click", 1)
                expect_page_field(link, revision, "a", value)
            send(link, {"Navigate": "up"})
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, "downloads.add")
            send(link, {"Navigate": "right"})
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, "downloads.more")
            send(link, {"Navigate": "down"})
        print("Download primary, secondary and header targets passed")


def exercise_dialog(app, out, tmp):
    with client(app, {"app": "storage"}, tmp) as (link, _):
        link.settimeout(3)
        page=quick_page(36, 60, 40, 0, "test-confirm", "")["Page"]
        page.update(title="替换整个目标目录？", style="Confirm", note="旧目录及全部内容将移至回收站。")
        row=dict(page["fields"][2], icon="", value="", control="Action")
        cancel=dict(row, key="back", label="取消", footer=dict(nav="b", emphasis="Normal"))
        accept=dict(row, key="commit", label="确认替换", footer=dict(nav="y", emphasis="Danger"))
        page["fields"]=[cancel,accept]
        send(link, {"Page":page})
        send(link, {"Navigate":"y"})
        send(link, {"Ping":20})
        assert read(link)["command"]=={"Field":dict(revision=36,key="commit",value="")}, "fresh Y lost on new dialog"
        assert read(link)["command"]=={"Pong":20}
        page.update(revision=38, note="另一项危险操作")
        send(link, {"Page":page})
        send(link, {"Navigate":"y"})
        send(link, {"Ping":120})
        assert read(link)["command"]=={"Pong":120}, "double Y approved the next dialog"
        time.sleep(.5)
        screenshot(out, "confirm-dialog")

        def expect(name):
            expect_page_field(link, page["revision"], name)

        key("Return")
        expect("back")
        key("Right","Return")
        expect("commit")
        key("Escape")
        expect("back")
        key("Menu")
        expect("commit")
        for x,which in [(512,"back"),(777,"commit")]:
            xd("mousemove",x,432,"click",1)
            expect(which)
        old = dict(page)
        page.update(revision=39,fields=[cancel,dict(accept,disabled=True)])
        send(link,{"Page":page})
        send(link,{"Page":old})  # A late enabled revision cannot restore approval.
        time.sleep(.5)
        key("Right","Menu")
        xd("mousemove",777,432,"click",1)
        send(link,{"Ping":21})
        got=read(link)["command"]
        assert got=={"Pong":21},got
        key("Return")
        expect("back")
        page.update(revision=40,fields=[
            dict(row,key=f"row{i}",label=f"目录 {i}",disabled=True,control="Read") for i in range(30)
        ]+[cancel,accept])
        send(link,{"Page":page})
        time.sleep(.5)
        frame=screenshot(out, "dialog-start")
        key(*(["Down"]*12))
        end=screenshot(out,"dialog-scroll")
        assert frame.crop((360,620,918,679)).tobytes()==end.crop((360,620,918,679)).tobytes()
        assert frame.crop((370,140,900,560)).tobytes()!=end.crop((370,140,900,560)).tobytes()
        xd("mousemove",777,645,"click",1)
        expect("commit")

    # The dropdown belongs to a first-launch dialog on the independent layout host.
    with client(app, {"app": "layouts"}, tmp) as (link, _):
        link.settimeout(3)
        choice=quick_page(40, 60, 40, 1, "layout.launch", "profile")["Page"]
        choice.update(title="选择按键预设", style="Dialog",
                      fields=[choice["fields"][4],cancel,accept])
        send(link, {"Page":choice})
        time.sleep(.55)
        key("Left","Right","Return","Down")
        screenshot(out,"dialog-dropdown")
        key("Menu","Escape")
        send(link, {"Ping":22})
        assert read(link)["command"]=={"Pong":22}, "dropdown leaked to the outer dialog"
        key("Return","Down","Return")
        expect_page_field(link, 40, "profile", "2")
        key("Escape")
        expect_page_field(link, 40, "back")
        print("Dialog shortcuts, nested dropdown, disabled state and fixed buttons passed")


def exercise_sidebar_status(app, out, tmp):
    with client(app, "shell", tmp) as (link, win):
        page = quick_page(1, 55, 40, 0, "rail.quick", "brightness")
        send(link, page)
        time.sleep(.38)
        status = dict(clock="21:36", weekday=0, battery="86%", wifi=True, bluetooth=True)

        def frame(name, **overrides):
            send(link, {"Status": dict(status, **overrides)})
            send(link, {"Ping": 351})
            assert read(link)["command"] == {"Pong": 351}, "status bar consumed a navigation action"
            return screenshot(out, "sidebar-status-" + name)

        base = frame("weekday")
        unit = min(base.width / 960, base.height / 536)
        x = base.width - round(402 * unit)
        h = round(42 * unit)
        mid = (x + base.width) // 2
        left, right = (x, 0, mid, h), (mid, 0, base.width, h)

        def pixels(image, box):
            return image.crop(box).tobytes()

        xd("mousemove", "--window", win, x + 15, h // 2, "click", 1)
        game = frame("game", play_minutes=84)
        assert pixels(base, left) != pixels(game, left)
        assert pixels(base, right) == pixels(game, right)
        assert pixels(base, (x, h, base.width, base.height)) == pixels(game, (x, h, base.width, base.height))
        weak = frame("weak", wifi_bars=1)
        strong = frame("strong", wifi_bars=3)
        connected = frame("connected", wifi_bars=3, bluetooth_connected=True)
        assert len({pixels(f, right) for f in (base, weak, strong, connected)}) == 4
        assert pixels(connected, left) == pixels(base, left)
        send(link, {"Theme": dict(light=True, quiet=True, reduced=True, accent=4)})
        light = frame("light", play_minutes=84, wifi_bars=3, bluetooth_connected=True, plugged=True)
        for image in (base, light):
            divider = image.getpixel((mid, h - 1))
            for y in (h // 2, h + 2, image.height - 4):
                edge = image.getpixel((x, y))
                inside = image.getpixel((x + 4, y))
                assert edge == divider and edge != inside, (x, y, edge, divider, inside)
        low = frame("low", battery="9%")
        assert pixels(low, right) != pixels(light, right)
        print("Sidebar status, wireless levels, inert header and full-height edge passed")
        check_sidebar_layout(link, win, out, base.width, unit)


def check_sidebar_layout(link, win, out, width, unit):
    send(link, {"Tabs": {"tab": "system"}})
    page = quick_page(1, 55, 40, 0, "rail.system", "layout-override")["Page"]
    profile = dict(page["fields"][4], label="性能预设")
    audio = dict(page["fields"][-1], label="声音设置")
    # Compare only the warning under the title, excluding the selected value.
    warning = (width - round(315 * unit), round(82 * unit),
               width - round(215 * unit), round(102 * unit))

    def show(name, index, label="跟随应用设置（布局不可用）"):
        choice = dict(items=[label, "Xbox 手柄", "键鼠"], index=index)
        layout = dict(profile, key="layout-override", label="输入布局",
                      detail="Xbox 输入已暂停" if index == 0 else "", control={"Choice": choice})
        page.update(revision=page["revision"] + 1, style="List", title="系统",
                    fields=[layout, profile, audio])
        send(link, {"Page": page})
        browse_applied(link)
        return screenshot(out, f"sidebar-layout-{theme}-{name}").crop(warning).tobytes()

    for theme in ("dark", "light"):
        send(link, {"Theme": dict(light=theme == "light", quiet=True, reduced=True)})
        reference = show("reference", 0, "布局不可用")
        assert show("paused", 0) == reference, "the selected value clipped the input warning"
        send(link, {"Navigate": "a"})
        browse_applied(link)
        screenshot(out, f"sidebar-layout-{theme}-choices")
        send(link, {"Navigate": "down"})
        send(link, {"Navigate": "a"})
        expect_page_field(link, page["revision"], "layout-override", "1")
        manual = show("xbox", 1)
        assert manual != reference, "the input warning did not change"
        key("Return")
        xd("mousemove", "--window", win, width - round(135 * unit), round(240 * unit), "click", 1)
        expect_page_field(link, page["revision"], "layout-override", "2")
        assert show("desktop", 2) == manual, "the input warning returned for keyboard and mouse"
    print("Sidebar layout warning and built-in overrides passed")


def exercise_shared_status(home, out, tmp):
    for role in ("home", "shell"):
        with client(home.with_name(f"wdeck-{role}"), role, tmp) as (link, _):
            if role == "shell":
                send(link, quick_page(1, 55, 40, 0, "rail.controls", "brightness"))
                # Compare after the initial sidebar slide has settled.
                time.sleep(.32)
            serial = 700
            for light in (False, True):
                theme = "light" if light else "dark"
                send(link, {"Theme": dict(light=light, quiet=True, reduced=True)})

                def frame(name, **values):
                    nonlocal serial
                    serial += 1
                    send(link, {"Status": dict(clock="21:36", weekday=0, **values)})
                    send(link, {"Ping": serial})
                    assert read(link)["command"] == {"Pong": serial}
                    image = screenshot(out, f"shared-status-{role}-{theme}-{name}")
                    unit = min(image.width / 960, image.height / 536)
                    return image.crop((image.width - round(215 * unit), 0, image.width,
                                       round((42 if role == "shell" else 60) * unit)))

                unknown = frame("unknown")
                off = frame("off", wifi=False, wifi_bars=3, bluetooth=False,
                            bluetooth_connected=True, battery="101%")
                assert unknown.tobytes() == off.tobytes(), (role, theme, "stale readings shown")
                enabled = frame("enabled", wifi=True, bluetooth=True)
                connected = frame("connected", wifi=True, wifi_bars=3, bluetooth=True,
                                  bluetooth_connected=True)
                assert unknown.tobytes() != enabled.tobytes(), (role, theme, "enabled radios hidden")
                assert enabled.tobytes() != connected.tobytes(), (role, theme, "connection unchanged")
                low = frame("low", battery="9%")
                plugged = frame("plugged", battery="9%", plugged=True)
                no_estimate = frame("plugged-unknown", plugged=True)
                danger = (176, 31, 39) if light else (255, 147, 138)

                def low_color(image):
                    return any(max(abs(value - target) for value, target in zip(pixel, danger)) <= 16
                               for pixel in image.getdata())

                assert low_color(low) and not low_color(plugged), (role, theme, "low battery colors")
                assert no_estimate.tobytes() != unknown.tobytes(), (role, theme, "missing plug")
                assert plugged.tobytes() != no_estimate.tobytes(), (role, theme, "missing gauge")
    print("Shared radio, charging and battery states in both themes passed")


def exercise_warning_status(home, out, tmp):
    status = dict(clock="21:36", weekday=0, battery="86%", plugged=True,
                  wifi=True, wifi_bars=3, bluetooth=True, bluetooth_connected=True)

    for role in ("home", "files", "import", "shell", "switcher"):
        app = home.with_name(f"wdeck-{role}")
        sidebar = role in ("shell", "switcher")
        with client(app, role, tmp) as (link, win):
            generation = 1
            serial = 400

            def activate(active, next_generation):
                send(link, {"Activation": dict(generation=next_generation, active=active,
                                               visible=True, sidebar=role == "switcher", task=role)})

            def fence(allow=()):
                nonlocal serial
                serial += 1
                send(link, {"Ping": serial})
                received = read(link)["command"]
                while received in allow:
                    received = read(link)["command"]
                assert received == {"Pong": serial}, (role, received)

            def frame(name):
                fence()
                return screenshot(out, f"global-warning-{role}-{name}")

            if role == "files":
                browse_reply(link, read(link)["command"]["Browse"], [])
            if role == "switcher":
                generation += 1
                activate(True, generation)
                send(link, {"Tabs": {"tab": "controls"}})
            if sidebar or role == "import":
                page = quick_page(1, 55, 40, 0, "import:fixture" if role == "import" else "rail.controls",
                                  "brightness")
                if role == "import":
                    page["Page"].update(style="List", **{"import": dict(
                        task="fixture", step=1, phase="复制中", done=1, total=4, details=True)})
                send(link, page)

            # The missing field also exercises the default on old Session messages.
            send(link, {"Status": status})
            time.sleep(.34)
            idle = frame("absent")
            send(link, {"Status": dict(status, has_warnings=True)})
            active = frame("present")
            unit = min(active.width / 960, active.height / 536)
            height = round((42 if sidebar else 60) * unit)
            start = active.width - round(320 * unit)

            def warning_points(image, light=False):
                # Exact placement depends on the other live indicators.
                color = (135, 80, 0) if light else (255, 210, 121)
                return [(x, y) for y in range(height) for x in range(start, image.width)
                        if max(abs(value - target)
                               for value, target in zip(image.getpixel((x, y)), color)) <= 18]

            assert not warning_points(idle), role
            def warning_x(image, light=False):
                points = warning_points(image, light)
                assert len(points) >= 12, (role, light, len(points))
                return (min(p[0] for p in points) + max(p[0] for p in points)) // 2

            x = warning_x(active)
            y = height // 2

            def press(*mouse):
                xd("mousemove", "--window", win, x, y, *mouse)
                time.sleep(.09)

            def open_warnings():
                press("click", 1)
                response = read(link)
                assert response["command"] == {"Open": "Warnings"}, (role, response)
                assert response["generation"] == generation, (role, response)

            open_warnings()
            if role == "import":
                # The step titles keep their space and LT's detail overlay owns the pointer.
                center = header_coordinates(active, (275, 9, 686, 52))
                assert idle.crop(center).tobytes() == active.crop(center).tobytes()
                send(link, {"Navigate": "lt"})
                overlay = frame("transfer-details")
                assert overlay.tobytes() != active.tobytes()
                press("click", 1)
                fence()
                send(link, {"Navigate": "b"})
                fence()
                open_warnings()

            if role == "home":
                dialog = quick_page(2, 0, 0, 0, "warning-modal", "")["Page"]
                dialog.update(style="Dialog", fields=[])
                send(link, {"Page": dialog})
                frame("modal")
                press("click", 1)
                fence(allow=("Back",))
                send(link, {"Page": None})
                time.sleep(.28)
                fence()
                # A status click begun by the old receiver cannot follow a focus handoff.
                press("mousedown", 1)
                activate(False, generation + 1)
                fence()
                generation += 2
                activate(True, generation)
                fence()
                xd("mouseup", 1)
                time.sleep(.09)
                fence()
                open_warnings()

            send(link, {"Status": dict(status, has_warnings=False)})
            withdrawn = frame("withdrawn")
            assert not warning_points(withdrawn), role
            press("click", 1)
            fence()

            send(link, {"Theme": dict(light=True, quiet=True, reduced=True)})
            send(link, {"Status": dict(status, has_warnings=True, battery="100%")})
            x = warning_x(frame("light-present"), light=True)
            open_warnings()
            press("mousedown", 1)
            send(link, {"Status": dict(status, has_warnings=False, battery="100%")})
            assert not warning_points(frame("light-withdrawn"), light=True), role
            xd("mouseup", 1)
            time.sleep(.09)
            fence()
    print("Global warnings in Home, Files, Import, Sidebar and nested Sidebar passed")


def exercise_footer_hints(app, tmp):
    # The regular tab advertises tab actions. Both triggers still navigate.
    with client(app.with_name("wdeck-files"), "files", tmp) as (link, _):
        root = read(link)["command"]["Browse"]
        rows = [dict(path=f"/item{i}", name=f"item{i}", directory=True,
                     size=None, detail="", icon="") for i in range(30)]
        browse_reply(link, root, rows)
        browse_applied(link)
        send(link, {"Navigate": "rt"})
        send(link, {"Navigate": "a"})
        child = read(link)["command"]["Browse"]
        assert child["path"] in {row["path"] for row in rows[1:]}, child
        entries = [dict(row, path=child["path"] + row["path"]) for row in rows]
        browse_reply(link, child, entries)
        browse_applied(link)
        for button in ("down", "lt", "a"):
            send(link, {"Navigate": button})
        assert read(link)["command"]["Browse"]["path"] == entries[0]["path"]

    # An unchanged row need not be rewritten, but the old press must expire.
    with client(app, "shell", tmp) as (link, win):
        link.settimeout(3)
        page = quick_page(1, 60, 40, 0, "rail.quick", "wifi")["Page"]
        wifi = dict(page["fields"][2], control="Read")
        action = dict(wifi, key="old", label="查看", control="Link",
                      footer=dict(nav="x", emphasis="Normal"))

        def show(revision, *actions):
            send(link, {"Page": dict(page, revision=revision, fields=[wifi, *actions])})
            browse_applied(link)

        show(1, action)
        time.sleep(.3)
        width, height = map(int, xd("getdisplaygeometry").split())
        unit = min(width / 960, height / 536)
        x, y = width - round(310 * unit), height - round(26 * unit)
        xd("mousemove", "--window", win, x, y, "mousedown", 1, "sleep", .08)
        action = dict(action, key="new")
        show(2, action)
        xd("mouseup", 1, "sleep", .05)
        browse_applied(link)
        xd("click", 1)
        expect_page_field(link, 2, "new")
        # Force More even when the sidebar sits on a wide display.
        other = dict(action, key="other", control="Jump", label="查看此项目的更多详细信息和所有可用操作及历史记录",
                     footer=dict(nav="y", emphasis="Normal"))
        show(3, action, other)
        time.sleep(.1)
        xd("mousemove", x, y, "click", 1, "sleep", .15)
        browse_applied(link)
        xd("mousemove", x, y - round(93 * unit), "click", 1)
        expect_page_field(link, 3, "new")
    print("File triggers, replaced sidebar targets and overflow actions passed")


def exercise_sidebar_focus(app, out, tmp):
    with client(app, "shell", tmp) as (link, win):
        link.settimeout(3)
        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})
        def expect(command):
            actual = read(link)["command"]
            assert actual == command, (command, actual)
        def fence():
            send(link, {"Ping": 332})
            expect({"Pong": 332})
        page = quick_page(1, 55, 40, 0, "rail.quick", "brightness")["Page"]
        send(link, {"Page": page})
        fence()
        time.sleep(.38)
        screenshot(out, "sidebar-content")
        nav("left")
        fence()
        time.sleep(.22)
        screenshot(out, "sidebar-current-tab")
        nav("up")
        expect({"Shelf": {"tab": "notices"}})
        nav("up")
        fence()  # Power receives focus without opening a page.
        time.sleep(.2)
        screenshot(out, "sidebar-power-focus")
        nav("a")
        expect({"Open": "Power"})
        power = dict(page, id="power", title="电源选项", revision=2, style="Dialog",
                     fields=[dict(page["fields"][2], key="sleep", label="睡眠")], cursor="sleep")
        send(link, {"Page": power})
        fence()
        time.sleep(.2)
        screenshot(out, "sidebar-power-dialog")
        nav("lb", "rb", "b")
        expect("Back")
        send(link, {"Page": page})
        nav("a")
        expect({"Open": "Power"})  # Closing the dialog restores the button.
        nav("right", "left", "down", "down")
        expect({"Shelf": {"tab": "controls"}})
        expect({"Shelf": {"tab": "system"}})
        nav("lb", "lb", "rb")
        for tab in ("controls", "notices", "controls"):
            expect({"Shelf": {"tab": tab}})
        nav("up", "up", "lb", "rb", "rb")
        for tab in ("notices", "system", "notices", "controls"):
            expect({"Shelf": {"tab": tab}})
        nav("right", "a", "right")
        expect({"Field": {"revision": 1, "key": "brightness", "value": "56"}})
        # A pointer click opens Power even during a slider adjustment.
        xd("mousemove", "--window", win, 786, 660, "click", 1)
        expect({"Open": "Power"})
        fence()
        print("Sidebar power button, controller, shoulder cycle and content focus passed")


def exercise_shell(app, out, tmp):
    with client(app, "shell", tmp) as (link, win):
        check_volume_indicator(link, "shell")
        link.settimeout(3)

        def expect(command, action):
            try:
                request = read(link)
            except TimeoutError as error:
                raise AssertionError(f"{action}: no request for {command}") from error
            assert request["generation"] == 1 and request["command"] == command, (action, request)

        next_ping = 0

        def fence(action):
            nonlocal next_ping
            next_ping += 1
            send(link, {"Ping": next_ping})
            expect({"Pong": next_ping}, action)

        def redraw(revision, brightness, volume=40, profile=0, page="rail.quick", cursor=""):
            send(link, quick_page(revision, brightness, volume, profile, page, cursor))
            fence(f"redraw {page} r{revision}")

        def nav(direction):
            send(link, {"Navigate": direction})

        def expect_field(revision, name, value, action):
            expect({"Field": {"revision": revision, "key": name, "value": str(value)}}, action)

        redraw(1, 28)
        # The rail is next to the controls, not a parent in the Back stack.
        nav("right")
        fence("Right cannot adjust the initial control")
        nav("b")
        expect("Back", "B closes from the content root")
        nav("left")
        nav("down")
        expect({"Shelf": {"tab": "system"}}, "Left moves focus to the rail")
        nav("b")
        expect("Back", "B closes from the rail too")
        nav("up")
        expect({"Shelf": {"tab": "controls"}}, "return to quick controls")
        geometry = dict(line.split("=", 1) for line in xd("getwindowgeometry", "--shell", win).splitlines())
        assert (geometry["WIDTH"], geometry["HEIGHT"]) == ("1280", "720"), geometry
        time.sleep(0.4)
        # At this screen size (1102, 250) is 62% along the second row's track.
        xd("mousemove", "--sync", "--window", win, 1102, 250, "click", 1)
        expect_field(1, "brightness", 62, "mouse click on the second slider")
        redraw(1, 62)
        key("Right")
        fence("Right while focused without entering adjustment")
        key("Return")
        fence("A enters slider adjustment without changing its value")
        key("Right")
        expect_field(1, "brightness", 63, "keyboard direction after A")
        redraw(2, 63)
        screenshot(out, "shell-brightness")
        nav("left")
        expect_field(2, "brightness", 62, "controller direction after a new revision")
        redraw(2, 62)
        key("Escape")
        fence("B exits adjustment without rolling back brightness")
        key("Right")
        fence("Right after leaving adjustment")
        key("Left", "Right", "Return", "Right")
        expect_field(2, "brightness", 63, "returning from the rail restores the slider")
        key("Escape", "Left")
        nav("down")
        expect({"Shelf": {"tab": "system"}}, "Left reaches the rail outside adjustment")
        send(link, {"Page": None})
        redraw(3, 62, page="rail.system")
        for active in [False, True]:
            send(link, {"Activation": {
                "generation": 1, "active": active, "visible": active, "task": "shell",
            }})
        send(link, {"Tabs": {"tab": "system"}})
        send(link, {"Page": None})
        redraw(3, 62, page="rail.system")
        nav("up")
        expect({"Shelf": {"tab": "controls"}}, "reopening keeps tab and rail focus")
        send(link, {"Page": None})
        redraw(3, 62)
        nav("right")
        nav("a")
        nav("right")
        expect_field(3, "brightness", 63, "the controls tab remembers its selected field")
        time.sleep(.4)  # Wait for the reopened shelf to finish sliding in.
        xd("mousemove", "--sync", "--window", win, 1075, 169, "click", 1)
        expect_field(3, "volume", 55, "point at a different slider during adjustment")
        redraw(4, 62, volume=55)
        nav("right")
        fence("mouse switches to volume with adjustment off")
        nav("a")
        nav("right")
        expect_field(4, "volume", 60, "volume adjusts only after another A")

        redraw(5, 62, volume=60, page="display-settings", cursor="volume")
        nav("right")
        fence("changing page clears adjustment even with the same field key")
        redraw(6, 62, volume=60, page="display-settings", cursor="profile")
        nav("a")
        nav("right")
        nav("down")
        nav("b")
        fence("dropdown navigation and cancel never write a setting")
        nav("a")
        nav("a")
        expect_field(6, "profile", 0, "A can reaffirm the selected profile after external changes")
        nav("a")
        nav("down")
        nav("a")
        expect_field(6, "profile", 1, "A submits only the highlighted choice")
        redraw(7, 62, volume=60, profile=1, page="display-settings")
        key("Return", "Return")
        expect_field(7, "profile", 1, "Return can reaffirm the current override")
        key("Return", "Up", "Escape")
        fence("Escape preserves the committed value")
        key("Return", "Up", "Return")
        expect_field(7, "profile", 0, "opening starts at the current choice")
        redraw(8, 62, volume=60, profile=1, page="display-settings")
        # The fifth row opens upward. Tapping outside dismisses just the list.
        time.sleep(.22)
        xd("mousemove", 1100, 466, "click", 1)
        screenshot(out, "shell-dropdown")
        xd("mousemove", 1000, 24, "click", 1)
        fence("tapping the status bar keeps the dropdown open")
        xd("mousemove", 400, 200, "click", 1)
        fence("outside tap does not dismiss the parent page or submit")
        xd("mousemove", 1100, 466, "click", 1)
        time.sleep(.15)
        xd("mousemove", 1100, 246, "click", 1)
        expect_field(8, "profile", 0, "pointer selects the first row above the field")
        choices = quick_page(9, 62, 60, 0, "display-settings", "profile")["Page"]
        choices["fields"][4]["control"]["Choice"] = dict(
            items=[f"选项 {i}" for i in range(40)], index=32)
        send(link, {"Page": choices})
        nav("a")
        nav("down")
        screenshot(out, "shell-dropdown-scroll")
        nav("a")
        expect_field(9, "profile", 33, "long list starts at its visible current item")
        nav("a")
        nav("down")
        redraw(10, 62, volume=60, page="display-settings", cursor="profile")
        nav("b")
        expect("Back", "replacement page invalidates any pending choice")

        redraw(10, 62, volume=60, page="display-settings", cursor="volume")
        nav("right")
        nav("a")
        nav("right")
        expect_field(10, "volume", 65, "confirm adjustment before losing focus")
        redraw(11, 62, volume=65, page="display-settings")
        for active in [False, True]:
            send(link, {"Activation": {
                "generation": 1, "active": active, "visible": True, "task": "shell",
            }})
            fence("change shell activation")
        redraw(12, 62, volume=65, page="display-settings", cursor="volume")
        nav("right")
        fence("focus recovery does not restore adjustment")
        redraw(13, 62, volume=37, cursor="volume")
        nav("a")
        nav("right")
        expect_field(13,"volume",40,"snap to the next valid volume tick")
        redraw(14, 62, volume=37)
        nav("left")
        expect_field(14,"volume",35,"snap to the previous valid volume tick")
        changed=quick_page(15,62,37,0,"rail.quick","volume")
        changed["Page"]["fields"][0]["control"]["Range"]["step"]=1
        send(link,changed)
        nav("right")
        fence("replacing the slider scale clears adjustment")
        long_page=quick_page(16,62,37,0,"rail.long","item0")["Page"]
        long_page["fields"]=[dict(long_page["fields"][2],key=f"item{i}",label=f"控件 {i+1}") for i in range(36)]
        send(link, {"Page":long_page})
        time.sleep(.32)
        xd("mousemove", 1000, 525, "mousedown", 1, "mousemove", 1000, 375,
           "sleep", .07, "mousemove", 1000, 231, "sleep", .14, "mouseup", 1)
        time.sleep(.26)
        screenshot(out,"sidebar-drag")
        fence("drag over a sidebar control does not submit it")
        nav("a")
        expect_field(16,"item3","","sidebar focus follows drag")
        print("Shell control adjustment smoke passed")

def check_volume_indicator(link, role):
    # Sample inside the track, clear of rounded ends and percentage text.
    # Compare with the same pixels at 0% and 100% so any accent works.
    def sample(level, muted=False):
        send(link, {"VolumeIndicator": {"percent": level, "muted": muted}})
        time.sleep(.15)
        frame = ImageGrab.grab().convert("RGB")
        unit = min(frame.width / 960, frame.height / 536)
        left = (frame.width - 220 * unit) / 2 if role == "switcher" else 18 * unit
        top = (78 if role == "home" else 18) * unit
        return [frame.getpixel((round(left + (45 + 116 * x) * unit), round(top + 22 * unit)))
                for x in (.125, .375, .625, .875)]

    empty, full = sample(0), sample(100)
    assert all(a != b for a, b in zip(empty, full)), (role, empty, full)
    for level in (25, 50, 75, 25):
        split = level // 25
        actual = sample(level)
        assert actual == full[:split] + empty[split:], (role, level, actual, empty, full)
    muted = sample(25, True)
    assert muted[0] != empty[0] and muted[1:] == empty[1:], (role, muted)
    send(link, {"VolumeIndicator": None})


def switcher_motion(link, generation, kind=None, source="", anchor=None,
                    destination="", token=0, direction=0, rect=None):
    transition = dict(generation=generation, token=token, destination=destination,
                      direction=direction)
    if kind:
        transition["visual"] = dict(kind=kind, source=source, anchor=anchor, rect=rect)
    send(link, {"Transition": transition})


def exercise_builtin_preview(app, tmp):
    def watch(link, win, task, generation):
        target = dict(window=win, task=task, generation=generation, sidebar=False)
        send(link, {"WatchPreview": dict(target=target, client=42)})

    def sample(link, win, generation):
        link.settimeout(4)
        proof = read(link)["command"]["PrivateSurface"]["Sampled"]
        assert proof["window"] == win and proof["frame"]["generation"] == generation
        assert proof["frame"]["client"] == 42 and proof["frame"]["privacy"] > 0
        return proof

    def check(link, proof, accept):
        send(link, {"VerifyPreview": proof})
        send(link, {"Ping": 78})
        if accept:
            assert read(link)["command"] == {"PrivateSurface": {"Approved": proof}}
        assert read(link)["command"] == {"Pong": 78}

    page = dict(quick_page(1, 42, 40, 0, "preview", "")["Page"], style="List")
    for role, program in [("import", "wdeck-import"), ({"app": "game"}, "wdeck-home")]:
        a, b = (("import:a", "import:b") if role == "import"
                else (management_task(), management_task()))
        with client(app.with_name(program), role, tmp, task=a, page=page) as (link, win):
            watch(link, win, a, 1)
            first = sample(link, win, 1)
            check(link, first, True)
            activate_client(link, b, 2, page=dict(page, revision=2))
            watch(link, win, b, 2)
            check(link, first, False)
            second = sample(link, win, 2)
            check(link, second, True)
            activate_client(link, a, 3, page=dict(page, revision=3))
            watch(link, win, a, 3)
            check(link, first, False)
            third = sample(link, win, 3)
            assert third["frame"]["privacy"] > second["frame"]["privacy"]
            secret = dict(page["fields"][0], control={"Text": dict(secret=True, limit=32)})
            send(link, {"Page": dict(page, revision=4, fields=[secret])})
            assert "Withdraw" in read(link)["command"]["PrivateSurface"]
            time.sleep(.45)
            check(link, third, False)
            send(link, {"Page": dict(page, revision=5)})
            check(link, sample(link, win, 3), True)

    gallery = dict(snapshot=1, serial=1, start=0, total=1, items=[dict(
        id="fixture", title="fixture", time="", thumbnail="", bytes=32, video=False,
        duration_ms=0, error="", can_trash=True)], note="", busy=False)
    task = management_task()
    page = dict(page, id="gallery", fields=[], gallery=gallery)
    with client(app.with_name("wdeck-home"), {"app": "gallery"}, tmp, task=task, page=page) as (link, win):
        watch(link, win, task, 1)
        first = sample(link, win, 1)
        send(link, {"Navigate": "x"})
        assert read(link)["command"]["Gallery"]["action"] == {"Freeze": True}
        assert "Withdraw" in read(link)["command"]["PrivateSurface"]
        send(link, {"Page": dict(page, revision=2, gallery=dict(gallery, serial=2, frozen=True))})
        send(link, {"Navigate": "lb"})
        token = read(link)["command"]["Share"]["Gallery"]["id"]
        send(link, {"Share": dict(id=token, closed=False, networks=[], selected="",
                                  address="http://192.0.2.1/fixture/", hotspot=None,
                                  note="", free=None, transfers=[])})
        time.sleep(.45)
        check(link, first, False)
        send(link, {"Navigate": "b"})
        assert read(link)["command"] == {"Share": {"Close": {"id": token}}}
        send(link, {"Navigate": "b"})
        assert read(link)["command"]["Gallery"]["action"] == {"Freeze": False}
        send(link, {"Page": dict(page, revision=3, gallery=dict(gallery, serial=3))})
        check(link, sample(link, win, 1), True)

    with client(app.with_name("wdeck-files"), "files", tmp) as (link, win):
        listing = read(link)["command"]["Browse"]
        entry = dict(path="/local", name="Local", directory=True, size=None, detail="", icon="")
        browse_reply(link, listing, [entry])
        browse_applied(link)
        watch(link, win, "files", 1)
        public = sample(link, win, 1)
        send(link, {"Navigate": "down"})
        send(link, {"Navigate": "a"})
        token = read(link)["command"]["PrivateSurface"]["Begin"]
        assert "Withdraw" in read(link)["command"]["PrivateSurface"]
        check(link, public, False)
        send(link, {"PreviewShielded": token})
        assert read(link)["command"]["Share"]["Files"]["id"] == token
        send(link, {"Share": dict(id=token, closed=False, networks=[], selected="",
                                  address="", hotspot=None, note="", free=None, transfers=[])})
        send(link, {"Navigate": "b"})
        assert read(link)["command"] == {"Share": {"Close": {"id": token}}}
        assert read(link)["command"] == {"PrivateSurface": {"End": token}}
        check(link, sample(link, win, 1), True)
    print("Built-in preview public draws, same-window task reuse and private page revocation passed")


def exercise_preview(app, tmp):
    """Use a real redirected X11 window and emulate only the Gamescope base property."""
    import ctypes as c
    import runpy
    if os.environ.get("WD_ISOLATED") != "1":
        raise RuntimeError("preview test requires the private Xvfb display")
    fixture = runpy.run_path(str(Path(__file__).parent / "fixtures/x11_window.py"))
    x = fixture["Display"]()
    xid = fixture["XID"]
    prop = "GAMESCOPE_FOCUSED_WINDOW"
    try:
        window = x.window("preview", 1337)
        x.change(window, "_NET_WM_WINDOW_TYPE", "ATOM", 32,
                 (xid * 1)(x.atom("_NET_WM_WINDOW_TYPE_NORMAL")), 1)
        x.change(x.root, prop, "CARDINAL", 32, (xid * 1)(window), 1)
        composite = c.CDLL("libXcomposite.so.1")
        redirect = composite.XCompositeRedirectWindow
        redirect.argtypes = [c.c_void_p, xid, c.c_int]
        redirect.restype = None
        redirect(x.display, window, 0)
        x.bind("ClearWindow", c.c_int, c.c_void_p, xid)(x.display, window)
        x.bind("Sync", c.c_int, c.c_void_p, c.c_int)(x.display, 0)
        start = int(Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[19])
        source = dict(window=window, pid=os.getpid(), start_time=start, blurred=False)
        card = dict(id="app:fixture", title="Window", subtitle="", art="",
                    preview=source, foreground=True, attention=False)

        def is_preview(pixel):
            return max(abs(a - b) for a, b in zip(pixel, (28, 39, 64))) < 4

        def expect_preview(visible):
            end = time.monotonic() + 2
            while time.monotonic() < end:
                frame = ImageGrab.grab().convert("RGB")
                p = frame.getpixel((frame.width//8, frame.height//8))
                if is_preview(p) == visible:
                    return
                time.sleep(.03)
            raise AssertionError(("preview", visible, p))

        def capture_hidden(link):
            send(link, {"Tasks": [card]})
            send(link, {"CapturePreview": dict(id=card["id"], source=source)})
            send(link, {"Ping": 242})
            assert read(link)["command"] == {"Pong": 242}
            if "builtin" in source:
                proof = dict(window=window, frame=source["builtin"])
                assert read(link)["command"] == {"PrivateSurface": {"Frozen": proof}}
                # The live drawable changes before readback. Only the sealed
                # blue copy may appear in the switcher, never this red frame.
                x.bind("SetWindowBackground", c.c_int, c.c_void_p, xid, xid)(x.display, window, 0xff0000)
                x.bind("ClearWindow", c.c_int, c.c_void_p, xid)(x.display, window)
                x.bind("Sync", c.c_int, c.c_void_p, c.c_int)(x.display, 0)
                send(link, {"ReadPreview": proof})
            time.sleep(.35)
            # There is no capturable base left by the time the overlay opens.
            x.change(x.root, prop, "CARDINAL", 32, (xid * 1)(0), 1)
            x.bind("Sync", c.c_int, c.c_void_p, c.c_int)(x.display, 0)

        def check_card_corners(link):
            # Keep the focus ring on a neighbour. A rounded border alone can
            # still leave the captured pixels visible outside the card.
            neighbour = dict(id="other", title="Other", subtitle="", art="",
                             foreground=False, attention=False)
            send(link, {"Tasks": [card, neighbour]})
            switcher_motion(link, 1, "enter", card["id"], card["id"])
            time.sleep(.4)
            send(link, {"Navigate": "right"})
            time.sleep(.25)
            frame = ImageGrab.grab().convert("RGB")
            unit = min(frame.width / 960, frame.height / 536)
            left, top = 32 * unit, 6 * unit
            right = left + (frame.width - 48 * unit) / 3 - 16 * unit
            bottom = top + (frame.height - 54 * unit) / 2 - 46 * unit
            radius = 14 * unit
            background = frame.getpixel((int(left / 2), int(top + radius)))
            for x, dx in [(left, 1), (right, -1)]:
                for y, dy in [(top, 1), (bottom, -1)]:
                    def sample(fraction):
                        return frame.getpixel((int(x + dx * radius * fraction),
                                               int(y + dy * radius * fraction)))
                    outer, inner = sample(.15), sample(.65)
                    assert outer == background, ("square preview", x, y, outer)
                    assert is_preview(inner), ("missing preview", x, y, inner)
            send(link, {"Tasks": [card]})

        with client(app, "switcher", tmp, standby=True, before_show=capture_hidden) as (link, _):
            check_card_corners(link)
            switcher_motion(link, 1, "hold_task", card["id"], token=321)
            assert read(link)["command"] == {"TransitionDone": 321}
            expect_preview(True)
            send(link, {"Activation": dict(active=False, visible=False, generation=2, task="switcher")})
            send(link, {"Tasks": [dict(card, paused=True, foreground=False)]})
            send(link, {"Activation": dict(active=True, visible=True, generation=3, task="switcher")})
            # A direct resume from Home must grow the paused window, not
            # the launch artwork or a grid. Home itself has no preview.
            switcher_motion(link, 3, "hold_task", "home", token=322)
            assert read(link)["command"] == {"TransitionDone": 322}
            expect_preview(False)
            # Put the tile under the HUD throughout the movement. Sample only
            # frames where the known blue preview proves the transition is live.
            def preview_with_hud(low, high):
                end = time.monotonic() + 1
                while time.monotonic() < end:
                    frame = ImageGrab.grab().convert("RGB")
                    y = frame.height // 5
                    width = frame.crop((0, y, frame.width, y+1)).getchannel("B").tobytes().count(64)
                    fraction = width / frame.width
                    if low < fraction < high:
                        unit = min(frame.width / 960, frame.height / 536)
                        panel = frame.crop((0, 0, round(160 * unit), round(44 * unit)))
                        # The fixture is RGB (28, 39, 64). Only the FPS reading
                        # has bright green pixels inside this part of the image.
                        assert panel.getchannel("G").getextrema()[1] > 180, ("HUD covered", fraction)
                        return fraction
                raise AssertionError(("no moving preview", low, high))

            send(link, {"Hud": dict(layout="horizontal", items=["fps"], dock="top_left",
                                    sample=dict(fps_tenths=600))})
            switcher_motion(link, 3, "expand_from_home", "home", card["id"],
                            card["id"], 323, rect=dict(x=0, y=0, width=220, height=300))
            growing = preview_with_hud(.45, .97)
            switcher_motion(link, 3, "hold_task", "home", token=324)
            preview_with_hud(.2, growing - .01)
            assert read(link)["command"] == {"TransitionDone": 324}
            send(link, {"Hud": None})
            expect_preview(False)
            # Repeat without a tile, as when the user has scrolled away.
            switcher_motion(link, 3, "expand_from_home", "home", card["id"], card["id"], 325)
            assert read(link)["command"] == {"TransitionDone": 325}
            expect_preview(True)
            switcher_motion(link, 3, "hold_task", card["id"], token=326)
            assert read(link)["command"] == {"TransitionDone": 326}
            expect_preview(True)
            send(link, {"ForgetPreview": dict(id=card["id"])})
            expect_preview(False)
        # A private editor cannot open until the last Files capture has been retired.
        x.change(x.root, prop, "CARDINAL", 32, (xid * 1)(window), 1)
        x.bind("Sync", c.c_int, c.c_void_p, c.c_int)(x.display, 0)
        source = dict(source, builtin=dict(client=8, generation=3, content=1, privacy=1))
        card = dict(card, id="files", preview=source)
        with client(app, "switcher", tmp, standby=True, before_show=capture_hidden) as (link, _):
            switcher_motion(link, 1, "hold_task", "files", token=327)
            assert read(link)["command"] == {"TransitionDone": 327}
            expect_preview(True)
            shield = dict(client=8, token=1)
            send(link, {"ShieldPreview": shield})
            assert read(link)["command"] == {"PrivateSurface": {"Cleared": shield}}
            expect_preview(False)
    finally:
        x.bind("DeleteProperty", c.c_int, c.c_void_p, xid, xid)(x.display, x.root, x.atom(prop))
        x.bind("CloseDisplay", c.c_int, c.c_void_p)(x.display)
    print("XComposite preview, rounded corners, pause retention and private surface revocation passed")
    exercise_builtin_preview(app, tmp)


@contextmanager
def motion_scanline():
    """Read just the measured row. Full desktop copies miss short motion phases."""
    import ctypes as c
    import runpy
    if os.environ.get("WD_ISOLATED") != "1":
        raise RuntimeError("motion test requires the private Xvfb display")
    fixture = runpy.run_path(str(Path(__file__).parent / "fixtures/x11_window.py"))
    x = fixture["Display"]()
    ptr, xid, integer = c.c_void_p, c.c_ulong, c.c_int
    try:
        screen = x.bind("DefaultScreen", integer, ptr)(x.display)
        width = x.bind("DisplayWidth", integer, ptr, integer)(x.display, screen)
        height = x.bind("DisplayHeight", integer, ptr, integer)(x.display, screen)
        assert x.bind("DefaultDepth", integer, ptr, integer)(x.display, screen) == 24
        capture = x.bind("GetImage", ptr, ptr, xid, integer, integer, c.c_uint, c.c_uint, xid, integer)
        pixel = x.bind("GetPixel", xid, ptr, integer, integer)
        release = x.bind("DestroyImage", integer, ptr)

        def red(fraction):
            image = capture(x.display, x.root, 0, int(height*fraction), width, 1, xid(-1), 2)
            assert image
            try:
                # Xvfb RGB24, independent of the native image byte order.
                return bytes((pixel(image, i, 0) >> 16) & 255 for i in range(width))
            finally:
                release(image)

        yield red
    finally:
        x.bind("CloseDisplay", integer, ptr)(x.display)


def exercise_motion(app, tmp):
    with motion_scanline() as red, client(app, "switcher", tmp, standby=True) as (link, _):
        cards = [dict(id=name, title=name, subtitle="", art="",
                      foreground=i == 0, attention=False)
                 for i, name in enumerate(["fixture-game", "files"])]

        def frames(duration=.36, row_fraction=.12, fading=False):
            end = time.monotonic() + duration
            widths, gaps = [], []
            while time.monotonic() < end:
                # Sample the solid area above the centred title fallback.
                row = red(row_fraction)
                w = len(row)
                # As the unanchored image fades its colour approaches the black X root.
                widths.append((w - row.count(0) if fading else row.count(37)) / w)
                if widths[-1] > .95:
                    gap = row.find(bytes(5))
                    if 0 < gap < w-5:
                        gaps.append(gap)
                time.sleep(.006)
            return widths, gaps

        def activate(generation, active):
            send(link, {"Activation": dict(generation=generation, active=active,
                                           visible=active, task="switcher")})

        def retract_slide(generation, direction):
            token = 500 + 2*generation
            switcher_motion(link, generation, "slide", "fixture-game", "files", "files", token, direction)
            # Reverse after an actual intermediate frame. A Hold that simply
            # swaps in the source would erase the moving gap immediately.
            end = time.monotonic() + .4
            while time.monotonic() < end:
                row = red(.12)
                gap = row.find(bytes(5))
                if .2*len(row) < gap < .8*len(row):
                    break
                time.sleep(.003)
            else:
                raise AssertionError("slide never crossed the viewport")
            send(link, {"Navigate": "b"})
            assert read(link)["command"] == "Back"
            switcher_motion(link, generation, "hold_task", "fixture-game", token=token+1)
            # Losing either task may revoke a preview. Retain motion geometry
            # until the session resolves which destination still exists.
            send(link, {"Tasks": [cards[0 if direction > 0 else 1]]})
            widths, gaps = frames(.27)
            assert len(gaps) >= 2 and direction * (gaps[-1] - gaps[0]) > 40, gaps
            assert widths[-1] > .99
            assert read(link)["command"] == {"TransitionDone": token+1}
            send(link, {"Ping": token})
            assert read(link)["command"] == {"Pong": token}
            send(link, {"Tasks": cards})

        for generation, direction in enumerate([0, 0, 1, -1, 0], 1):
            reduced = generation == 5
            if reduced:
                send(link, {"Theme": {"reduced": True}})
            if generation > 1:
                activate(generation, True)
            send(link, {"Tasks": cards})
            if not reduced:
                if generation == 2:
                    # Intentionally split activation, task delivery and staging.
                    widths, _ = frames(.10)
                    assert max(widths) < .01, ("stale grid flashed before staging", widths)
                token = 300 + generation
                switcher_motion(link, generation, "hold_task", "fixture-game", token=token)
                assert read(link)["command"] == {"TransitionDone": token}
            switcher_motion(link, generation, "enter", "fixture-game", "fixture-game")
            widths, _ = frames()
            assert .5 < widths[-1] < .69, widths
            if reduced:
                assert not any(.69 < w < .99 for w in widths), widths
                break
            assert len({w for w in widths if .69 < w < .99}) >= 2, widths
            if generation == 1:
                switcher_motion(link, 1, "expand_task", "fixture-game", "files", "files", 99)
                time.sleep(.075)
                switcher_motion(link, 1, "expand_task", "fixture-game", "files")
                widths, _ = frames()
                assert .5 < widths[-1] < .69, widths
                assert len({w for w in widths if .69 < w < .99}) >= 2, widths
                send(link, {"Ping": 1})
                assert read(link)["command"] == {"Pong": 1}, "reversal completed an obsolete handoff"
            if direction:
                retract_slide(generation, direction)
            switcher_motion(link, generation, "slide" if direction else "expand_task",
                            "fixture-game", "files", "files", generation, direction)
            widths, gaps = frames()
            assert read(link)["command"] == {"TransitionDone": generation}
            if direction:
                assert len(gaps) >= 2 and direction * (gaps[0] - gaps[-1]) > 40, gaps
            else:
                assert widths[-1] > .99 and any(.69 < w < .97 for w in widths), widths
            activate(generation, False)
            time.sleep(.12)
        send(link, {"Theme": {"reduced": False}})
        activate(6, False)
        activate(7, True)
        switcher_motion(link, 7, "enter", "home")
        widths, _ = frames()
        assert .5 < widths[-1] < .69 and max(widths)<.69, widths
        switcher_motion(link, 7, "reveal_home", "home", destination="home", token=8)
        widths, _ = frames()
        assert widths[-1]<.01 and max(widths)<.69, widths
        assert read(link)["command"] == {"TransitionDone": 8}
        activate(8, True)
        switcher_motion(link, 8, "hold_task", "files", token=80)
        assert read(link)["command"] == {"TransitionDone": 80}
        activate(9, True)  # same overlay, new Home base
        send(link, {"Tasks": cards})
        widths, _ = frames()
        assert min(widths) > .99, ("cover disappeared during base change", widths)
        switcher_motion(link, 9, "shrink_home", "files", "files", "home", 9)
        send(link, {"Ping": 82})
        assert read(link)["command"] == {"Pong": 82}
        # The unanchored card moves down, leaving the top of the screen first.
        widths, _ = frames(row_fraction=.88, fading=True)
        assert widths[-1] < .01 and any(.08 < w < .99 for w in widths), (
            "missing entry should still shrink toward the bottom centre", widths)
        assert read(link)["command"] == {"TransitionDone": 9}
        # Interrupt the next shrink after a real intermediate frame. The
        # replacement cover must grow from there and retire the original token.
        activate(10, True)
        switcher_motion(link, 10, "hold_task", "files", token=81)
        assert read(link)["command"] == {"TransitionDone": 81}
        activate(11, True)
        switcher_motion(link, 11, "shrink_home", "files", "files", "home", 10,
                        rect=dict(x=40, y=50, width=240, height=280))
        deadline = time.monotonic() + .4
        while time.monotonic() < deadline:
            row, _ = frames(.005, .12, True)
            if row and .15 < row[-1] < .85:
                break
        else:
            raise AssertionError("no intermediate Home shrink frame")
        switcher_motion(link, 11, "hold_task", "files", token=82)
        # A hold has no rect. Its first reversed frame must still cover
        # the original top-left anchor, never the bottom-centre fallback.
        widths, _ = frames(row_fraction=.12, fading=True)
        assert min(widths) > .20, ("lost anchor while reversing", widths)
        assert widths[-1] > .99 and len({w for w in widths if .1 < w < .99}) >= 2, widths
        assert read(link)["command"] == {"TransitionDone": 82}
        activate(12, True)
        widths, _ = frames(.12)
        assert min(widths) > .99, ("lost cover after reversing shrink", widths)
        print("Switcher rendered entry, expansion, both slides, Home return/reversal and reduced motion passed")


def check_task_readings(link, tmp):
    # The same title, status, art and ring must survive late memory samples.
    cards = [dict(id=f"app:{i}", title=f"存档管理 · 星空 Chronicle 漫长的旅途 第{i}章",
                  subtitle="正在结束" if i else "已暂停", ending=i == 1, paused=i == 0,
                  close={"Internal": dict(label="关闭")}, art="", foreground=i == 0, attention=False)
             for i in range(2)]
    send(link, {"Tasks": cards})
    time.sleep(.35)
    plain = screenshot(tmp, "tasks-without-readings")
    unit = min(plain.width / 960, plain.height / 536)
    edge = (plain.height - 54 * unit) / 2
    pitch = (plain.width - 48 * unit) / 3

    def sample(name, amount, swap):
        send(link, {"TaskMemory": dict(generation=1, system=None, entries=[
            dict(task=c["id"], anonymous=amount, swapped=swap, estimated=True) for c in cards
        ])})
        return screenshot(tmp, name)

    normal = sample("tasks-with-readings", 31 << 30, 231 << 30)
    largest = (1 << 64) - 1
    short = sample("tasks-resident", largest, None)
    both = sample("tasks-large-swap", largest, largest)
    for i in range(2):
        x = 32 * unit + i * pitch
        card = (round(x), 0, round(x + pitch - 16 * unit), round(edge))
        for frame in (normal, short, both):
            changed = ImageChops.difference(plain, frame).crop(card).getbbox()
            assert changed and changed[1] >= edge - 21 * unit and changed[0] > 80 * unit, changed
        if pitch / unit < 320:
            assert not ImageChops.difference(short, both).crop(card).getbbox(), "partial swap label"
    send(link, {"TaskMemory": dict(generation=1, system=None, entries=[])})


def exercise_switcher(app, tmp):
    with client(app, "switcher", tmp) as (link, _):
        link.settimeout(3)
        check_task_readings(link, tmp)
        cards = [
            dict(id=f"task-{i}", title=f"Task {i}", subtitle="", art="",
                 foreground=i == 0, attention=False)
            for i in range(30)
        ]
        cards[0]["close"] = {"Window": dict(window=107, pid=201, start_time=63)}
        cards[1]["close"] = {"EndGame": dict(run="run-1")}
        send(link, {"Tasks": cards})
        time.sleep(.45)
        check_volume_indicator(link, "switcher")

        def fence(challenge, message):
            send(link, {"Ping": challenge})
            assert read(link)["command"] == {"Pong": challenge}, message

        key("Page_Up")
        assert read(link)["command"] == "ShowHome"
        xd("mousemove", 150, 90, "mousedown", 1)
        send(link, {"Navigate": "x"})
        fence(22, "held card press leaked into the confirmation")
        send(link, {"Navigate": "b"})
        fence(23, "closing the confirmation changed the task")
        xd("mouseup", 1)
        time.sleep(.035)
        fence(24, "release after the confirmation activated the held card")
        xd("key", "space", "Menu")
        assert read(link)["command"] == {"Close": dict(id="task-0", action=cards[0]["close"])}
        for button in ("right", "x", "x", "y", "y"):
            send(link, {"Navigate": button})
        assert read(link)["command"] == {"Close": dict(id="task-1", action=cards[1]["close"])}
        fence(25, "repeated shortcuts submitted the confirmation twice")
        for button in ("right", "x", "y"):
            send(link, {"Navigate": button})
        fence(20, "a task without permission emitted a close or pause command")

        def swipe(linger, brake=False, refresh=False):
            switcher_motion(link, 1, "enter", "task-0", "task-0")
            # Start on the stationary grid, after the 250 ms entry animation.
            time.sleep(.38)
            events = ["mousemove", 150, 590, "mousedown", 1, "sleep", .025,
                      "mousemove", 150, 430]
            if refresh:
                xd(*events)
                send(link, {"Tasks":[dict(card, subtitle="Refreshed") for card in cards]})
                fence(8, "metadata refresh must preserve the active drag")
                events = []
            events += ["sleep", .045, "mousemove", 150, 290, "sleep", linger, "mouseup", 1]
            if brake:
                events += ["sleep", .025, "mousemove", 150, 340, "click", 1]
            xd(*events)
            time.sleep(.7)
            fence(7, "drag activated a task")
            key("Return")
            return int(read(link)["command"]["Switch"]["id"].removeprefix("task-"))

        held = swipe(.14)
        fast = swipe(0)
        assert 0 < held < fast < len(cards), (held, fast)
        stopped = swipe(0, brake=True)
        assert held <= stopped < fast, (held, stopped, fast)
        refreshed = swipe(.14, refresh=True)
        assert refreshed == held, (held, refreshed)
        # Check both ends of the grid even when neither card is in the current viewport.
        switcher_motion(link, 1, "slide", "task-0", "task-29", "task-29", 1, 1)
        time.sleep(.04)
        switcher_motion(link, 1)
        switcher_motion(link, 0, "slide", "task-0", "task-29", "task-29", 2, 1)
        time.sleep(.25)
        fence(9, "stale and cancelled transitions cannot send a completion")
        for token, source, target, direction in [(3, 0, 29, 1), (4, 29, 0, -1)]:
            switcher_motion(link, 1, "slide", f"task-{source}", f"task-{target}",
                            f"task-{target}", token, direction)
            send(link, {"Tasks":[dict(card, subtitle="New") for card in cards]})
            assert read(link)["command"] == {"TransitionDone": token}
            switcher_motion(link, 1)
        send(link, {"Tasks": []})
        time.sleep(.15)
        key("Return", "space", "Menu")
        fence(21, "empty task list cannot activate or close")
        key("Escape", "Page_Up")
        assert read(link)["command"] == "Back"
        assert read(link)["command"] == "ShowHome"
        print("Switcher capabilities, empty state, scrolling and cross-page transitions passed")

def exercise_software_handoff(app, tmp):
    # Winit software has no AfterRendering callback. Wait for a real launch
    # frame, then check that a reduced-motion handoff keeps it until activation.
    from unittest.mock import patch
    hero = tmp / "software-hero.png"
    Image.new("RGB", (320, 180), "#ec2819").save(hero)
    with patch.dict(os.environ, SLINT_BACKEND="winit-software"), client(app, "home", tmp) as (link, _):
        send(link, {"Theme": {"reduced": True}})
        visual = dict(kind="launch_waiting", source="home", anchor="fixture",
                      launch=dict(title="测试", status="正在启动…", art=dict(hero=str(hero))))
        send(link, {"Transition": dict(generation=1, token=0, destination="", direction=0, visual=visual)})

        def launched():
            frame = ImageGrab.grab().convert("RGB")
            r, g, b = frame.getpixel((frame.width // 8, frame.height // 2))
            return r > 75 and r > max(g, b) + 45

        end = time.monotonic() + 4
        while not launched():
            assert time.monotonic() < end, "missing software launch frame"
            time.sleep(.03)
        switcher_motion(link, 1, "expand_from_home", "home", "fixture", "fixture", 53)
        assert read(link)["command"] == {"TransitionDone": 53}
        assert launched(), "launch retired before activation"
        send(link, {"Ping": 54})
        assert read(link)["command"] == {"Pong": 54}


def exercise_home_motion(app, tmp):
    exercise_software_handoff(app, tmp)
    with client(app, "home", tmp) as (link, _):
        rect = dict(x=130, y=180, width=160, height=180)

        def phase(kind, token=0):
            send(link, {"Transition": dict(generation=1, token=token,
                destination="app:fixture" if token else "", direction=0,
                visual=dict(kind=kind, source="home", anchor="app:fixture", rect=rect))})

        phase("launch_waiting")
        time.sleep(.2)
        frame = ImageGrab.grab().convert("RGB")
        w, h = frame.size
        assert frame.getpixel((round(w*.14), round(h*.201)))[0] == 37
        key("Escape")
        assert read(link)["command"] == "Back"
        switcher_motion(link, 1)
        phase("expand_from_home", token=1)
        widths = []
        end = time.monotonic() + .36
        while time.monotonic() < end:
            frame = ImageGrab.grab().convert("RGB")
            y = round(h*.125)
            line = frame.crop((0,y,w,y+1)).getchannel("R").tobytes()
            widths.append(line.count(37)/w)
            time.sleep(.006)
        assert widths[-1] > .99 and len({value for value in widths if .1 < value < .95}) >= 2, widths
        assert read(link)["command"] == {"TransitionDone": 1}
        print("Home anchored launch card, dismissal and full-screen expansion passed")


def exercise_game_launch(app, out, tmp):
    games = fixtures(tmp)
    game = games[0]
    cover, hero, logo = (tmp / f"launch-{kind}.png" for kind in ("cover", "hero", "logo"))
    Image.new("RGB", (240, 360), "#19c7f0").save(cover)
    Image.new("RGB", (640, 360), "#e93228").save(hero)
    Image.new("RGBA", (200, 70), "#ffc900").save(logo)
    game["art"]["cover"] = str(cover)
    launch = dict(title=game["name"], status="正在启动…",
                  art=dict(hero=str(hero), cover=str(cover), logo=str(logo)))
    with client(app, "home", tmp) as (link, _):
        generation = 1
        send(link, {"Library": dict(games=games, apps=[])})
        time.sleep(.5)

        def play():
            send(link, {"Navigate": "a"})
            anchor = read(link, anchors=True)["command"]["LaunchAnchor"]
            assert anchor["task"] == game["id"] and anchor["rect"], anchor
            assert read(link)["command"] == {"Game": {"id": game["id"], "action": "Play"}}
            return anchor["rect"]

        def phase(data, rect, token=0):
            visual = dict(kind="expand_from_home" if token else "launch_waiting",
                          source="home", anchor=game["id"], art=str(cover), rect=rect)
            if data:
                visual["launch"] = data
            send(link, {"Transition": dict(generation=generation, token=token,
                  destination=game["id"] if token else "", direction=0, visual=visual)})

        def dismiss():
            assert read(link)["command"] == "Back"
            switcher_motion(link, 1)
            time.sleep(.27)

        def is_wide(frame):
            for x in (.06, .94):
                r, g, b = frame.getpixel((int(frame.width*x), frame.height//2))
                if r < 70 or r < max(g,b) + 48:
                    return False
            return True

        def launch_art_width(frame, cover_only=False):
            sample = frame.resize((160, 90), Image.Resampling.NEAREST)
            # Follow both images through the crossfade. The wide hero can
            # already fill most of the stage after the cyan cover disappears.
            pixels = [i % sample.width for i, (r, g, b) in enumerate(sample.getdata())
                      if (g > r + 72 and b > r + 90)
                      or (not cover_only and r > 75 and r > max(g, b) + 45 and g < 85)]
            return max(pixels) - min(pixels) + 1 if pixels else 0

        def wait_for_expansion(rect):
            origin_width = rect["width"] * 160 / 1000
            end = time.monotonic() + .45
            widths = []
            while time.monotonic() < end:
                width = launch_art_width(ImageGrab.grab().convert("RGB"))
                if origin_width * 1.3 < width < 150:
                    return
                widths.append(width)
            raise AssertionError(f"The expanding stage did not paint an intermediate width: {widths}")

        rect = play()
        # Updating applications cannot retire the active game's entry.
        send(link, {"Applications": dict(apps=[], blurred_apps=[":steam"])})
        send(link, {"Ping": 74})
        assert read(link, anchors=True)["command"] == {"Pong": 74}
        phase(launch, rect)
        send(link, {"GameState": dict(id=game["id"], state=dict(running=True, starting=True))})
        wait_for_expansion(rect)
        send(link, {"Navigate": "b"})
        dismiss()
        send(link, {"Navigate": "up"})  # Focus the separate Play button.
        assert play() == rect, "Play must use its visible featured card"
        phase(launch, rect)
        widths = []
        end = time.monotonic() + .50
        while time.monotonic() < end:
            widths.append(launch_art_width(ImageGrab.grab().convert("RGB")))
        origin_width = rect["width"] * 160 / 1000
        intermediate = [width for width in widths if origin_width * 1.3 < width < 156]
        assert intermediate and max(intermediate) - min(intermediate) >= 12, widths
        assert max(widths) >= 158, widths
        frame = screenshot(out, "launch-wide")
        assert is_wide(frame), "launch artwork did not fill the screen"
        r,g,b = frame.getpixel((frame.width//2,frame.height//2))
        assert r>180 and g>115 and b<75, "logo is missing"
        # A, scroll, pointer and keyboard must not operate the library underneath.
        send(link, {"Navigate": "a"})
        xd("mousemove", 142, 352, "click", 1, "click", 5)
        xd("key", "Right")
        send(link, {"Ping": 505})
        assert read(link)["command"] == {"Pong": 505}
        xd("mousemove", 1170, 665, "click", 1)
        dismiss()
        rect = play()
        send(link, {"Theme": {"light": True, "reduced": True}})
        phase(dict(launch, art=dict(hero=str(tmp/"missing.png"), cover=str(cover))), rect)
        time.sleep(.35)
        frame = screenshot(out, "launch-cover")
        assert not is_wide(frame)
        mid = frame.height // 2
        line = frame.crop((0, mid, frame.width, mid + 1))
        cyan = sum(b > 145 and g > r + 70 for r, g, b in line.getdata())
        assert frame.width*.06 < cyan < frame.width*.5, "cover stretched or missing"
        key("Escape")
        dismiss()
        rect = play()
        send(link, {"Theme": {"reduced": False}})
        phase(launch, rect)
        time.sleep(.4)
        # The target can disappear after Home acknowledges its last frame.
        phase(None, rect, token=43)
        assert read(link)["command"] == {"TransitionDone": 43}
        phase(dict(launch, status="等待游戏窗口…"), rect)
        time.sleep(.25)
        assert is_wide(ImageGrab.grab().convert("RGB"))
        send(link, {"Navigate": "b"})
        dismiss()
        rect = play()
        phase(launch, rect)
        # Wait for the change to reach the screen before the handoff request.
        wait_for_expansion(rect)
        phase(None, rect, token=44)
        # A ready window can continue the expansion already on screen.
        assert read(link)["command"] == {"TransitionDone": 44}
        assert is_wide(ImageGrab.grab().convert("RGB"))
        send(link, {"Activation": dict(generation=2, active=False, visible=False, task="home")})
        generation = 3
        send(link, {"Activation": dict(generation=generation, active=True, visible=True, task="home")})
        time.sleep(.3)
        assert not is_wide(ImageGrab.grab().convert("RGB"))
        rect = play()
        phase(launch, rect)
        phase(None, rect, token=45)
        ack = read(link)
        assert ack["generation"] == generation and ack["command"] == {"TransitionDone": 45}, ack
        frame = ImageGrab.grab().convert("RGB")
        # The X server may paint between the requests. Either the original
        # card or the completed waiting frame is a valid handoff endpoint.
        assert is_wide(frame) or 0 < launch_art_width(frame, cover_only=True) <= origin_width * 1.2
        print("Game launch, B during expansion, touch, reduced motion, re-entry and handoff passed")


def exercise_home_anchors(app, tmp):
    with client(app, "home", tmp) as (link, win):
        icon = tmp / "application-icon.png"
        Image.new("RGB", (96, 96), "#ea219a").save(icon)

        def application(id, art=""):
            return dict(id=id, title=id, icon=art, summary="", frequent=True, last_access=0, running=True)

        steam = application(":steam")
        apps = [steam, application("alpha", str(icon)), application("beta")]
        send(link, {"Library": dict(games=[], apps=apps)})
        send(link, {"HomeTab": "apps"})
        send(link, {"Navigate": "right"})

        def launched(id):
            anchor = read(link, anchors=True)["command"]["LaunchAnchor"]
            assert anchor["task"] == f"app:{id}" and anchor["rect"], anchor
            assert read(link, anchors=True)["command"] == {"LaunchApplication": {"id": id}}
            return anchor["rect"]

        def launch(id):
            send(link, {"Navigate": "a"})
            return launched(id)

        alpha = launch("alpha")
        # Reorder and restore before release. Matching the final id alone
        # would let the old press launch the application again.
        screen = ImageGrab.grab()
        x = round((alpha["x"] + alpha["width"] / 2) * screen.width / 1000)
        y = round((alpha["y"] + alpha["height"] / 2) * screen.height / 1000)
        revoked_alpha = {"LaunchAnchor": {"task": "app:alpha", "rect": None}}

        def check_release():
            send(link, {"Ping": 75})
            reply = read(link, anchors=True)["command"]
            assert reply == {"Pong": 75}, reply
            xd("click", 1)
            assert launched("alpha") == alpha

        with browser_press(link, win, x, y):
            for items in ([steam, apps[2], apps[1]], apps):
                send(link, {"Applications": dict(apps=items, blurred_apps=[])})
            assert read(link, anchors=True)["command"] == revoked_alpha
        check_release()

        # A local filter change removes the unpinned tile and puts it back
        # before any reply to Refresh. It must also retire the original press.
        send(link, {"Navigate": "x"})
        assert read(link)["command"] == "Refresh"
        unpinned = [dict(item, frequent=False) for item in apps]
        send(link, {"Applications": dict(apps=unpinned, blurred_apps=[])})
        browse_applied(link)
        with browser_press(link, win, x, y):
            send(link, {"Navigate": "x"})
            assert read(link, anchors=True)["command"] == revoked_alpha
            send(link, {"Navigate": "x"})
            assert read(link)["command"] == "Refresh"
        check_release()
        send(link, {"Applications": dict(apps=apps, blurred_apps=[])})
        send(link, {"Navigate": "x"})
        send(link, {"Navigate": "right"})
        beta = launch("beta")
        assert alpha["x"] + alpha["width"] <= beta["x"] and alpha["y"] == beta["y"], (alpha, beta)

        def wait(task, title, rect, art=""):
            visual = dict(kind="launch_waiting", source="home", anchor=task, rect=rect,
                          launch=dict(title=title, status="正在启动…", art=dict(icon=art)))
            send(link, {"Transition": dict(generation=1, token=0, destination="",
                                           direction=0, visual=visual)})

        def icon_box():
            frame = ImageGrab.grab().convert("RGB").resize((160, 90), Image.Resampling.NEAREST)
            points = [(i % frame.width, i // frame.width) for i, (r, g, b) in enumerate(frame.getdata())
                      if r > 200 and g < 65 and 115 < b < 180]
            return (min(x for x, _ in points), max(x for x, _ in points)) if points else None

        send(link, {"Navigate": "left"})
        assert launch("alpha") == alpha
        wait("app:alpha", "alpha", alpha, str(icon))
        boxes = []
        end = time.monotonic() + .38
        while time.monotonic() < end:
            if (box := icon_box()) is not None:
                boxes.append(box)
        assert boxes[-1][0] > 65 and boxes[-1][1] < 95, boxes
        assert len({left for left, _ in boxes if 44 < left < 68}) >= 2, boxes
        send(link, {"Navigate": "a"})
        send(link, {"Ping": 72})
        assert read(link)["command"] == {"Pong": 72}, "A passed through the application launch screen"
        key("Escape")
        assert read(link)["command"] == "Back"
        switcher_motion(link, 1)
        time.sleep(.25)
        assert launch("alpha") == alpha
        wait("app:alpha", "alpha", alpha, str(icon))
        time.sleep(.31)
        send(link, {"HomeTab": "library"})
        revoked = [read(link, anchors=True)["command"]["LaunchAnchor"] for _ in range(2)]
        assert {record["task"] for record in revoked} == {"app:alpha", "app:beta"}, revoked
        assert all(record["rect"] is None for record in revoked), revoked
        send(link, {"Navigate": "b"})
        assert read(link)["command"] == "Back"
        switcher_motion(link, 1)
        time.sleep(.25)
        assert icon_box() is None

        # Native Steam uses the same waiting surface even without a decoded icon.
        send(link, {"HomeTab": "apps"})
        send(link, {"Navigate": "left"})
        send(link, {"Navigate": "a"})
        anchor = read(link, anchors=True)["command"]["LaunchAnchor"]
        assert anchor["task"] == "steam" and anchor["rect"], anchor
        assert read(link)["command"] == {"Open": "Steam"}
        wait("steam", "Steam", anchor["rect"])
        time.sleep(.31)
        xd("mousemove", 1170, 665, "click", 1)
        assert read(link)["command"] == "Back"
        switcher_motion(link, 1)
        time.sleep(.25)

        send(link, {"Navigate": "right"})
        alpha = launch("alpha")
        send(link, {"Navigate": "right"})
        launch("beta")
        send(link, {"Activation": dict(generation=2, active=False, visible=False, task="home")})
        send(link, {"Applications": dict(apps=[steam, application("gamma"), apps[2]], blurred_apps=[])})
        anchor = read(link, anchors=True)
        assert anchor["generation"] == 2
        assert anchor["command"] == {"LaunchAnchor": {"task": "app:alpha", "rect": None}}, anchor
        send(link, {"Library": dict(games=[], apps=[steam, application("gamma"), apps[2]])})
        send(link, {"Ping": 73})
        assert read(link, anchors=True)["command"] == {"Pong": 73}, "unchanged Beta entry was revoked"
        send(link, {"Activation": dict(generation=3, active=True, visible=True, task="home")})
        send(link, {"HomeTab": "library"})
        revoked = [read(link, anchors=True) for _ in range(2)]
        assert all(request["generation"] == 3 for request in revoked), revoked
        assert {request["command"]["LaunchAnchor"]["task"] for request in revoked} == {"app:beta", "steam"}, revoked
        assert all(request["command"]["LaunchAnchor"]["rect"] is None for request in revoked), revoked
        print("Application and Steam launch, input isolation and Home entry invalidation passed")


def exercise_dialog_handoff(app, tmp):
    with client(app, "home", tmp) as (link, _):
        send(link, {"Library": {"games": [], "apps": [steam_application()]}})
        send(link, {"HomeTab": "apps"})
        parent = quick_page(40, 60, 40, 0, "parent-dialog", "")["Page"]
        row = dict(parent["fields"][2], icon="", value="", control="Action")
        cancel = dict(row, key="back", label="取消", footer=dict(nav="b", emphasis="Normal"))
        # Use a harmless action so the 450 ms double-press guard for destructive
        # confirmations cannot mask stale pointer events in this test.
        accept = dict(row, key="commit", label="确定", footer=dict(nav="y", emphasis="Primary"))
        parent.update(title="应用设置？", style="Confirm", note="确认后会应用新的设置。",
                      fields=[cancel, accept])
        child = dict(parent, id="child-dialog", revision=41)

        def fence(challenge):
            send(link, {"Ping": challenge})
            assert read(link)["command"] == {"Pong": challenge}, "a stale pointer press activated a replacement dialog"

        send(link, {"Page": parent})
        fence(74)
        time.sleep(.2)
        xd("mousemove", 777, 432, "mousedown", 1)
        send(link, {"Page": child})
        fence(75)
        xd("mouseup", 1)
        time.sleep(.035)
        fence(76)
        time.sleep(.15)
        xd("click", 1)
        assert read(link)["command"] == {"Field": {"revision": 41, "key": "commit", "value": ""}}

        width, height = map(int, xd("getdisplaygeometry").split())
        unit = min(width / 960, height / 536)
        columns = min(14, int(width / unit / 100))
        xd("mousemove", round((width - columns * 100 * unit) / 2 + 50 * unit), round(144 * unit))
        send(link, {"Page": None})
        fence(77)
        xd("click", 1)
        assert read(link)["command"] == {"Open": "Steam"}, "retiring dialog swallowed an immediate tap"
        xd("mousedown", 1)
        send(link, {"Navigate": "y"})
        fence(78)
        send(link, {"Navigate": "b"})
        fence(79)
        xd("mouseup", 1)
        time.sleep(.035)
        fence(80)
        xd("click", 1)
        assert read(link)["command"] == {"Open": "Steam"}, "fresh tap did not reach the app grid"
        print("Dialog replacement dropped old pointer presses and closing restored pointer input")


def exercise_range_bursts(app, tmp, role):
    with client(app, role, tmp) as (link, win):
        link.settimeout(3)
        ping = 0
        key = "volume" if role == "shell" else "device.audio.output.volume"

        def fence():
            nonlocal ping
            ping += 1
            send(link, {"Ping":ping})
            assert read(link)["command"] == {"Pong":ping}

        def page(revision, volume, generation=42):
            ident = "rail.quick" if role == "shell" else "device.audio"
            fixture = quick_page(revision, 40, volume, 0, ident, key)["Page"]
            field = fixture["fields"][0]
            field.update(key=key, control_generation=generation, live_range=True)
            if role == {"app": "settings"}:
                plan = dict(route={"device": "audio"}, movement="replay")
                fixture.update(style="List", fields=[field], settings_navigation=plan)
            send(link, {"Page":fixture})
            fence()

        def nav(*directions):
            for direction in directions:
                send(link, {"Navigate":direction})

        def adjustment(revision, value=None, generation=42):
            frame = read(link)
            actual = frame["command"]["Adjust"]
            assert (actual["key"], actual["revision"], actual["control_generation"]) == (key, revision, generation), frame
            if value is not None:
                assert actual["value"] == str(value), frame
            return frame["seq"], int(actual["value"])

        page(21, 40)
        nav("a")
        nav("right", "right")
        first, _ = adjustment(21, 45)
        second, _ = adjustment(21, 50)
        page(22, 45)
        send(link, {"Adjusted":first})
        nav("right")
        third, _ = adjustment(22, 55)
        send(link, {"Adjusted":second})
        page(23, 55)
        send(link, {"Adjusted":third})
        fence()
        # Readback after a refused write restores the authoritative zero.
        nav("right")
        refused, _ = adjustment(23, 60)
        page(24, 0)
        send(link, {"Adjusted":refused})
        nav("right")
        restored, _ = adjustment(24, 5)
        page(25, 5)
        send(link, {"Adjusted":restored})

        if role == "shell":
            nav("b")
            fence()
            time.sleep(.15)
            xd("mousemove", "--sync", "--window", win, 1010, 169, "mousedown", 1,
               "mousemove", "--sync", "--window", win, 1075, 169)
            drag_first, first_amount = adjustment(25)
            time.sleep(.07)
            def held():
                return ImageGrab.grab().convert("RGB").crop((1000, 131, 1250, 181)).tobytes()
            preview = held()
            page(26, 5)
            send(link, {"Adjusted":drag_first})
            fence()
            time.sleep(.07)
            assert held() == preview, "delayed device readback replaced a held tick"
            xd("mousemove", "--sync", "--window", win, 1170, 169, "mouseup", 1)
            drag_last, last_amount = adjustment(26)
            assert first_amount >= 40 and last_amount > first_amount, (first_amount, last_amount)
            page(26, last_amount)
            send(link, {"Adjusted":drag_last})
            xd("mousemove", "--sync", "--window", win, 1030, 169, "mousedown", 1)
            page(27, 40, generation=43)
            xd("mousemove", "--sync", "--window", win, 1180, 169, "mouseup", 1)
            fence()  # A captured drag belongs to its original audio output.
            xd("mousemove", "--sync", "--window", win, 1030, 169, "mousedown", 1,
               "mousemove", "--sync", "--window", win, 1040, 235, "mouseup", 1)
            fence()  # A vertical swipe beginning on the slider stays a scroll.
            xd("mousemove", "--sync", "--window", win, 1030, 169, "mousedown", 1)
            for active in (False, True):
                send(link, {"Activation":{"generation":1,"active":active,"visible":True,"task":"shell"}})
                fence()
            xd("mousemove", "--sync", "--window", win, 1180, 169, "mouseup", 1)
            fence()  # Reacquiring focus does not revive an old mouse capture.

            page(28, 40, generation=44)
            time.sleep(.15)
            drag = ["mousemove", "--window", win, 973, 169, "mousedown", 1]
            for x in [*range(973, 1214, 8), *range(1213, 972, -8), *range(973, 1214, 8)]:
                drag.extend(["mousemove", "--window", win, x, 169, "sleep", "0.008"])
            start = time.monotonic()
            xd(*drag, "mousemove", "--window", win, 1279, 220, "mouseup", 1)
            time.sleep(.07)
            send(link, {"Ping":99})
            writes = []
            while (cmd := read(link)["command"]) != {"Pong":99}:
                change = cmd["Adjust"]
                assert change["control_generation"] == 44
                writes.append(int(change["value"]))
            assert 1 < len(writes) <= 2 + (time.monotonic() - start) / .05, writes
            assert writes[-1] == 100, writes
            fence()  # The trailing timer may not overwrite the final release.
        print(f"{role} range gestures, delayed readbacks and control identity passed")

def exercise_deferred_range(app, tmp, role):
    task = management_task() if role == {"app": "layouts"} else role
    with client(app, role, tmp, task=task) as (link, win):
        key, ident, maximum, start, middle, end, row = (
            ("device.display.main", "device.display", 100, 1005, 1090, 1170, 169)
            if role == "shell" else
            ("layout.stick.speed", "layout.stick", 4000, 280, 600, 1020, 399))
        link.settimeout(3)
        ping = 0

        def fence():
            nonlocal ping
            ping += 1
            send(link, {"Ping":ping})
            assert read(link)["command"] == {"Pong":ping}, (key, "submitted before release")

        def page(revision, value):
            fixture = quick_page(revision, 40, 40, 0, ident, key)["Page"]
            fixture["style"] = "List"
            slider = dict(fixture["fields"][0], key=key, control_generation=64,
                          range_format="Percent" if role == "shell" else None,
                          value="当前背光关闭" if role == "shell" and not value else "",
                          label="主屏亮度" if role == "shell" else "移动速度",
                          control={"Range":{"min":1,"max":maximum,"step":1,"value":value}})
            if role == {"app": "layouts"}:
                rows = [
                    dict(fixture["fields"][4], key="layout.stick.mode"),
                    dict(fixture["fields"][0], key="layout.stick.deadzone"),
                    dict(fixture["fields"][0], key="layout.stick.hysteresis"),
                ]
            else:
                rows = []
            send(link, {"Page":dict(fixture, fields=rows+[slider])})
            fence()
            time.sleep(.15)

        def move(x, y=row, *action):
            xd("mousemove", "--sync", "--window", win, x, y, *action)
            time.sleep(.07)

        if role == "shell":
            page(20, 0)
            move(865, row, "click", 1)
            first = read(link)
            assert first["command"]["Adjust"]["value"] == "1", first
            send(link, {"Adjusted":first["seq"]})
        page(21, 0 if role == "shell" else maximum // 5)
        move(start, row, "mousedown", 1)
        fence()
        def reading():
            # Compare two held positions, not down vs up (press also changes opacity).
            frame = ImageGrab.grab().convert("RGB")
            return (frame.crop((1130, row-40, 1250, row-13)).tobytes(),
                    frame.crop((start, row-8, end, row+10)).tobytes())

        move(middle)
        fence()
        preview = reading()
        move(end, row+12)
        fence()
        second = reading()
        assert preview[0] != second[0], (key, "stale number")
        assert preview[1] != second[1], (key, "stale fill")
        move(1279, row+120)
        fence()
        maximum_view = reading()
        assert maximum_view[0] != second[0], (key, "lost capture at right edge")
        move(10, row-80)
        fence()
        assert reading()[0] != maximum_view[0], (key, "lost capture at left edge")
        move(middle)
        fence()
        assert reading() == preview, (key, "reverse drag did not return to the same tick")
        move(end)
        fence()
        xd("mouseup", 1)
        request = read(link)
        actual = request["command"]["Adjust"]
        assert (actual["revision"], actual["key"], actual["control_generation"]) == (21, key, 64), request
        result = int(actual["value"])
        assert maximum*.72 < result < maximum*.96, request
        fence()  # Exactly one commit, from the release position.
        page(22, result)
        send(link, {"Adjusted":request["seq"]})

        move(start, row, "mousedown", 1)
        move(middle)
        fence()
        page(23, maximum // 3)  # Even the same field and generation have a new revision.
        move(end, row, "mouseup", 1)
        fence()
        move(start, row, "mousedown", 1)
        move(start+4, row+60, "mouseup", 1)
        fence()

        move(start, row, "mousedown", 1)
        move(middle)
        fence()
        for generation, active in enumerate((False, True), 2):
            activate_client(link, task, generation, active=active)
            fence()
        move(end, row, "mouseup", 1)
        fence()
        print(f"{key} preview, single release, vertical swipe and stale capture passed")

def exercise_wifi_settings(app, out, tmp):
    """No real network or credentials. Exercise the Settings host and menu grants."""
    with client(app, {"app": "settings"}, tmp) as (link, win):
        link.settimeout(4)
        page = quick_page(1, 40, 40, 0, "device.network", "")["Page"]
        item = dict(page["fields"][2], key="device.wifi.network.lab", label="Studio",
                    value="", detail="80% · WPA3 个人", control="Menu")
        menu_id = item["key"] + ".actions"
        back = dict(item, key="device.cancel", label="返回", control="Action",
                    footer=dict(nav="b", emphasis="Normal"))
        save = dict(item, key="device.wifi.save", label="保存此网络",
                    detail="保存后自动连接", control={"Toggle": True})
        password = dict(item, key="device.wifi.password", label="输入密码连接",
                        icon="edit", detail="", control={"Text": dict(secret=True, limit=63)})
        page.update(style="List", title="Wi-Fi", fields=[item],
                    settings_navigation=dict(route={"device": "wifi"}, movement="open"))

        def show(frame):
            send(link, {"Page": frame})
            send(link, {"Ping": 43})
            assert read(link)["command"] == {"Pong": 43}

        for index, (width, height, light) in enumerate([
                (1280, 720, False), (1280, 720, True), (410, 540, False), (410, 540, True)]):
            revision = 20 + index * 4
            xd("windowsize", "--sync", win, width, height)
            send(link, {"Theme": dict(light=light, reduced=True)})
            show(dict(page, revision=revision))
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, item["key"])
            menu = dict(page, id=menu_id, style="Menu", revision=revision+1, title="Studio",
                        note="WPA3 个人 · 信号 80% · 02:00:12:34:56:78",
                        settings_navigation=dict(route={"device": "wifi"}, movement="replay"),
                        fields=[save, password, back])
            show(menu)
            screenshot(out, f"wifi-save-{width}-{'light' if light else 'dark'}")
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision+1, save["key"], "false")
            show(dict(menu, revision=revision+2, fields=[
                dict(save, control={"Toggle": False}), password, back]))
            key("Return")
            expect_page_field(link, revision+2, save["key"], "true")
            send(link, {"Navigate": "b"})
            expect_page_field(link, revision+2, back["key"])
        print("Settings Wi-Fi save toggle and Back passed")


def exercise_network_proxy(app, out, tmp):
    with client(app, {"app": "settings"}, tmp) as (link, win):
        link.settimeout(4)
        page = quick_page(1, 40, 40, 0, "proxy", "")["Page"]
        row = dict(page["fields"][2], value="", detail="", icon="")
        current = dict(row, key="current", label="Studio · 7b9a1630", section="当前主网络",
                       detail="仅本次连接", value="工作室", icon="settings")
        toggles = [
            dict(row, key="proxy."+scope, control={"Toggle": on}, label=label, detail=detail)
            for scope, label, detail, on in [
                ("wdeck", "wDeck 代理", "游戏资料、wDeck 更新与运行器下载", True),
                ("system", "系统应用代理", "尚未接管，沿用用户会话设置", False),
                ("steam", "Steam 客户端代理", "仅用于从 wDeck 启动的客户端", True),
                ("armada", "Armada 更新代理", "从 wDeck 检查和下载系统更新", False),
            ]
        ]
        toggles[0]["section"] = "跟随网络代理"
        page.update(style="List", title="网络代理",
                    settings_navigation=dict(route="proxy", movement="open"),
                    fields=[current, dict(row, key="profiles", label="代理清单", value="1 项"),
                            dict(row, key="bindings", label="关联网络", value="2 项"), *toggles])
        for index, (width, height, light) in enumerate([
                (1280, 720, False), (1280, 720, True), (410, 540, False), (410, 540, True)]):
            revision = 50 + index * 4
            xd("windowsize", "--sync", win, width, height)
            send(link, {"Theme": dict(light=light, reduced=True)})
            send(link, {"Page": dict(page, revision=revision)})
            suffix = f"{width}-{'light' if light else 'dark'}"
            screenshot(out, "proxy-overview-" + suffix)
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision, "current")
            menu = dict(page, id="proxy.choose", style="Menu", revision=revision+1,
                        title=current["label"], cursor="use.p", note="仅本次连接",
                        settings_navigation=dict(route="proxy", movement="replay"),
                        fields=[dict(row, key="direct", label="直连", control="Action"),
                                dict(row, key="use.p", label="工作室", value="✓",
                                     detail="http://proxy.example:8080", control="Action"),
                                dict(row, key="add", label="添加代理", control="Action")])
            send(link, {"Page": menu})
            screenshot(out, "proxy-select-" + suffix)
            send(link, {"Navigate": "down"})
            send(link, {"Navigate": "a"})
            expect_page_field(link, revision+1, "add")
            send(link, {"Navigate": "b"})
            assert read(link)["command"] == "Back"
        print("Per-network proxy selector and settings projections passed")


def exercise_wireless(app, out, tmp, role="shell"):
    with client(app, role, tmp) as (link, _):
        link.settimeout(4)
        def expect(command):
            actual = read(link)["command"]
            assert actual == command, (role, actual, command)
        def fence():
            send(link, {"Ping":32})
            expect({"Pong":32})
        def trigger(revision, field, *keys):
            for key in keys:
                send(link, {"Navigate":key})
            expect({"Field":dict(revision=revision, key=field["key"], value="")})
        def show(page, name=""):
            send(link, {"Page":page})
            fence()
            if name:
                time.sleep(.25)
                screenshot(out, ("radio-" if role == "shell" else "radio-home-")+name)
        def row(key, label, icon="", detail="", value="", section="", control="Action"):
            return dict(key=key, label=label, icon=icon, detail=detail, value=value,
                        section=section, control=control, disabled=False, primary=False)
        def item(key, label, icon, detail, value, section=""):
            return row(key,label,icon,detail,value,section,"Menu")
        cancel = dict(row("device.cancel","返回"),footer=dict(nav="b",emphasis="Normal"))
        page = quick_page(41,40,40,0,"device.network","")["Page"]
        active = item("device.wifi.network.1","Studio 5G","wifi","88% · WPA3 个人","已连接","当前网络")
        saved = item("device.wifi.network.2","Library","wifi","79% · WPA 个人","已保存","附近的网络")
        page.update(title="Wi-Fi",style="List",fields=[
            row("device.wifi.power","Wi-Fi","wifi",control={"Toggle":True}),
            row("device.wifi.scan","扫描网络","update"), active, saved,
            item("device.wifi.network.3","Guest","wifi","68% · 开放网络",""),
            item("device.wifi.profile.a","Office","wifi","","已保存","其他已保存网络")])
        show(page,"wifi")
        trigger(41,active,"down","down","y")
        disconnect = row("device.wifi.disconnect","断开连接","wifi")
        forget = row("device.wifi.forget.1","忘记此网络","remove")
        network_id = "da56e6f9-3097-4da2-92d7-238c93120a21"
        proxy = (row("sidebar.settings.wifi-proxy."+network_id,"代理",detail="前往设置",control="Jump")
                 if role == "shell" else row("device.wifi.proxy."+network_id,"代理","settings",value="工作室",control="Jump"))
        menu = dict(page,id=active["key"]+".actions",style="Menu",revision=42,title="Studio 5G",
                    note="已连接 · Studio 5G · da56e6f9 · 信号 88%",fields=[disconnect,proxy,forget,cancel])
        show(menu,"wifi-menu")
        if role == "shell":
            # The hidden Back prompt leaves blank space owned by the menu.
            xd("mousemove", 65, 685, "click", 1)
            fence()
        trigger(42,forget,"down","down","a")
        confirm = dict(page,id="device.confirm",style="Confirm",revision=43,title="忘记网络",
                       note="删除「Studio 5G · da56e6f9」的已保存配置？当前连接会中断。再次连接可能需要输入密码。将解除该网络的代理绑定，保留代理清单条目。",
                       fields=[dict(row("device.wifi.delete","忘记网络"),footer=dict(nav="y",emphasis="Danger")),
                               dict(cancel,label="取消")])
        show(confirm)
        if role == "home":
            key("Menu")
            trigger(43,confirm["fields"][0])
        else:
            trigger(43,confirm["fields"][0],"y")
        fence()
        time.sleep(.5)
        screenshot(out,("radio-" if role=="shell" else "radio-home-")+"confirm")
        trigger(43,cancel,"b")
        show(dict(menu,revision=44))
        trigger(44,cancel,"b")
        show(dict(page,revision=45))
        if role == "shell":
            time.sleep(.3)
            xd("mousemove",1080,339,"click",3)
            trigger(45,active)
        else:
            trigger(45,active,"a")
        show(dict(menu,revision=46))
        trigger(46,cancel,"b")
        show(dict(page,revision=47))
        trigger(47,saved,"down","a")
        password=row("device.wifi.password","使用其他密码连接","edit","仅本次连接，不保存密码",
                     control={"Text":dict(secret=True,limit=64)})
        if role == "shell":
            password = row("sidebar.settings.open.1", "输入 Wi-Fi 密码", detail="前往设置连接")
        show(dict(menu,id=saved["key"]+".actions",revision=48,title="Library",
                  note="WPA 个人 · 信号 79% · 02:00:12:34:56:79",
                  fields=[row("device.wifi.saved.2","使用已保存的配置连接","wifi"),password,forget,cancel]),"saved")
        trigger(48,cancel,"b")
        pad=item("device.bt.device.1","Wireless Controller","gamepad","手柄 · 02:00:11:22:33:44","已连接","当前连接")
        bt=dict(page,id="device.bluetooth",revision=49,title="蓝牙",fields=[
            row("device.bt.power.a","蓝牙","bluetooth",control={"Toggle":True}),
            row("device.bt.scan.a","搜索设备","search"),pad,
            item("device.bt.device.2","Headphones","volume","音频设备 · 02:00:11:22:33:45","未连接","已配对设备"),
            item("device.bt.device.3","Keyboard","bluetooth","蓝牙设备 · 02:00:11:22:33:46","可配对","附近的设备")])
        show(bt,"bt")
        if role == "shell":
            xd("mousemove",1080,339,"click",1)
            trigger(49,pad)
        else:
            trigger(49,pad,"down","down","a")
        remove=row("device.bt.remove","取消配对","remove")
        show(dict(menu,id=pad["key"]+".actions",title=pad["label"],note="手柄 · 已连接 · 02:00:11:22:33:44",
                  revision=50,fields=[row("device.bt.disconnect","断开连接","bluetooth"),remove,cancel]),"bt-menu")
        trigger(50,remove,"down","a")
        print(f"Wireless menu actions and back navigation passed ({role})")


def exercise_notices(app, out, tmp):
    # An otherwise idle shell isolates the pressed artwork from the popup's
    # hit area. Even replacement by the same text invalidates the old press.
    with client(app, "shell", tmp) as (link, _):
        send(link, {"Theme": dict(light=False, accent=4)})
        time.sleep(.38)
        background = ImageGrab.grab().convert("RGB")
        unit = min(background.width / 960, background.height / 536)
        point = (round(background.width - 180 * unit), round(background.height - 90 * unit))

        def toast_box():
            image = ImageGrab.grab().convert("RGB")
            return ImageChops.difference(image, background).getbbox()

        msg = {"Message": "已发送测试 Toast"}
        send(link, msg)
        time.sleep(.36)
        idle = toast_box()
        assert idle and idle[0] < point[0] < idle[2], idle
        xd("mousemove", *point, "mousedown", 1)
        time.sleep(.16)
        held = toast_box()
        assert held and idle[0] < held[0] < held[2] < idle[2], (idle, held)
        assert abs(idle[0] + idle[2] - held[0] - held[2]) <= 3
        send(link, msg)
        send(link, {"Ping": 28})
        assert read(link)["command"] == {"Pong": 28}
        xd("mouseup", 1)
        time.sleep(.28)
        assert toast_box() == idle, "release cleared replacement Toast"
        xd("mousedown", 1, "mousemove", 20, 25, "sleep", .05, "mousemove", *point, "mouseup", 1)
        time.sleep(.24)
        assert toast_box() == idle, "returning after drag-out cleared Toast"
        xd("mousedown", 1)
        time.sleep(.16)
        xd("mouseup", 1)
        time.sleep(.28)
        assert toast_box() is None, "released Toast did not retire"

    with client(app, "shell", tmp) as (link, _):
        link.settimeout(4)
        receipts = []

        def expect(command):
            while True:
                actual = read(link)["command"]
                if isinstance(actual, dict) and "NoticePresented" in actual:
                    receipts.append(actual["NoticePresented"])
                    continue
                assert actual == command, (actual, command)
                return

        def presented(rev, key):
            expected = dict(revision=rev, key=key)
            if not receipts or receipts[-1] != expected:
                actual = read(link)["command"]
                assert actual == {"NoticePresented": expected}, (expected, actual, receipts)
                receipts.append(expected)

        def fence():
            send(link, {"Ping": 31})
            expect({"Pong": 31})

        def nav(*keys):
            for k in keys:
                send(link, {"Navigate": k})

        def field(rev, name, value=""):
            expect({"Field": dict(revision=rev, key=name, value=value)})

        def snap(name):
            time.sleep(.24)
            return screenshot(out, "notice-" + name)

        def show(page):
            send(link, {"Page": page})
            fence()

        send(link, {"Tabs": {"tab": "notices"}})
        page = quick_page(30, 40, 40, 0, "rail.notices", "")["Page"]
        page.update(title="通知", style="Feed", note="")
        base = dict(page["fields"][2], icon="", value="", control="Action")
        titles=[
            ("导入任务","等待确认入库","星空旅人 已完成解压，请核对游戏目录和启动入口。","17:40"),
            ("文件管理","复制完成","已将 32 个文件复制到 Games。","17:26"),
            ("Steam","下载完成","夜行列车 已准备就绪。","16:52"),
            ("系统通知","已连接蓝牙耳机","现在通过耳机播放声音。","16:21"),
            ("任务通知","存档备份完成","已保存一份新的本地快照。","15:36"),
        ]
        def header(i):
            return f"notices.open.{i}"

        entries = [dict(base, key=header(i), label=t, detail=d, value=source,
                        timestamp=stamp, notice_new=i < 2)
                   for i, (source, t, d, stamp) in enumerate(titles)]

        def shortcut(key, label, button="x"):
            return dict(base, key=key, label=label, footer=dict(nav=button, emphasis="Normal"))

        dismiss = shortcut("notices.dismiss", "消除")
        clear = shortcut("notices.clear", "清除全部", "y")
        latest = shortcut("notices.latest", "回到最新", "lt")
        shortcuts = [dismiss, clear, latest]
        page["fields"] = entries + shortcuts
        show(dict(page, revision=29, fields=[], note="暂无通知"))
        presented(29, "")
        show(page)
        presented(30, "")  # A later arrival cannot take focus from the tab.
        nav("right")
        presented(30, header(0))
        snap("feed")
        # Merely moving the cursor must not invoke a business operation.
        nav("down")
        presented(30, header(1))
        nav("a")
        field(30, header(1))
        nav("x", "x")
        field(30, "notices.dismiss", header(1))
        fence()
        nav("lt")
        field(30, "notices.latest")
        nav("y", "y")
        field(30, "notices.clear")
        fence()
        # A new projection starts a new clear snapshot. Keep the touch
        # targets on the compact footer and verify their separate actions.
        show(dict(page, revision=31))
        presented(31, header(1))
        key("Menu", "shift+F10")
        fence()
        xd("mousemove", 865, 685, "click", 1)
        field(31, "notices.dismiss", header(1))
        xd("mousemove", 980, 685, "click", 1)
        field(31, "notices.clear")
        nav("left")
        presented(31, "")
        show(dict(page, revision=32))
        presented(32, "")
        nav("x", "x")
        fence()  # No single target on the tab.
        nav("y", "y")
        field(32, "notices.clear")
        fence()
        nav("right")
        presented(32, header(1))
        # Retain generic document, missing-row fallback and reader scrolling
        # coverage independently of the notification accordion.
        remove = shortcut("remove", "移除")
        doc=dict(page,id="article.1",revision=31,title="复制完成",style="Reader",
            note="文件管理 · 17:26",body="已将 32 个文件复制到 Games。\n\n所有文件均已校验，原件已保留。",fields=[remove])
        show(doc)
        snap("plain")
        nav("a")
        fence()
        nav("b")
        expect("Back")
        show(page)
        nav("a")
        field(30,header(1))
        nav("up","a")
        field(30,header(0))
        action=dict(base,key="open-task",label="查看导入任务")
        doc.update(id="article.2",revision=32,title="等待确认入库",note="导入任务 · 17:40",
                   body="星空旅人 已完成解压。\n\n请核对游戏目录和启动入口，确认后即可将游戏加入库。",fields=[action,remove])
        show(doc)
        snap("task")
        nav("a")
        field(32,"open-task")
        nav("x")
        field(32,"remove")
        doc.update(id="article.3",revision=33,title="文件复制中断，重新连接网络后可继续复制剩余文件",
                   note="文件管理 · 17:41",body="与网络存储的连接已断开。\n\n"+"\n".join(f"第 {i+1} 项　等待重新连接" for i in range(32)),
                   fields=[dict(action,label="重试",key="retry"),dict(action,label="查看目录",key="folder"),remove])
        show(doc)
        start=snap("long")
        nav("a")
        fence()  # unseen actions cannot run
        nav("rt","rt","rt","rt","rt","rt","rt")
        end=snap("end")
        assert start.crop((870,20,1240,540)).tobytes()!=end.crop((870,20,1240,540)).tobytes()
        nav("a")
        field(33,"folder")
        nav("up","a")
        field(33,"retry")
        nav("down","lt","a")
        fence()
        doc.update(id="article.4",revision=34,fields=[remove])
        show(doc)
        top=snap("text")
        xd("mousemove", 1030, 489, "mousedown", 1, "mousemove", 1030, 321, "sleep", .07,
           "mousemove", 1030, 190, "mouseup", 1)
        dragged=snap("drag")
        assert top.crop((870,20,1240,540)).tobytes()!=dragged.crop((870,20,1240,540)).tobytes()
        nav("lt","down","down","down")
        moved=snap("scrolled")
        assert top.crop((870,20,1240,540)).tobytes()!=moved.crop((870,20,1240,540)).tobytes()
        nav("x")
        field(34,"remove")
        # A removed entry falls back to the next surviving ID even after an insertion.
        feed=[dict(base,key=f"item.{i}",label=f"通知 {i}") for i in range(18)]
        similar=dict(page,id="rail.test",revision=35,fields=feed)
        show(similar)
        nav(*(["down"]*11),"a")
        field(35,"item.11")
        show(doc)
        nav("x")
        field(34,"remove")
        del feed[11]
        feed.insert(0,dict(base,key="new",label="新通知"))
        show(dict(similar,revision=36))
        nav("a")
        field(36,"item.12")
        nav("rt","rt","a")
        field(36,"item.17")
        show(doc)
        nav("x")
        field(34,"remove")
        show(dict(similar,revision=37,fields=feed[:-1]))
        nav("a")
        field(37,"item.16")
        send(link,{"Theme":dict(light=True,accent=4)})
        show(page)
        snap("light")
        show(dict(page,revision=38,fields=[],note="暂无通知"))
        snap("empty")
        presented(38, "")
        nav("a", "x", "up", "a")
        expect({"Open": "Power"})  # Up wraps from the first tab to Power.
        show(dict(page, revision=38, fields=[], note="暂无通知"))
        nav("a")
        expect({"Open": "Power"})  # Refresh must not steal Power focus.
        nav("down", "right", "down")
        expect({"Shelf": {"tab": "controls"}})  # Right cannot enter an empty list.
        nav("up")
        expect({"Shelf": {"tab": "notices"}})
        # The old empty feed must not steal a pointer selection while the
        # new tab's page is still in flight.
        xd("mousemove", 786, 190, "click", 1)
        expect({"Shelf": {"tab": "controls"}})
        show(dict(page, id="rail.controls", style="ControlCenter", fields=[dict(base, key="sound")]))
        nav("a")
        field(30, "sound")
        send(link, {"Tabs": {"tab": "notices"}})
        show(dict(page, revision=38, fields=[], note="暂无通知"))
        nav("down")
        expect({"Shelf": {"tab": "controls"}})
        send(link, {"Tabs": {"tab": "notices"}})
        fence()
        # A banner click carries only the ticket captured on this host.
        send(link, {"Theme": dict(light=False, accent=4)})
        def activate(gen, active):
            send(link, {"Activation": dict(generation=gen, active=active, visible=True, task="shell")})
        activate(2, False)
        toast = dict(id="0", generation=7, title=entries[0]["label"], body=entries[0]["detail"],
                     ticket=71, remaining_ms=5000, enter=True)
        send(link, {"Toast": dict(toast, title=entries[1]["label"])})
        banner = snap("banner")
        # A replaced or dragged press must never open another notification.
        icon = banner.crop(header_coordinates(banner, (896, 48, 925, 75)))
        assert icon.getextrema()[0][1] > 160, "missing sidebar glyph"
        assert banner.getpixel((920, 340)) == banner.getpixel((0, 0))
        xd("mousemove", 1200, 75, "mousedown", 1)
        toast.update(ticket=72, enter=False)
        send(link, {"Toast": toast})
        fence()
        xd("mouseup", 1)
        # Pong confirms dispatch, but the replacement accepts presses only
        # after its first paint. Observe the title, outside the animated glyph.
        title_box = header_coordinates(banner, (590, 31, 806, 52))
        old_title = banner.crop(title_box)
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            title = ImageGrab.grab().convert("RGB").crop(title_box)
            if ImageChops.difference(title, old_title).getbbox() and title.getextrema()[0][1] > 160:
                break
            time.sleep(.01)
        else:
            raise AssertionError("replacement banner never painted")
        xd("mousemove", 1200, 75, "mousedown", 1, "mousemove", 530, 75, "mouseup", 1)
        fence()
        xd("mousemove", 1200, 75, "click", 1)
        expect({"OpenBanner": 72})
        send(link, {"Toast": None})
        action = dict(base, key="notices.task", label="查看导入任务", control="Jump")
        remove = dict(base, key="notices.close", label="消除")
        expanded = dict(page, revision=39, cursor=header(0), cursor_request=1,
                        notice_expanded=header(0), notice_banner=7, body=toast["body"],
                        fields=[entries[0], action, remove] + entries[1:] + shortcuts)
        before = len(receipts)
        show(expanded)
        assert len(receipts) == before, "a hidden projection was acknowledged"
        activate(3, True)
        presented(39, header(0))
        landed = snap("expanded")
        assert landed.getpixel((920, 340)) != landed.getpixel((0, 0)), "missing expanded shelf"
        assert landed.getpixel((852, 210)) == landed.getpixel((835, 210)), "body differs from shelf"
        xd("mousemove", 1000, 113, "click", 1)
        fence()  # The expanded title cannot take focus or collapse.
        nav("a")
        field(39, "notices.task")
        nav("down", "a")
        field(39, "notices.close")
        nav("x", "x")
        field(39, "notices.dismiss", header(0))
        nav("y", "y")
        field(39, "notices.clear")
        fence()
        nav("b")
        expect("Back")
        show(dict(page, revision=40, cursor=header(0), cursor_request=2))
        presented(40, header(0))
        nav("b")
        expect("Back")
        # A full feed uses one measured scroll gap before its twelve actions.
        actions = [dict(base, key=f"notices.action.{i}", label=f"操作 {i}") for i in range(12)]
        history = entries + [dict(base, key=header(i), label=f"通知 {i}") for i in range(5, 192)]
        long = dict(expanded, revision=41, notice_banner=0, cursor_request=3,
                    body="逐项检查游戏目录，保留原有存档。\n" * 100,
                    fields=[history[0]] + actions + [remove] + history[1:] + shortcuts)
        show(long)
        presented(41, header(0))
        top = snap("accordion-top")
        nav("rt", "a")
        fence()  # The header has left the screen, the actions are still below it.
        middle = snap("accordion-middle")
        region = (885, 98, 1230, 520)
        assert top.crop(region).tobytes() != middle.crop(region).tobytes()
        nav("lt")
        field(41, "notices.latest")
        # Updating the body and appending a new arrival must preserve the
        # selected native action, even when all twelve actions are present.
        short = dict(long, revision=42, body="操作失败，请重试。", error="通知来源暂不可用")
        show(short)
        presented(42, header(0))
        nav(*(["down"] * 11), "a")
        field(42, "notices.action.11")
        show(dict(short, revision=43, fields=short["fields"][:-len(shortcuts)] + [
            dict(base, key=header(192), label="新到通知")] + shortcuts))
        presented(43, header(0))
        nav("a")
        field(43, "notices.action.11")
        # Operating a real dialog must suppress the feed shortcuts.
        modal = dict(page, id="confirm", revision=44, style="Dialog",
                     fields=[dict(base, key="ok", label="确认")])
        show(modal)
        nav("x", "y", "lt", "b")
        expect("Back")
        fence()
        send(link, {"Theme": dict(light=True, reduced=True)})
        show(dict(page, revision=45, cursor=header(0), cursor_request=4))
        presented(45, header(0))
        snap("reduced")
        # Moving to a second header by pointer reports it even if a new
        # page is about to replace the current projection.
        xd("mousemove", 1010, 235, "click", 1)
        field(45, header(1))
        presented(45, header(1))
        show(dict(doc, id="popup.warnings", revision=46, title="系统警告", body="存储空间不足",
                  fields=[dict(base, key="warning.tasks", label="查看任务")]))
        nav("a")
        field(46, "warning.tasks")
        nav("b")
        expect("Back")

    # Ordinary expansion has its own motion even with no banner transfer.
    with client(app, "shell", tmp) as (link, _):
        link.settimeout(4)
        send(link, {"Tabs": {"tab": "notices"}})
        show(dict(page, revision=47, cursor=header(0), cursor_request=5))
        presented(47, header(0))
        snap("card")
        nav("a")
        field(47, header(0))
        started = time.monotonic()
        show(dict(expanded, revision=48, cursor_request=6, notice_banner=0))
        presented(48, header(0))
        if time.monotonic() - started < .10:
            nav("a")
            fence()  # A second press cannot invoke a still-revealing operation.
        frames = []
        while time.monotonic() - started < .36:
            frame = ImageGrab.grab().convert("RGB")
            frames.append(frame.crop((838, 62, 900, 436)).tobytes())
            time.sleep(.009)
        assert len(set(frames)) >= 3, "missing intermediate disclosure frames"
        snap("inline")
        nav("a")
        field(48, "notices.task")
        nav("down", "down", "a")
        field(48, header(1))
        show(dict(page, revision=49, cursor=header(1), cursor_request=7,
                  notice_expanded=header(1), fields=entries[:2] + [remove] + entries[2:] + shortcuts))
        presented(49, header(1))
        snap("swapped")
        nav("a")
        field(49, "notices.close")
        nav("b")
        expect("Back")

    with client(app.with_name("wdeck-switcher"), "switcher", tmp) as (link, _):
        send(link, {"Theme": dict(reduced=True)})
        send(link, {"Toast": toast})
        screenshot(out, "notice-nested-banner")
        xd("mousemove", 950, 75, "click", 1)
        actual = read(link)
        assert actual["command"] == {"OpenBanner": 72}, actual
        send(link, {"Activation": dict(generation=2, active=True, visible=True, sidebar=True,
                                       task="switcher")})
        send(link, {"Toast": None})
        send(link, {"Tabs": {"tab": "notices"}})
        send(link, {"Page": expanded})
        actual = read(link)
        assert actual["generation"] == 2
        assert actual["command"] == {"NoticePresented": dict(revision=39, key=header(0))}, actual
        send(link, {"Navigate": "x"})
        assert read(link)["command"] == {"Field": dict(revision=39, key="notices.dismiss", value=header(0))}
        send(link, {"Navigate": "y"})
        assert read(link)["command"] == {"Field": dict(revision=39, key="notices.clear", value="")}
        screenshot(out, "notice-nested-expanded")
        # A global warning survives clearing history and is still a real row.
        warning = dict(base, key="warnings.open", label="全局警告")
        send(link, {"Page": dict(page, revision=40, fields=[warning])})
        assert read(link)["command"] == {"NoticePresented": dict(revision=40, key="")}
        send(link, {"Navigate": "a"})
        expect_page_field(link, 40, warning["key"], generation=2)
        send(link, {"Page": dict(page, revision=41, fields=[], note="暂无通知")})
        assert read(link)["command"] == {"NoticePresented": dict(revision=41, key="")}
        send(link, {"Navigate": "down"})
        assert read(link)["command"] == {"Shelf": {"tab": "controls"}}
    print("Both notification hosts, inline actions, scrolling and independent readers passed")


def settled_content(region):
    # Wait for the 220 ms viewport transition and verify two actual samples.
    time.sleep(.3)
    previous = ImageGrab.grab().crop(region).tobytes()
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        time.sleep(.1)
        current = ImageGrab.grab().crop(region).tobytes()
        if current == previous:
            return current
        previous = current
    raise AssertionError("content did not settle")


def exercise_covered_library(app, tmp):
    with client(app, "home", tmp) as (link, _):
        generation = 1
        def activation(active, visible=True):
            nonlocal generation
            generation += 1
            send(link, {"Activation": dict(generation=generation, active=active,
                                           visible=visible, task="home")})

        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def content():
            send(link, {"Ping": generation})
            assert read(link)["command"] == {"Pong": generation}
            return settled_content((0, 82, 1280, 642))

        xd("mousemove", 1, 1)
        games = fixtures(tmp)
        games = [dict(game, id=f"{i}-{game['id']}", favorite=i % 2 == 0)
                 for i in range(10) for game in games]
        send(link, {"Library": dict(games=games, apps=[])})
        send(link, {"HomeTab": "library"})
        nav("x", "down", "down", "a", "down", "a", "right", "down", "down", "down")
        library = content()
        activation(False)
        nav("down", "a", "x")
        assert content() == library, "covered grid changed"
        activation(True)
        nav("rb", "x", "down", "down", "a", "down", "down", "a", "right", "right")
        favorites = content()
        assert favorites != library
        nav("x", "down", "down", "a", "down", "down")
        menu = content()
        nav("a", "down")
        dropdown = content()
        assert dropdown != menu
        activation(False)
        nav("a", "b")
        assert content() == dropdown, "covered local dropdown changed"
        activation(False, visible=False)
        time.sleep(8.2)
        activation(True)
        send(link, {"Page": None})
        assert content() == dropdown, "hidden dropdown did not rebuild"
        nav("b")
        assert content() == menu, "cancel lost the parent filter menu"
        nav("b")
        assert content() == favorites, "favorites lost their independent filter or viewport"
        nav("lb")
        assert content() == library, "library lost its original filter or viewport"
        print("Library and favorites retained separate filters, selections, viewport and local menu")


def exercise_settings_categories(app, out, tmp):
    task = management_task()
    with client(app, {"app": "settings"}, tmp, task=task) as (link, win):
        sample = quick_page(1, 38, 42, 0, "settings.network", "")["Page"]
        label = sample["fields"][2]
        categories = [
            ("network", [dict(label, key=f"network.{i}", label=f"网络设置 {i}") for i in range(18)]),
            ("display", [dict(label, key=f"display.{i}", label=f"显示设置 {i}", icon="sun", inline=i == 2)
                         for i in range(3)]),
            ("input", [dict(sample["fields"][0], key="repeat", label="按键重复速度", icon="gamepad"),
                       dict(sample["fields"][4], label="输入模式"),
                       dict(label, key="layouts", label="按键布局管理")]),
        ]

        def page(category, revision):
            fields = dict(categories)[category]
            return dict(sample, revision=revision, id=f"settings.{category}", title="系统设置",
                        style="List", fields=fields, settings=dict(active=category, categories=categories),
                        settings_navigation=dict(route={"category": category}, movement="category"))

        ping = 0

        def fence():
            nonlocal ping
            ping += 1
            send(link, {"Ping": ping})
            assert read(link)["command"] == {"Pong": ping}

        def expect(category, revision, index):
            expect_page_field(link, revision, f"{category}.{index}", generation=generation)

        send(link, {"Page": page("network", 1)})
        fence()
        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        generation = 1

        def activate(active, visible=True):
            nonlocal generation
            generation += 1
            activate_client(link, task, generation, active=active, visible=visible)

        def covered(region, replay=None):
            # The session keeps the base visible while another window owns input.
            xd("mousemove", 1, 1)
            def pixels():
                fence()
                return settled_content(region)
            original = pixels()
            activate(False)
            nav("down", "a", "b")
            xd("key", "Down", "Return")
            xd("mousemove", 120, 130, "click", 1, "mousemove", 1, 1)
            assert pixels() == original, "covering settings changed focus or page content"
            activate(True)
            if replay is not None:
                send(link, {"Page": replay})
            assert pixels() == original, "returning to settings changed focus or page content"

        covered((0, 82, 1280, 642))
        nav("right", "down", "a")
        expect("network", 1, 1)
        key("Left", "Down")
        assert read(link)["command"] == {"SettingsCategory": "display"}
        nav("right", "a", "left", "right", "a")
        fence()
        screenshot(out, "settings-category-preview")
        send(link, {"Page": page("display", 2)})
        fence()
        nav("down", "a")
        expect("display", 2, 1)
        nav("right", "a")
        expect("display", 2, 2)
        nav("left", "a")
        expect("display", 2, 1)
        nav("left", "up")
        assert read(link)["command"] == {"SettingsCategory": "network"}
        send(link, {"Page": page("network", 3)})
        fence()
        # Touch enters the right region directly, regardless of controller focus.
        xd("mousemove", 700, 135, "click", 1)
        expect("network", 3, 0)
        before = screenshot(out, "settings-categories")
        xd("mousemove", 800, 450, "click", "--repeat", 7, 5)
        after = screenshot(out, "settings-categories-right-scroll")
        assert before.crop((0, 84, 400, 640)).tobytes() == after.crop((0, 84, 400, 640)).tobytes()
        assert before.crop((420, 84, 1260, 640)).tobytes() != after.crop((420, 84, 1260, 640)).tobytes()
        nav("down")
        covered((0, 82, 1280, 642), page("network", 3))
        nav("b", "down")
        assert read(link)["command"] == {"SettingsCategory": "display"}
        send(link, {"Page": page("display", 4)})
        nav("a", "a")
        expect("display", 4, 1)
        nav("b", "b")
        assert read(link)["command"] == "Back"
        send(link, {"Page": None})
        xd("windowsize", "--sync", win, 410, 540)
        send(link, {"Page": page("network", 5)})
        fence()
        screenshot(out, "settings-narrow-categories")
        nav("down")
        assert read(link)["command"] == {"SettingsCategory": "display"}
        send(link, {"Page": page("display", 6)})
        nav("right")
        fence()
        screenshot(out, "settings-narrow-display")
        covered((0, 0, 410, 540), page("display", 6))
        nav("a")
        expect("display", 6, 1)
        nav("left", "b")
        assert read(link)["command"] == "Back"
        send(link, {"Page": None})
        xd("windowsize", "--sync", win, 1280, 720)
        choice = quick_page(7, 42, 40, 0, "device.display", "wifi")["Page"]
        choice.update(style="List", fields=choice["fields"][2:5],
                      settings_navigation=dict(route={"device": "display"}, movement="push"))
        choice["fields"][-1]["keep_edit"] = True
        send(link, {"Page": choice})
        fence()
        xd("mousemove", 700, 135, "mousedown", 1)
        activate(False)
        fence()
        activate(True)
        fence()
        xd("mouseup", 1)
        fence()  # A press from the previous activation must not select Wi-Fi.
        nav("down", "down")
        covered((0, 82, 1280, 642), choice)
        nav("a", "down")
        send(link, {"SuspendPage": {"revision": 7}})
        covered((0, 82, 1280, 642))
        # Neither activation nor a replay can authorize the old local dropdown.
        send(link, {"Page": choice})
        nav("a")
        fence()
        send(link, {"Page": dict(choice, revision=8)})
        nav("a")
        expect_page_field(link, 8, "profile", "1", generation=generation)
        # A hidden instance can release its display models, not the logical selection.
        nav("a", "down")
        activate(False, visible=False)
        fence()
        time.sleep(8.2)
        activate(True)
        send(link, {"Page": dict(choice, revision=8)})
        nav("a")
        expect_page_field(link, 8, "profile", "1", generation=generation)

        # Explicitly target the same key again. Replays of this request are inert.
        jump = dict(choice, revision=9, cursor_request=21)
        send(link, {"Page": jump})
        nav("a")
        expect_page_field(link, 9, "wifi", generation=generation)
        nav("down", "down", "a", "down")
        send(link, {"Page": jump})
        nav("a")
        expect_page_field(link, 9, "profile", "1", generation=generation)

        # Identically labelled options can move. Only their values identify them.
        field = choice["fields"][-1]
        field.update(choice_values=["base", "fast", "slow"],
                     control={"Choice": dict(items=["普通", "预设", "预设"], index=0)})
        send(link, {"Page": dict(choice, revision=10)})
        nav("a", "down")
        send(link, {"SuspendPage": {"revision": 10}})
        activate(False)
        activate(False, visible=False)
        activate(True)
        send(link, {"Page": dict(choice, revision=10)})
        nav("a")
        fence()
        field.update(choice_values=["slow", "base", "fast"],
                     control={"Choice": dict(items=["预设", "普通", "性能"], index=1)})
        send(link, {"Page": dict(choice, revision=11)})
        send(link, {"Page": jump})  # stale read cannot regain permission
        nav("a")
        expect_page_field(link, 11, "profile", "fast", generation=generation)

        # Removing the highlighted option dismisses just the dropdown.
        nav("a", "down")
        field.update(choice_values=["slow", "base"],
                     control={"Choice": dict(items=["预设", "普通"], index=1)})
        send(link, {"Page": dict(choice, revision=12)})
        nav("a")
        fence()
        nav("a")
        expect_page_field(link, 12, "profile", "base", generation=generation)

        # An active slider and a local dropdown retain their directions.
        send(link, {"Page": None})
        send(link, {"Page": page("input", 13)})
        fence()
        key("Right", "Return", "Left")
        expect_page_field(link, 13, "repeat", "40", generation=generation)
        nav("b", "down", "a", "left", "down", "a")
        expect_page_field(link, 13, "profile", "1", generation=generation)
        nav("left", "up")
        assert read(link)["command"] == {"SettingsCategory": "display"}
        # The preview's focus cannot transfer to the previous category on reactivation.
        nav("right")
        fence()
        activate(False)
        activate(True)
        send(link, {"Page": page("input", 13)})
        nav("up")
        assert read(link)["command"] == {"SettingsCategory": "display"}

        # Display has no eager preview. Neither waiting for it nor entering
        # Input's populated preview may dispatch a field on the old page.
        send(link, {"Page": None})
        network = page("network", 14)
        network["settings"]["categories"] = [categories[0], ("display", []), categories[2]]
        send(link, {"Page": network})
        fence()
        nav("down")
        assert read(link)["command"] == {"SettingsCategory": "display"}
        nav("right", "a", "a", "b", "down")
        assert read(link)["command"] == {"SettingsCategory": "input"}
        nav("right", "a", "a")
        fence()
        send(link, {"Page": page("display", 15)})
        nav("a", "a")
        fence()
        confirmed = page("input", 16)
        confirmed["fields"] = [dict(label, key="input.confirmed")]
        send(link, {"Page": confirmed})
        send(link, {"Page": page("display", 15)})
        nav("a")
        expect_page_field(link, 16, "input.confirmed", generation=generation)

        # A wheel on the inactive rail must not move or dispatch the body.
        confirmed["revision"] = 17
        confirmed["settings"]["categories"] = categories + [
            (name, []) for name in ("audio", "power", "storage", "appearance", "capture", "developer")
        ]
        send(link, {"Page": confirmed})
        fence()
        rail, body = (0, 84, 400, 640), (420, 84, 1260, 640)
        xd("mousemove", 1, 1)
        before_rail, before_body = settled_content(rail), settled_content(body)
        xd("mousemove", 200, 310, "click", "--repeat", 4, 5, "mousemove", 1, 1)
        assert settled_content(rail) != before_rail
        assert settled_content(body) == before_body
        nav("a")
        expect_page_field(link, 17, "input.confirmed", generation=generation)

        deep = page("display", 18)
        deep.update(id="device.display", cursor="display.2", cursor_request=22)
        deep["settings_navigation"]["movement"] = "open"
        send(link, {"Page": deep})
        nav("a", "b", "b")
        expect("display", 18, 2)
        assert read(link)["command"] == "Back"
        print("Settings category preview, touch, separate scroll, restored focus and directional navigation passed")


def device_map_regions(size, device, face):
    # Only the outer regions move between screen sizes. Keep the reference
    # points inside each region, independent of individual key hit boxes.
    width, height = size
    unit = min(width / 960, height / 536)
    top = 60 * unit
    content = height - top - 54 * unit
    toolbar = 56 * unit
    inset = min(32 * unit, width * .038)
    gap = min(24 * unit, width * .04)
    stage = (width - 2 * inset - gap) * .638

    pocket = device == "PocketDs"
    top_view = face == "top"
    aspect = (.184 if pocket else .16) if top_view else (1.055 if pocket else .40)
    if device == "Ally" and not top_view:
        aspect = .43
    cropped = pocket and not top_view
    crop = .34 if cropped else 0
    figure_width = min(stage / (1.35 if cropped else 1),
                       (content - toolbar - 22 * unit) / (aspect * (1 - crop)))
    figure_height = figure_width * aspect
    figure_x = inset + (stage - figure_width) / 2
    figure_y = top + toolbar + (content - toolbar - figure_height * (1 + crop)) / 2
    if pocket and top_view:
        figure_y -= .23 * figure_height

    preview_x = inset + stage + gap
    return {
        "figure": (figure_x, figure_y, figure_width, figure_height),
        "preview": (preview_x, top + (content + toolbar) / 2, width - inset - preview_x, unit),
        "faces": (inset, top, unit, unit),
        "layer": (width - inset, top, unit, unit),
    }


def exercise_layout_library(app, out, tmp):
    # One management entry holds both the preset projection and its editor.
    with client(app, {"app": "layouts"}, tmp) as (link, win):
        revision = 0
        base = quick_page(1, 42, 40, 0, "layout.library", "")["Page"]
        row = dict(base["fields"][2], icon="", value="", control="Action")
        layer = dict(row, key="layout.layer", label="切换编辑层")
        back = dict(row, key="layout.back", label="返回", footer=dict(nav="b", emphasis="Normal", show_hint=False))
        names = ["自定义手柄 · 长名称与预设内容测试", "桌面键鼠", "Xbox 手柄"]
        keys = ["layout.preset." + str(i) for i in range(3)]
        parts = {"South": "回车", "East": "Esc", "West": "空格", "North": "Tab",
                 "Up": "↑", "Down": "↓", "Left": "←", "Right": "→",
                 "LeftStick": "鼠标中键", "RightStick": "暂停",
                 "LeftShoulder": "上一页", "RightShoulder": "下一页",
                 "LeftTrigger": "鼠标右键", "RightTrigger": "鼠标左键",
                 "Start": "开始", "Select": "选择", "BackLeft": "L", "BackRight": "R"}
        values = {"layout.button." + k: v for k, v in parts.items()}
        values.update({"layout.stick.left": "方向键", "layout.stick.right": "鼠标移动"})
        function = {"layout.button.Up": "主屏键盘", "layout.button.Down": "切换系统监视器",
                    "layout.button.South": "Esc", "layout.button.West": "禁用",
                    "layout.button.North": "Ctrl + Shift + Alt + Enter",
                    "layout.stick.right": "滚轮 · 18 格/秒"}
        geometry = dict(line.split("=", 1) for line in xd("getwindowgeometry", "--shell", win).splitlines())
        width, height = int(geometry["WIDTH"]), int(geometry["HEIGHT"])
        unit = min(width / 960, height / 536)

        def project(**changes):
            nonlocal revision
            revision += 1
            send(link, {"Page": dict(base, revision=revision, style="List", **changes)})

        def library(initial=False):
            previews = []
            fields = [dict(row, key="layout.defaults", label="默认设置", icon="settings",
                           detail="桌面键鼠 · 1200 px/s"), back,
                      dict(base["fields"][4], key="layout.assign", label="默认布局",
                           control={"Choice": dict(items=names, index=1)}),
                      dict(base["fields"][5], key="layout.link", label="左右摇杆联动"),
                      dict(base["fields"][0], key="layout.speed", label="左摇杆鼠标速度", icon=""),
                      dict(base["fields"][0], key="layout.right", label="右摇杆鼠标速度", icon="")]
            for i, name in enumerate(names):
                fields.append(dict(row, key=keys[i], label=name, control="Link", icon="gamepad" if i == 2 else "keyboard",
                                   section=["我的预设", "内置", ""][i]))
                assign = "" if i == 1 else f"layout.default.{i}"
                more = "" if i else "layout.more.0"
                if assign:
                    fields.append(dict(row, key=assign))
                if more:
                    fields.append(dict(row, key=more, control="Menu"))
                bindings = [dict(key=k, value=v, fn_value=None if initial else function.get(k))
                            for k, v in values.items()]
                if i == 0:
                    next(b for b in bindings if b["key"] == "layout.button.South").update(
                        value="Ctrl + Shift + Alt + PageDown", fn_value="切换到名称很长的应用" * 4)
                previews.append(dict(key=keys[i], set_default=assign, more=more, bindings=bindings))
            project(title="按键布局管理", fields=fields, cursor=keys[1] if initial else "",
                    layout_library=dict(device=device, defaults="layout.defaults",
                                        presets=previews))

        def editor(fn=False):
            fields = [dict(row, key="layout.options", label="布局选项", control="Link"), layer,
                      dict(row, key="layout.save", label="保存", footer=dict(nav="y", emphasis="Primary"))]
            fields.extend(dict(row, key=k, value=function.get(k, v) if fn else v, control="Link")
                          for k, v in values.items())
            items = [dict(key=k, reset="", other=v if fn else function.get(k, v), inherited=k not in function)
                     for k, v in values.items()]
            project(title="桌面键鼠 · 副本", id="layout.editor", fields=fields,
                    device_map=dict(device=device, fn_layer=fn, items=items))

        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def snap(name):
            time.sleep(.2)
            return screenshot(out, f"presets-{device}-{theme}-{name}")

        def fence():
            send(link, {"Ping": revision})
            request = read(link)["command"]
            assert request == {"Pong": revision}, request

        for device in ("PocketDs", "Odin3"):
            for theme in ("dark", "light"):
                send(link, {"Theme": dict(light=theme == "light", accent=3)})
                library(initial=True)
                fence()
                front = snap("base")
                nav("x", "y", "rb")
                xd("mousemove", "--window", win, width - round(84 * unit), round(88 * unit), "click", 1)
                fence()
                library()
                both = snap("both")
                # No moving or resizing the machine to accommodate longer rows.
                bottom = round((350 if device == "PocketDs" else 286) * unit)
                box = (round(width * .43), round(unit * 119), round(width * .89), bottom)
                assert front.crop(box).tobytes() == both.crop(box).tobytes()
                rows = (round(width * .4), bottom, width, round(height * .88))
                assert front.crop(rows).tobytes() != both.crop(rows).tobytes()
                nav("a")
                expect_page_field(link, revision, keys[1])
                editor()
                nav("a", "x", "y", "rb", "lb", "b")
                assert read(link)["command"] == "Back"
                library()
                fence()
                time.sleep(.35)
                nav("a")
                expect_page_field(link, revision, keys[1])
                editor()
                fence()
                time.sleep(.10)
                ImageGrab.grab().convert("RGB").save(out / f"presets-{device}-{theme}-opening.png")
                snap("editor")
                nav("lt")
                expect_page_field(link, revision, "layout.options")
                nav("rb")
                expect_page_field(link, revision, "layout.layer")
                editor(fn=True)
                snap("editor-fn")
                nav("a", "b")
                expect_page_field(link, revision, "layout.button.South")
                assert read(link)["command"] == "Back"
                library()
                fence()
                time.sleep(.10)
                ImageGrab.grab().convert("RGB").save(out / f"presets-{device}-{theme}-closing.png")
                snap("return")
                nav("up", "y", "x", "a")
                for field in ("layout.more.0", "layout.default.0", keys[0]):
                    expect_page_field(link, revision, field)
                snap("custom")
                xd("mousemove", "--window", win, round(width * .17), round(99 * unit), "click", 1)
                snap("defaults")
                key("Right", "Return", "Down", "Return")
                expect_page_field(link, revision, "layout.assign", "2")
                # Header Back must return from the defaults controls to the
                # rail, and only a second Back may leave the library.
                xd("mousemove", "--window", win, round(63 * unit), round(30 * unit), "click", 1)
                fence()
                nav("down", "down")
                fence()
        send(link, {"Theme": dict(reduced=True)})
        nav("a")
        expect_page_field(link, revision, keys[1])
        editor()
        nav("a", "lb", "b")
        expect_page_field(link, revision, "layout.button.South")
        assert read(link)["command"] == "Back"
        library()
        nav("a")
        expect_page_field(link, revision, keys[1])
        editor()
        nav("a")
        expect_page_field(link, revision, "layout.button.LeftTrigger")
        print("Dual-output previews, defaults, reversal, editor layer and view retention passed")


def exercise_device_map(app, out, tmp, role):
    with client(app, role, tmp) as (link, win):
        page = quick_page(40, 60, 40, 0, "layout.editor", "")["Page"]
        row = dict(page["fields"][2], icon="", value="", control="Action")
        page.update(style="List", title="VN 阅读", fields=[
            dict(row, key="layout.options", label="布局选项", control="Link"), dict(row, key="layout.layer"),
            dict(row, key="layout.save", label="保存", footer=dict(nav="y", emphasis="Primary")),
        ])
        items = []
        for part in ("South East North West Up Down Left Right LeftStick RightStick Select Start "
                     "LeftTrigger RightTrigger LeftShoulder RightShoulder BackLeft BackRight "
                     "Share Dots Extra").split():
            key = "layout.button." + part
            reset = "layout.reset." + part if part == "South" else ""
            page["fields"].append(dict(row, key=key, label=part, value="Enter"))
            if reset:
                page["fields"].append(dict(row, key=reset))
            items.append(dict(key=key, reset=reset, other="Enter", inherited=True))
        for side in ("left", "right"):
            key = "layout.stick." + side
            page["fields"].append(dict(row, key=key, label="摇杆", value="鼠标"))
            items.append(dict(key=key, reset="", other="鼠标", inherited=True))
        page.update(device_map=dict(device="PocketDs", fn_layer=False, items=items))

        def nav(*keys):
            for k in keys:
                send(link, {"Navigate": k})

        def expect(field):
            expect_page_field(link, page["revision"], "layout." + field)

        def snap(name):
            time.sleep(.21)
            if role == {"app": "layouts"}:
                screenshot(out, "map-" + name)

        geometry = dict(line.split("=", 1) for line in xd("getwindowgeometry", "--shell", win).splitlines())
        size = (int(geometry["WIDTH"]), int(geometry["HEIGHT"]))
        device, face = "PocketDs", "front"

        def pointer(region, x, y, action="click"):
            # The original 1280×720 clicks were recorded on 1152×648 screenshots.
            ref_x, ref_y, ref_w, ref_h = device_map_regions((1280, 720), device, face)[region]
            left, top, width, height = device_map_regions(size, device, face)[region]
            px = round(left + (x / .9 - ref_x) * width / ref_w)
            py = round(top + (y / .9 - ref_y) * height / ref_h)
            assert 0 <= px < size[0] and 0 <= py < size[1], (size, region, x, y, px, py)
            xd("mousemove", "--window", win, px, py, action, 1)

        send(link, {"Page": page})
        snap("ds")
        pointer("preview", 900, 458.1, "mousedown")
        nav("lb", "lb")
        time.sleep(.15)
        xd("mouseup", 1)
        time.sleep(.12)
        send(link, {"Ping": 77})
        assert read(link)["command"] == {"Pong": 77}, "held map action survived a view change"

        pointer("figure", 193, 467)  # Home
        pointer("figure", 551, 467)  # sidebar
        pointer("figure", 424, 516)  # power
        pointer("figure", 486, 516)  # volume
        pointer("layer", 923, 106)  # left end is the active base layer, not a cycle action
        pointer("preview", 910, 458)
        expect("button.South")
        pointer("preview", 910, 518)
        expect("reset.South")
        for x, y, part in [(81, 485, "Select"), (664, 485, "Start"),
                           (272, 327, "LeftStick"), (473, 406, "RightStick"),
                           (260, 464, "Share"), (349, 464, "Dots"),
                           (437, 464, "Extra"), (264, 516, "Dots")]:
            pointer("figure", x, y)
            expect("button." + part)
        snap("ds-callout")
        if role == {"app": "layouts"}:
            # Two layout tasks share the same window, device and page id.
            # Only the first has selected Dots. Its selection must survive B.
            first = management_tasks[link]
            other = management_task()
            for generation, task, selected in ((2, other, "South"), (3, first, "Dots")):
                send(link, {"SuspendPage": dict(revision=page["revision"])})
                page["revision"] += 1
                activate_client(link, task, generation, page=page)
                nav("a")
                expect("button." + selected)
        pointer("layer", 1018, 105)  # Fn
        expect("layer")
        pointer("layer", 1084, 105)  # right-hand RB cycles layers
        expect("layer")
        pointer("faces", 209, 104)
        face = "top"
        time.sleep(.14)
        pointer("figure", 154, 433)
        expect("button.BackLeft")
        pointer("figure", 589, 433)
        expect("button.BackRight")
        page["revision"] += 1
        send(link, {"Page": dict(page, note="RC 已占用，方向指令不可用")})
        snap("ds-direction-conflict")
        nav("a")
        expect("button.BackRight")
        pointer("figure", 84, 296)
        expect("button.LeftTrigger")
        pointer("faces", 68, 106)  # LB cycles back to front, with last selection
        face = "front"
        time.sleep(.15)
        nav("a")
        expect("button.Dots")
        pointer("figure", 569, 351)
        expect("button.South")
        nav("a", "x", "rb", "lt", "y")
        for action in ("button.South", "reset.South", "layer", "options", "save"):
            expect(action)
        nav("lb")
        snap("ds-top")
        nav("x", "a", "lb", "a")
        expect("button.LeftTrigger")
        expect("button.South")
        send(link, {"Theme": dict(light=True, accent=4)})
        snap("ds-light")
        send(link, {"Theme": dict(light=False, accent=0)})
        page["revision"] += 1
        device, face = "Odin3", "front"
        page["device_map"].update(device=device, fn_layer=True)
        send(link, {"Page": page})
        snap("odin")
        pointer("figure", 143, 455)  # Home
        pointer("figure", 601, 455)  # sidebar
        for x, y, part in [(143, 258, "Select"), (515, 206, "Start"),
                           (228, 302, "LeftStick"), (508, 395, "RightStick"),
                           (117, 375, "Up"), (637, 327, "South")]:
            pointer("figure", x, y)
            expect("button." + part)
        pointer("faces", 295, 105)
        nav("a")
        expect("button.BackRight")
        pointer("faces", 128, 105)
        pointer("layer", 1018, 105)  # active Fn
        pointer("layer", 1084, 105)  # RB still cycles when Fn is active
        expect("layer")
        pointer("layer", 938, 105)  # base
        expect("layer")
        nav("lb")
        face = "top"
        snap("odin-top")
        pointer("figure", 440, 380)  # volume
        pointer("figure", 510, 380)  # power
        pointer("figure", 107, 334)
        expect("button.LeftTrigger")
        nav("lb")
        face = "rear"
        snap("odin-rear")
        page["revision"] += 1
        send(link, {"Page": dict(page, note="方向键用作 Fn，方向指令不可用")})
        snap("odin-direction-conflict")
        pointer("figure", 508, 379)
        expect("button.BackLeft")
        pointer("figure", 154, 379)
        expect("button.BackRight")
        nav("a", "lb", "a")
        expect("button.BackRight")
        expect("button.South")
        page["revision"] += 1
        device, face = "Ally", "front"
        page["device_map"].update(device=device, fn_layer=False)
        send(link, {"Page": page})
        snap("ally")

        def hit(x, y):
            left, top, width, height = device_map_regions(size, device, face)["figure"]
            xd("mousemove", "--window", win, round(left + x * width), round(top + y * height), "click", 1)

        for x in (.178, .822):
            hit(x, .302)  # protected system controls
        hit(.911, .414)
        expect("button.South")
        hit(.285, .517)
        expect("button.LeftStick")
        nav("lb")
        face = "top"
        snap("ally-top")
        hit(.622, .68)
        hit(.755, .68)
        hit(.106, .244)
        expect("button.LeftTrigger")
        nav("lb")
        face = "rear"
        snap("ally-rear")
        hit(.174, .567)
        expect("button.BackRight")
        hit(.826, .567)
        expect("button.BackLeft")
        send(link, {"Theme": dict(light=True, accent=4)})
        nav("lb")
        snap("ally-light")
        if role == {"app": "layouts"}:
            # A one-layer key picker uses the same diagram without layout editing actions.
            allowed = {"layout.button." + name for name in ("South", "North", "Up", "Down", "LeftShoulder")}
            page.update(id="layout.shortcut.key", title="选择按键", revision=page["revision"] + 1,
                        fields=[dict(f, value="未分配") for f in page["fields"] if f["key"] in allowed])
            page["device_map"].update(device="PocketDs", fn_layer=True,
                                      items=[dict(item, reset="", inherited=False)
                                             for item in items if item["key"] in allowed])
            send(link, {"Page": page})
            device, face = "PocketDs", "front"
            snap("shortcut-key")
            pointer("figure", 569, 351)
            expect("button.South")
            nav("lt", "rb", "x", "lb", "a")
            expect("button.LeftShoulder")
            nav("lb", "a")
            expect("button.South")
        print(role, "device views, layers, guarded system keys and reset shortcuts passed")



def exercise_direction_editor(app, out, tmp):
    """Drive the shared instruction rows, action picker and sampling controls."""
    with client(app, {"app": "layouts"}, tmp) as (link, win):
        base = quick_page(81, 60, 40, 0, "layout.instruction", "")["Page"]
        row = dict(base["fields"][2], icon="", value="", control="Action")
        geometry = dict(line.split("=", 1) for line in xd("getwindowgeometry", "--shell", win).splitlines())
        width, height = int(geometry["WIDTH"]), int(geometry["HEIGHT"])
        scale = min(width / 960, height / 536)

        def field(name, label, **extra):
            return dict(row, key="layout." + name, label=label, **extra)

        def show(page_id, title, note, items, cancel="取消"):
            base["revision"] += 1
            back = field("back", cancel, footer=dict(nav="b", emphasis="Normal", show_hint=False))
            send(link, {"Page": dict(base, id="layout." + page_id, title=title, style="List", note=note,
                                     fields=items + [back])})
            browse_applied(link)
            time.sleep(.16)

        def click(x, y):
            xd("mousemove", "--window", win, round(x * scale), round(y * scale), "click", 1)

        def expect(name):
            expect_page_field(link, base["revision"], "layout." + name)

        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        for theme in ("dark", "light"):
            send(link, {"Theme": dict(light=theme == "light", quiet=True, reduced=True)})
            actions = [field("instruction.target", "操作", value="切换应用 · Steam")]
            actions += [field("instruction." + name, arrow, inline=i > 0)
                        for i, (name, arrow) in enumerate(zip(["Left", "Up", "Down", "Right"], "←↑↓→"))]
            actions += [field("instruction.record", "用十字键录制"),
                        field("instruction.delete", "删除指令", danger=True),
                        field("instruction.undo", "撤回一步", footer=dict(nav="x", emphasis="Normal")),
                        field("instruction.apply", "完成", footer=dict(nav="y", emphasis="Primary"))]
            show("instruction", "编辑指令", "↓  →  ↓   ·   3 / 6 步", actions)
            screenshot(out, "instruction-" + theme)
            click(144, 186)
            expect("instruction.Left")
            key("Right", "Return")
            expect("instruction.Up")
            nav("right", "a", "x", "y")
            for name in ("Down", "undo", "apply"):
                expect("instruction." + name)
            targets = ["Switcher", "Previous", "ToggleKeyboard", "Mute", "DoNotDisturb", "Home", "SwitchApplication"]
            labels = ["多任务", "上一个应用", "主屏键盘", "切换静音", "免打扰", "返回主页", "切换应用"]
            show("binding", "选择操作", "",
                 [field("binding.system." + name, label, inline=i not in (0, 3), value="selected" if i == 0 else "")
                  for i, (name, label) in enumerate(zip(targets, labels))], "返回")
            click(800, 140)
            expect("binding.system.SwitchApplication")
            show("recording", "录制方向", "↓  →  ↓   ·   3 / 6 步", [field("recording.finish", "完成录制")])
            screenshot(out, "recording-" + theme)
            click(100, 125)
            expect("recording.finish")
            click(60, 30)
            expect("back")
        print("Instruction editing, picker, keyboard, pointer and recording controls passed")


def exercise_binding_picker(app, out, tmp, role):
    with client(app, role, tmp) as (link, win):
        prefix = "layout.binding."
        base = quick_page(71, 60, 40, 0, "layout.binding", "")["Page"]
        template = dict(base["fields"][2], icon="", value="", control="Action")
        names = {"mouse": "鼠标", "main": "键盘主区", "function": "键盘功能区", "system": "系统功能"}
        revision = 70
        ping = 90

        def field(name, label, **options):
            return dict(template, key=prefix + name, label=label, **options)

        def row(category, keys, labels=None):
            if labels is None:
                labels = keys
            return [field(f"{category}.{key}", label, inline=i > 0)
                    for i, (key, label) in enumerate(zip(keys, labels))]

        def fence():
            nonlocal ping
            ping += 1
            send(link, {"Ping": ping})
            assert read(link)["command"] == {"Pong": ping}

        def nav(*keys):
            for value in keys:
                send(link, {"Navigate": value})

        def expect(name, value=""):
            expect_page_field(link, revision, prefix + name, value)

        def show(tab, fields, cursor="", selected="", mixed=False):
            nonlocal revision
            revision += 1
            utilities = [field("inherit", "继承 Enter"), field("disable", "禁用", inline=True)]
            tabs = []
            footer = []
            categories = dict(gamepad="手柄", **names) if mixed else names
            if tab in categories:
                utilities += [dict(field("keys", "按键或组合键", inline=True), value="Ctrl+S",
                                   detail="例如 Enter、Ctrl+Shift+S", control={"Text": dict(secret=False, limit=100)}),
                              field("group", "整组设置", inline=True, control="Menu")]
                tabs = [dict(field("tab." + name, label, inline=i > 0), value="selected" if name == tab else "")
                        for i, (name, label) in enumerate(categories.items())]
                footer = [field("prev", "上一个分类", footer=dict(nav="lb", emphasis="Normal")),
                          field("next", "下一个分类", footer=dict(nav="rb", emphasis="Normal"))]
            current = "Ctrl+S"
            for i, item in enumerate(fields):
                if item["key"] == prefix + selected:
                    current = item["label"]
                    fields[i] = dict(item, value="selected")
            send(link, {"Page": dict(base, revision=revision, title="A 的绑定", style="List",
                                     cursor=prefix + cursor if cursor else "", note="Fn 层 · 当前：" + current,
                                     fields=utilities + tabs + fields + footer)})
            fence()
            time.sleep(.16)
            if role == {"app": "layouts"}:
                xd("mousemove", 0, 0)
                screenshot(out, "binding-" + ("mixed-" if mixed else "") + tab)

        def click(x_offset, y):
            dimensions = [int(value.split("=")[1]) for value in xd("getwindowgeometry", "--shell", win).splitlines()
                          if value.startswith(("WIDTH=", "HEIGHT="))]
            width, height = dimensions
            scale = min(width / 960, height / 536)
            xd("mousemove", round(width / 2 + x_offset * scale), round(y * scale), "click", 1)

        mouse = (row("mouse", ["Left", "Middle", "Right"], ["左键", "中键", "右键"])
                 + [field("scroll.up", "滚轮上", inline=True), field("mouse.Forward", "前进侧键"),
                    field("scroll.left", "滚轮左", inline=True), field("scroll.right", "滚轮右", inline=True),
                    field("mouse.Back", "后退侧键"), field("scroll.down", "滚轮下", inline=True)])
        show("mouse", mouse)
        nav("left", "a")
        expect("mouse.Left")
        nav("right", "a", "right", "a", "right", "a")
        expect("mouse.Middle")
        expect("mouse.Right")
        expect("scroll.up")
        click(-107, 243)
        expect("mouse.Middle")
        nav("down", "a", "down", "a", "right", "a")
        expect("mouse.Forward")
        expect("mouse.Back")
        expect("scroll.down")
        click(63, 303)
        expect("scroll.left")
        nav("right", "a", "down", "a")
        expect("scroll.right")
        expect("scroll.down")
        nav("rb")
        expect("next")

        main = (row("key", ["Grave", *[f"Num{x}" for x in "1234567890"], "Minus", "Equal", "Backspace"],
                    ["`", *"1234567890", "-", "=", "⌫"])
                + row("key", ["Tab", *"QWERTYUIOP", "LeftBracket", "RightBracket", "Backslash"],
                      ["Tab", *"QWERTYUIOP", "[", "]", "\\"])
                + row("key", [*"ASDFGHJKL", "Semicolon", "Apostrophe", "Enter"], [*"ASDFGHJKL", ";", "'", "Enter"])
                + row("key", ["Shift", *"ZXCVBNM", "Comma", "Period", "Slash", "RightShift"],
                      ["Shift", *"ZXCVBNM", ",", ".", "/", "⇧ R"])
                + row("key", ["Control", "Super", "Alt", "Space", "RightAlt", "RightControl"],
                      ["Ctrl", "Super", "Alt", "Space", "Alt R", "Ctrl R"]))
        show("main", main, cursor="key.Backspace")
        nav("down", "a", "down", "a", "down", "a", "down", "a")
        for target in ("Backslash", "Enter", "RightShift", "RightControl"):
            expect("key." + target)
        click(-10, 435)
        expect("key.Space")
        key("e")
        expect("next")

        function = (row("key", ["Escape", *[f"F{i}" for i in range(1, 13)]], ["Esc", *[f"F{i}" for i in range(1, 13)]])
                    + row("key", ["Insert", "Home", "PageUp", "Up"], ["Insert", "Home", "PgUp", "↑"])
                    + row("key", ["Delete", "End", "PageDown", "Menu", "Left", "Down", "Right"],
                          ["Delete", "End", "PgDn", "Menu", "←", "↓", "→"]))
        show("function", function, cursor="key.PageUp")
        nav("down", "a", "right", "right", "right", "up", "a")
        expect("key.PageDown")
        expect("key.Up")
        key("q")
        expect("prev")
        click(240, 181)
        expect("tab.system")

        system = (row("system", ["VolumeUp", "VolumeDown", "Mute"], ["音量提高", "音量降低", "静音"])
                  + row("system", ["BrightnessUp", "BrightnessDown", "DoNotDisturb"], ["亮度提高", "亮度降低", "免打扰"])
                  + row("system", ["Home", "Previous", "Switcher", "Sidebar", "PowerMenu"],
                        ["主页", "上一应用", "后台", "侧栏", "电源菜单"])
                  + row("system", ["ToggleKeyboard", "Screenshot", "SwitchApplication"],
                        ["显示或收起主屏键盘", "截图", "切换应用"]))
        system[-1]["control"] = "Link"
        show("system", system)
        nav("right", "right", "down", "a")
        expect("system.DoNotDisturb")
        nav("down", "down", "right", "a")
        expect("system.SwitchApplication")
        click(-330, 119)
        expect("inherit")
        click(-110, 119)
        expect("disable")
        click(330, 119)
        expect("group")

        def group_menu():
            nonlocal revision
            revision += 1
            fields = [dict(template, key="layout.group." + key, label=label)
                      for key, label in (("arrows", "方向键"), ("scroll", "滚轮"),
                                         ("disable", "禁用"), ("custom", "自定义"))]
            fields[-1]["value"] = "当前"
            fields.append(dict(template, key="layout.back", label="返回",
                               footer=dict(nav="b", emphasis="Normal")))
            send(link, {"Page": dict(base, revision=revision, id="layout.group", style="Menu",
                                     title="ABXY整组设置 · Fn 层", cursor="layout.group.custom",
                                     fields=fields)})
            fence()
            time.sleep(.22)

        group_menu()
        screenshot(out, "binding-menu-" + ("shell" if role == "shell" else "layouts"))
        nav("lb", "rb", "up", "a")
        expect_page_field(link, revision, "layout.group.disable")
        show("system", system)
        nav("a")
        expect("group")
        group_menu()
        # The underlying tab is outside the dialog. It can only dismiss the menu.
        click(240, 181)
        expect_page_field(link, revision, "layout.back")
        show("system", system)
        click(110, 119)
        time.sleep(.25)
        if role == {"app": "layouts"}:
            key("ctrl+a")
            xd("type", "Ctrl+Shift+S")
            key("Return")
            expect("keys", "Ctrl+Shift+S")
        else:
            # A stale binding picker cannot create a text editor in the
            # sidebar. Clicking that row leaves Back at the page level.
            fence()
        nav("b")
        assert read(link)["command"] == "Back"

        xbox = (row("pad", ["LeftTrigger", "LeftShoulder", "RightShoulder", "RightTrigger"], ["LT", "LB", "RB", "RT"])
               + row("pad", ["Up", "North"], ["↑", "Y"])
               + row("pad", ["Left", "Down", "Right", "West", "South", "East"], ["←", "↓", "→", "X", "A", "B"])
               + row("pad", ["LeftStick", "Select", "Start", "RightStick"], ["LS", "View", "Menu", "RS"]))
        show("gamepad", xbox + row("pad", ["BackLeft", "BackRight"], ["左背键", "右背键"]),
             selected="pad.LeftTrigger")
        nav("lb", "rb")
        fence()
        nav("right", "right", "a", "down", "a", "down", "a")
        expect("pad.RightShoulder")
        expect("pad.North")
        expect("pad.South")
        nav("down", "down", "a", "left", "a")
        expect("pad.BackRight")
        expect("pad.BackLeft")

        show("gamepad", xbox, cursor="pad.LeftTrigger", mixed=True)
        nav("right", "a")
        expect("pad.LeftShoulder")
        click(240, 243)
        expect("pad.RightShoulder")
        nav("rb")
        expect("next")
        show("mouse", mouse, mixed=True)
        nav("lb")
        expect("prev")
        click(-256, 181)
        expect("tab.gamepad")
        if role == {"app": "layouts"}:
            # A rescan can insert an application before the visible page. The
            # service freezes its order while refreshing names and availability.
            rows = [dict(template, key=f"layout.app.{i}.desktop", label=f"App {i}")
                    for i in range(48)]
            picker = dict(base, id="layout.applications", style="List", title="选择应用",
                          cursor=rows[0]["key"], fields=rows)
            revision += 1
            send(link, {"Page": dict(picker, revision=revision)})
            nav(*(["down"] * 47))
            fence()
            revision += 1
            rows[1].update(disabled=True, detail="暂不可用")
            rows[47].update(label="App forty-seven")
            send(link, {"Page": dict(picker, revision=revision)})
            nav("a")
            expect_page_field(link, revision, rows[47]["key"])
        print(role, "binding tabs, physical rows, group entry and combo editing passed")


def exercise_card_return(app, role, out, tmp):
    with client(app, role, tmp) as (link, win):
        link.settimeout(4)
        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def expect(command):
            actual = read(link)["command"]
            assert actual == command, (role, command, actual)

        def idle():
            send(link, {"Ping": 51})
            expect({"Pong": 51})

        nested = role == "switcher"
        if not nested:
            activate_client(link, role, 2, active=False)
            send(link, {"TouchKeyboard": {"token": 53}})
            time.sleep(.28)
            send(link, "KeyboardBackdrop")
        active = dict(generation=3, active=True, visible=True, sidebar=nested, task=role)
        send(link, {"Activation": active})
        send(link, {"Tabs": {"tab": "controls"}})
        sample = quick_page(1, 45, 50, 0, "rail.controls", "")["Page"]
        label = sample["fields"][2]
        hud = dict(label, key="quick.hud", label="性能浮层", icon="gamepad",
                   control={"Toggle": False}, value="关", details="hud", span=1)
        grid = dict(sample, style="ControlCenter", fields=[hud])
        detail = dict(sample, id="controls.hud", revision=2, style="ControlDetail",
                      fields=[hud, dict(label, key="settings", label="设置", icon="", value="", control="Action")])
        power = dict(sample, id="power", revision=3, style="Dialog",
                     fields=[dict(label, key="sleep", label="睡眠")])
        send(link, {"Page": grid})
        time.sleep(.38)
        xd("mousemove", 930, 110)
        nav("a")
        expect({"Details": dict(revision=1, key="quick.hud")})
        send(link, {"Page": detail})
        idle()
        # A moving title must reject taps and drags across its underlying card.
        time.sleep(.05)
        xd("mousedown", 1, "mouseup", 1, "mousedown", 1, "mousemove", 1025, 120)
        time.sleep(.24)
        xd("mouseup", 1)
        idle()
        xd("mousemove", 930, 110, "click", 1)
        expect_page_field(link, 2, "quick.hud", "true")
        xd("mousemove", 786, 660, "click", 1)
        expect({"Open": "Power"})
        send(link, {"Page": power})
        send(link, {"Page": dict(power, id="power.confirm", revision=4)})
        nav("b")
        expect("Back")
        send(link, {"Page": power})
        nav("b")
        expect("Back")
        send(link, {"Page": dict(detail, revision=5)})
        time.sleep(.25)
        screenshot(out, role + "-power-return")
        nav("a")
        expect({"Open": "Power"})

        # Closing this host during the dialog must forget Power. With every
        # tile hidden the remaining brightness slider still accepts A/Right.
        send(link, {"Page": power})
        send(link, {"Activation": dict(active, generation=4, active=False, sidebar=False)})
        send(link, {"Activation": dict(active, generation=5)})
        send(link, {"Tabs": {"tab": "controls"}})
        send(link, {"Page": dict(grid, revision=6, fields=[dict(sample["fields"][1], span=2)])})
        nav("a", "right")
        expect_page_field(link, 6, "brightness", "46", generation=5)
        idle()
        print(role, "moving card, nested Power return and reactivation passed")


def exercise_control_center(app, out, tmp):
    for role in ("shell", "switcher"):
        exercise_card_return(app.with_name("wdeck-" + role), role, out, tmp)

    def card_corners(frame, right):
        # The 12-unit card and its 4-unit outset must share a corner centre.
        # Six units along each axis lands on the 16-unit ring, in the gap
        # for the smaller radius used by compact slider rows.
        unit = min(frame.width / 960, frame.height / 536)
        def pixel(x, y):
            return frame.getpixel((int(x * unit), int(y * unit)))
        edge = pixel(665, 51)
        assert edge[1] > 200, edge
        for x in (631 + 6, right - 6):
            for y in (50 + 6, 118 - 6):
                corner = pixel(x, y)
                assert max(abs(a-b) for a, b in zip(edge, corner)) < 30, (x, y, edge, corner)

    with client(app, "shell", tmp) as (link, win):
        sample = quick_page(1, 45, 50, 0, "rail.controls", "")["Page"]
        label = sample["fields"][2]
        cards = [
            ("quick.wifi", "Wi-Fi", "wifi", True, "wifi"),
            ("quick.bluetooth", "蓝牙", "bluetooth", False, "bluetooth"),
            ("quiet", "免打扰", "bell", False, ""),
            ("quick.mute", "静音", "volume", False, "audio"),
            ("quick.light", "浅色模式", "palette", False, ""),
            ("reduced", "减少动态效果", "quick", False, ""),
            ("quick.auto_keyboard", "自动弹出键盘", "edit", True, ""),
            ("quick.hud", "性能浮层", "gamepad", False, "hud"),
        ]
        fields = [dict(label, key=key, label=title, icon=icon, details=details, span=1,
                       control={"Toggle": on}, value="已开启" if on else "已关闭")
                  for key, title, icon, on, details in cards]
        fields += [dict(field, span=2) for field in reversed(sample["fields"][:2])]
        page = dict(sample, style="ControlCenter", title="控制中心", fields=fields)
        send(link, {"Page": page})
        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def idle(n):
            send(link, {"Ping": n})
            assert read(link)["command"] == {"Pong": n}

        nav("y", "y")
        wifi_toggle = {"Field": {"revision": 1, "key": "quick.wifi", "value": "false"}}
        assert read(link)["command"] == wifi_toggle
        idle(10)  # A held controller shortcut cannot toggle twice.
        time.sleep(.24)
        # The grid shows A then Y. Touch Y even just after a controller press.
        xd("mousemove", 980, 685, "click", 1)
        assert read(link)["command"] == wifi_toggle
        # Both cards show the same label. A changed focus invalidates the press.
        xd("mousemove", 980, 685, "mousedown", 1)
        time.sleep(.05)
        nav("right")
        idle(11)
        xd("mouseup", 1)
        time.sleep(.04)
        idle(12)
        nav("left")
        fields[0] = dict(fields[0], disabled=True, unavailable="正在应用…")
        send(link, {"Page": dict(page, revision=2)})
        nav("a")
        idle(1)
        time.sleep(.22)
        grid = screenshot(out, "control-center")
        card_corners(grid, 791)
        # A disabled card has no operation. No stray back prompt or touch target.
        assert grid.crop((845, 663, 1025, 705)).getcolors(1), "unexpected grid footer hint"
        xd("mousemove", 865, 685, "click", 1)
        idle(101)
        nav("right", "a")
        assert read(link)["command"] == {"Details": {"revision": 2, "key": "quick.bluetooth"}}
        rows = [dict(label, key=f"device.bt.device.{i}", label=f"耳机 {i}", control="Action")
                for i in range(24)]
        details = dict(sample, id="device.bluetooth", revision=3, style="ControlDetail",
                       fields=[fields[1], *rows])
        send(link, {"Page": details})
        nav("down", "a")
        assert read(link)["command"] == {"Field": {"revision": 3, "key": rows[0]["key"], "value": ""}}
        nav("up", "y")
        bt_toggle = {"Field": {"revision": 3, "key": "quick.bluetooth", "value": "true"}}
        assert read(link)["command"] == bt_toggle
        # The expanded title shows Y then B. Its Y must still target the header.
        time.sleep(.06)
        xd("mousemove", 865, 685, "click", 1)
        assert read(link)["command"] == bt_toggle
        time.sleep(.12)
        card_corners(screenshot(out, "control-center-header"), 952)
        nav(*(["down"] * len(rows)), "a")
        assert read(link)["command"] == {"Field": {"revision": 3, "key": rows[-1]["key"], "value": ""}}
        time.sleep(.27)
        screenshot(out, "control-center-expanded")
        # The title stays fixed while only the inner list scrolls.
        xd("mousemove", 954, 120, "click", 1)
        assert read(link)["command"] == {"Field": {"revision": 3, "key": "quick.bluetooth", "value": "true"}}
        cancel = dict(label, key="cancel", label="取消", control="Action", footer=dict(nav="b", emphasis="Normal"))
        confirm = dict(label, key="yes", label="确定", control="Action", footer=dict(nav="y", emphasis="Warning"))
        # A menu also has a clickable Y footer. It must never acquire the
        # physical shortcut's exception to the new warning's 450 ms guard.
        send(link, {"Page": dict(sample, id="menu.warning", style="Menu", revision=30,
                                  fields=[rows[0], cancel, confirm])})
        idle(13)
        time.sleep(.06)
        xd("mousemove", 170, 685, "click", 1)
        idle(14)
        time.sleep(.46)
        xd("mousemove", 170, 685, "click", 1)
        assert read(link)["command"] == {"Field": {"revision": 30, "key": "yes", "value": ""}}
        send(link, {"Page": dict(sample, id="confirm.quick.bluetooth", style="Confirm", revision=4,
                                  fields=[cancel, confirm])})
        nav("b")
        assert read(link)["command"] == {"Field": {"revision": 4, "key": "cancel", "value": ""}}
        send(link, {"Page": details})
        nav("b")
        assert read(link)["command"] == "Back"
        send(link, {"Page": dict(page, revision=4)})
        # B then A may immediately reverse the motion with the controller.
        nav("a")
        assert read(link)["command"] == {"Details": {"revision": 4, "key": "quick.bluetooth"}}
        send(link, {"Page": details})
        time.sleep(.26)
        nav("b")
        assert read(link)["command"] == "Back"
        send(link, {"Page": dict(page, revision=4)})
        idle(15)
        # Press the second row while it is still covered by the outgoing detail.
        # Releasing after the grid settles must neither toggle nor dismiss.
        time.sleep(.1)
        xd("mousemove", 1190, 210, "mousedown", 1)
        time.sleep(.22)
        xd("mouseup", 1)
        time.sleep(.04)
        idle(16)
        xd("click", 1)
        assert read(link)["command"] == {"Field": {"revision": 4, "key": "quick.mute", "value": "true"}}
        nav("up", "b")
        assert read(link)["command"] == "Back"
        send(link, {"Page": None})
        for active in (False, True):
            send(link, {"Activation": dict(generation=1, active=active, visible=active, task="shell")})
        send(link, {"Tabs": {"tab": "controls"}})
        send(link, {"Page": dict(page, revision=4)})
        nav("y")
        assert read(link)["command"] == {"Field": {"revision": 4, "key": "quick.bluetooth", "value": "true"}}
        # Even a temporarily disabled first cell is a real grid neighbor.
        nav("left", "right", "a")
        assert read(link)["command"] == {"Details": {"revision": 4, "key": "quick.bluetooth"}}
        nav("left", "left", "down")
        assert read(link)["command"] == {"Shelf": {"tab": "system"}}
        nav("up")
        assert read(link)["command"] == {"Shelf": {"tab": "controls"}}
        fields[0] = dict(fields[0], disabled=False, unavailable="")
        send(link, {"Page": dict(page, revision=5)})
        time.sleep(.25)
        xd("mousemove", 954, 120, "mousedown", 1, "mousemove", 1025, 120, "mouseup", 1)
        xd("mousemove", 1025, 120, "mousedown", 1, "mousemove", 954, 120, "mouseup", 1)
        idle(2)
        xd("mousemove", 1025, 120, "mousedown", 1)
        time.sleep(.07)
        send(link, {"Page": dict(page, revision=6)})
        idle(3)
        xd("mouseup", 1)
        idle(4)
        xd("mousemove", 954, 120, "click", 1)
        assert read(link)["command"] == {"Field": {"revision": 6, "key": "quick.wifi", "value": "false"}}
        xd("mousemove", 1025, 120, "click", 1)
        assert read(link)["command"] == {"Details": {"revision": 6, "key": "quick.wifi"}}
        nav("down", "a")
        assert read(link)["command"] == {"Field": {"revision": 6, "key": "quiet", "value": "true"}}

        # Select the last card in either column. Both must survive a round trip
        # through a disabled HUD's dropdowns and transparency slider.
        for count in (7, 8):
            ordered = fields[:count - 1] + [fields[7]] + fields[-2:]
            last = dict(page, revision=count, fields=ordered)
            send(link, {"Page": dict(last, cursor="quick.hud", cursor_request=count)})
            nav("a")
            assert read(link)["command"] == {"Details": {"revision": count, "key": "quick.hud"}}
            setting = dict(label, icon="", value="")
            layout = dict(setting, key="hud.layout", label="类型",
                          control={"Choice": dict(items=["单行", "紧凑多行", "帧时曲线"], index=0)})
            dock = dict(setting, key="hud.dock", label="停靠位置",
                        control={"Choice": dict(items=["左上", "右上", "左下", "右下"], index=0)})
            transparency = dict(setting, key="hud.transparency", label="背景透明度", value="10%", default_value="10",
                                control={"Range": dict(min=0, max=100, step=5, value=10)})
            detail = dict(sample, id="controls.hud", revision=count + 10,
                          style="ControlDetail", fields=[fields[7], layout, dock, transparency])
            send(link, {"Page": detail})
            if count == 7:
                nav("up", "up", "up", "down", "a", "down", "a")
            else:
                time.sleep(.26)
                screenshot(out, "control-center-hud")
                xd("mousemove", 1100, 200, "click", 1)
                time.sleep(.24)
                xd("mousemove", 1100, 355, "click", 1)
            assert read(link)["command"] == {"Field": {"revision": count + 10, "key": "hud.layout", "value": "1"}}
            if count == 7:
                nav("down", "a", "down", "down", "a")
            else:
                key("Down", "Return", "Down", "Down", "Return")
            assert read(link)["command"] == {"Field": {"revision": count + 10, "key": "hud.dock", "value": "2"}}
            if count == 7:
                nav("down", "a", "right")
                assert read(link)["command"] == {"Field": {"revision": count + 10, "key": "hud.transparency", "value": "15"}}
                nav("b")  # stop adjusting before collapsing the card
            else:
                xd("mousemove", 896, 382, "mousedown", 1, "mousemove", 1215, 382, "mouseup", 1)
                change = read(link)["command"]["Field"]
                assert change["revision"] == count + 10 and change["key"] == "hud.transparency"
                assert int(change["value"]) in range(80, 101, 5), change
            idle(30 + count)
            if count == 7:
                nav("b")
            else:
                time.sleep(.26)
                xd("mousemove", 1245, 120, "click", 1)
            assert read(link)["command"] == "Back"
            send(link, {"Page": last})
            nav("y")
            assert read(link)["command"] == {"Field": {"revision": count, "key": "quick.hud", "value": "true"}}
        send(link, {"Page": dict(page, revision=20, fields=fields[:7] + fields[-2:])})
        nav("a", "right")
        assert read(link)["command"] == {"Field": {"revision": 20, "key": "brightness", "value": "46"}}
        # Status-only devices still open details. The body and Y cannot change the radio.
        readonly = dict(fields[0], control="Read", value="仅查看")
        send(link, {"Page": dict(page, revision=21, cursor="quick.wifi", cursor_request=21,
                                 fields=[readonly, *fields[1:]])})
        idle(41)
        time.sleep(.28)
        xd("mousemove", 916, 106, "click", 1)
        nav("y")
        idle(42)
        nav("a")
        info = {"Details": {"revision": 21, "key": "quick.wifi"}}
        assert read(link)["command"] == info
        xd("mousemove", 1034, 106, "click", 1)
        assert read(link)["command"] == info
        print("Control Center expansion, read-only details, touch ownership and layout choices passed")


if __name__=="__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path,
                        help="wdeck-home next to wdeck-files, wdeck-import, wdeck-switcher, and wdeck-shell")
    parser.add_argument("out", type=Path, help="screenshot directory")
    parser.add_argument("--shell-only", action="store_true", help="run only the shell slider focus check")
    parser.add_argument("--settings-only", action="store_true", help="run only settings and Control Center")
    parser.add_argument("--motion-only", action="store_true", help="run only Home and switcher transition checks")
    parser.add_argument("--map-only", action="store_true", help="check both device editors and binding pickers")
    parser.add_argument("--status-only", action="store_true", help="check only status indicators and warning actions")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="wdeck-ui-") as path:
        args.out.mkdir(exist_ok=True, parents=True)
        home = args.home.resolve()
        if args.status_only:
            exercise_sidebar_status(home.with_name("wdeck-shell"), args.out, Path(path))
            exercise_shared_status(home, args.out, Path(path))
            exercise_warning_status(home, args.out, Path(path))
            raise SystemExit(0)
        if not (args.motion_only or args.settings_only or args.shell_only):
            exercise_layout_library(home, args.out, Path(path))
            exercise_device_map(home, args.out, Path(path), {"app": "layouts"})
            exercise_device_map(home.with_name("wdeck-shell"), args.out, Path(path), "shell")
            exercise_direction_editor(home, args.out, Path(path))
            exercise_binding_picker(home, args.out, Path(path), {"app": "layouts"})
            exercise_binding_picker(home.with_name("wdeck-shell"), args.out, Path(path), "shell")
        if args.map_only or not (args.settings_only or args.motion_only):
            exercise_sidebar_status(home.with_name("wdeck-shell"), args.out, Path(path))
            exercise_shared_status(home, args.out, Path(path))
            exercise_warning_status(home, args.out, Path(path))
        if args.map_only:
            raise SystemExit(0)
        if not (args.settings_only or args.shell_only):
            exercise_frame_gate(home, Path(path))
            exercise_catalog_recovery(home, Path(path))
        if args.motion_only:
            exercise_home_motion(home, Path(path))
            exercise_game_launch(home, args.out, Path(path))
            exercise_home_anchors(home, Path(path))
            exercise_dialog_handoff(home, Path(path))
            exercise_home_tab_handoff(home, Path(path))
            exercise_home_composition(home, Path(path))
            exercise_preview(home.with_name("wdeck-switcher"), Path(path))
            exercise_motion(home.with_name("wdeck-switcher"), Path(path))
            exercise_switcher(home.with_name("wdeck-switcher"), Path(path))
            raise SystemExit(0)
        if args.settings_only:
            exercise_covered_library(home, Path(path))
            exercise_wifi_settings(home, args.out, Path(path))
            exercise_network_proxy(home, args.out, Path(path))
            exercise_settings_categories(home, args.out, Path(path))
            exercise_control_center(home.with_name("wdeck-shell"), args.out, Path(path))
            raise SystemExit(0)
        if not args.shell_only:
            brand=exercise(home, args.out, Path(path))
            exercise_management_instances(home, Path(path))
            exercise_game_tabs(home, args.out, Path(path))
            exercise_navigation(home, args.out, Path(path))
            exercise_dialog(home,args.out,Path(path))
            exercise_files_frame_setup(home.with_name("wdeck-files"), Path(path))
            for role in ("files", "import"):
                exercise_browser_scroll(home.with_name("wdeck-" + role), role, Path(path))
            exercise_files(home.with_name("wdeck-files"), args.out, Path(path), brand)
            exercise_patch_pickers(home, args.out, Path(path))
            exercise_file_actions(home.with_name("wdeck-files"), Path(path))
            exercise_footer_hints(home.with_name("wdeck-shell"), Path(path))
            exercise_network(home.with_name("wdeck-files"), args.out, Path(path))
            exercise_network_protocols(home.with_name("wdeck-files"), args.out, Path(path))
            exercise_import(home.with_name("wdeck-import"), args.out, Path(path), brand)
            exercise_home_motion(home, Path(path))
            exercise_game_launch(home, args.out, Path(path))
            exercise_home_anchors(home, Path(path))
            exercise_dialog_handoff(home, Path(path))
            exercise_home_tab_handoff(home, Path(path))
            exercise_preview(home.with_name("wdeck-switcher"), Path(path))
            exercise_motion(home.with_name("wdeck-switcher"), Path(path))
            exercise_switcher(home.with_name("wdeck-switcher"), Path(path))
        exercise_sidebar_focus(home.with_name("wdeck-shell"), args.out, Path(path))
        exercise_shell(home.with_name("wdeck-shell"), args.out, Path(path))
        exercise_range_bursts(home.with_name("wdeck-shell"), Path(path), "shell")
        exercise_deferred_range(home.with_name("wdeck-shell"), Path(path), "shell")
        exercise_wireless(home.with_name("wdeck-shell"), args.out, Path(path))
        if not args.shell_only:
            exercise_range_bursts(home, Path(path), {"app": "settings"})
            exercise_deferred_range(home, Path(path), {"app": "layouts"})
            exercise_wireless(home, args.out, Path(path), "home")
            exercise_wifi_settings(home, args.out, Path(path))
            exercise_network_proxy(home, args.out, Path(path))
        exercise_notices(home.with_name("wdeck-shell"), args.out, Path(path))
        if not args.shell_only:
            exercise_covered_library(home, Path(path))
            exercise_settings_categories(home, args.out, Path(path))
        exercise_control_center(home.with_name("wdeck-shell"), args.out, Path(path))
