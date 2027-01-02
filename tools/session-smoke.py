#!/usr/bin/env python3
"""Use a disposable HOME on a dedicated Xvfb display. No service overrides."""
import os, subprocess, sys, time, tempfile, signal, sqlite3, json
from collections import namedtuple
from pathlib import Path
from PIL import ImageGrab, ImageChops
sys.path.insert(0, str(Path(__file__).resolve().parent / "check-focus"))
from x11 import X11
binary=Path(sys.argv[1]).resolve()
out=Path(sys.argv[2]).resolve()
out.mkdir(parents=True, exist_ok=True)
assert "WD_ISOLATED" in os.environ and os.environ["DISPLAY"].startswith(":")
# Keep Xvfb alive across the intentional gap between complete session launches.
# Without a client the server may reset while the next session connects.
x = X11(os.environ["DISPLAY"])
# The caption checks the visible title. The marker and timing key identify
# the host even when multiple roles share wdeck-home.
Host = namedtuple("Host", "key marker program")
Client = namedtuple("Client", "window pid")
hosts = {
    "主页": Host("home", 902611, "wdeck-home"),
    "文件管理": Host("files", 902612, "wdeck-files"),
    "导入游戏": Host("import:idle", 902613, "wdeck-import"),
    "全局侧边栏": Host("shell", 902614, "wdeck-shell"),
    "后台": Host("switcher", 902615, "wdeck-switcher"),
    "系统设置": Host("settings", 902617, "wdeck-home"),
    "按键布局": Host("layouts", 902620, "wdeck-home"),
    "存储管理": Host("storage", 902621, "wdeck-home"),
    "更新中心": Host("updates", 902622, "wdeck-home"),
    "截图库": Host("gallery", 902624, "wdeck-home"),
}

system_tiles = ("layouts", "updates", "files", "settings", "storage", "gallery")


def system_tile(source, target):
    row, column = divmod(system_tiles.index(source), 2)
    dest, side = divmod(system_tiles.index(target), 2)
    if column > side:
        key("Left")
    key(*(["Down" if dest > row else "Up"] * abs(dest - row)))
    if column < side:
        key("Right")


def clients(name):
    host = hosts[name]
    return [Client(w, x.word(w, "_NET_WM_PID")) for w in x.children()
            if x.word(w, "_WDECK_CLIENT") == host.marker]


def owned(name, client):
    # Never kill a process on the strength of an X11 property or title.
    if not client.pid or p.poll() is not None:
        return False
    proc = Path(f"/proc/{client.pid}")
    try:
        parent = (proc/"stat").read_text().rsplit(")", 1)[1].split()[1]
        return (int(parent) == p.pid and
                (proc/"exe").samefile(binary.with_name(hosts[name].program)))
    except FileNotFoundError:
        return False


def crash(name, client):
    descriptor = os.pidfd_open(client.pid)
    try:
        if clients(name) != [client] or not owned(name, client):
            raise RuntimeError(f"lost isolated {name} client")
        signal.pidfd_send_signal(descriptor, signal.SIGKILL)
    finally:
        os.close(descriptor)


def run(*args):
    return subprocess.run(list(map(str,args)),text=True,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL).stdout.strip()
def key(*keys):
    for k in keys:
        run("xdotool","key","--delay","35",k);time.sleep(.105)
def active():
    return run("xdotool","getwindowfocus","getwindowname").removeprefix("wDeck · ")
def ready(name, after):
    # Focus can precede the first drawable update. Require the UI's commit
    # receipt for this handoff before injecting the next ordinary command.
    with (out/"smoke.log").open("rb") as handle:
        handle.seek(max(session_start, after))
        lines = handle.read()
    latest = lines.rpartition(b"timing session request ")[2]
    return f"timing {hosts[name].key} input-ready ".encode() in latest


def wait(name,delay=6,*,after=0):
    until=time.monotonic()+delay
    while time.monotonic()<until:
        if p.poll() is not None: break
        if active() == name and ready(name, after):
            window = x.keyboard()
            live = clients(name)
            if len(live) == 1 and live[0].window == window and owned(name, live[0]):
                return live[0]
        time.sleep(.06)
    print(run("xwininfo","-root","-tree"))
    raise AssertionError((name, active(), clients(name)))


def switch(name, shortcut):
    # A nested sidebar can replace the switcher without changing X focus.
    # Only a fresh handoff can satisfy a request to the same physical host.
    offset = (out/"smoke.log").stat().st_size
    key(shortcut)
    return wait(name, after=offset)


def enter_settings():
    updates = wait("更新中心")
    origin = switch("主页", "ctrl+alt+h")
    assert updates.pid != origin.pid and updates.window != origin.window
    assert not clients("系统设置"), "Settings started before an explicit request"
    system_tile("updates", "settings")
    settings = switch("系统设置", "Return")
    assert settings.pid != origin.pid and settings.window != origin.window
    assert clients("主页") == [origin]
    return origin, settings


def covered_choice(origin, settings):
    # Keep the migration selection and page revision across all handoffs.
    def panel():
        time.sleep(.35)
        w, h = map(int, run("xdotool", "getdisplaygeometry").split())
        return ImageGrab.grab(bbox=(w//6, h//5, 5*w//6, 4*h//5)).convert("RGB")

    before = panel()

    def changed():
        diff = ImageChops.difference(before, panel()).convert("L")
        return sum(diff.histogram()[18:]) / (diff.width * diff.height)

    def restored(client):
        assert client == settings and clients("主页") == [origin]
        assert changed() < .002, "covering Settings changed the proxy migration page"

    assert not clients("全局侧边栏")
    shell = switch("全局侧边栏", "ctrl+alt+q")
    assert changed() > .04, "cold sidebar did not cover Settings"
    restored(switch("系统设置", "ctrl+alt+q"))
    assert switch("全局侧边栏", "ctrl+alt+q") == shell
    assert changed() > .04, "warm sidebar did not cover Settings"
    restored(switch("系统设置", "Escape"))
    grid = switch("后台", "alt+Tab")
    time.sleep(.35)
    assert switch("后台", "ctrl+alt+q") == grid
    time.sleep(.35)
    assert switch("后台", "Escape") == grid
    time.sleep(.35)
    restored(switch("系统设置", "Return"))  # resume the active task card
    assert switch("主页", "ctrl+alt+h") == origin
    restored(switch("系统设置", "Return"))  # reopen the same Home tile
    print("Cold and warm sidebar, nested sidebar, task card and Home restored Settings")


def shared_quiet(settings):
    # Unlike the physical volume control, this is writable in --preview.
    def expect(value):
        until = time.monotonic() + 3
        with sqlite3.connect(home/".local/share/wdeck/library.sqlite") as db:
            while time.monotonic() < until:
                row = db.execute("SELECT value FROM preferences WHERE name='theme'").fetchone()
                if row and json.loads(row[0]).get("quiet", False) is value:
                    return
                time.sleep(.04)
        raise AssertionError(("stale quiet control", value))

    key("Return")
    expect(True)
    switch("全局侧边栏", "ctrl+alt+q")
    time.sleep(.35)
    key("Down", "Return")  # Second row, first column of the default layout.
    expect(False)
    assert switch("系统设置", "ctrl+alt+q") == settings
    key("Return")
    expect(True)
    key("Return")
    expect(False)


def assert_retired(name, pid):
    until = time.monotonic() + 5
    while Path(f"/proc/{pid}").exists() and time.monotonic() < until:
        time.sleep(.04)
    assert not Path(f"/proc/{pid}").exists() and not clients(name), (name, pid)


def recover_settings(origin, settings):
    # These hosts were covered using Home. Only root Back retires a host.
    assert wait("主页") == origin
    for name in ("按键布局", "更新中心"):
        (client,) = clients(name)
        crash(name, client)  # a covered host must ignore ordinary close input
        until = time.monotonic() + 5
        while clients(name) and time.monotonic() < until:
            time.sleep(.04)
        assert not clients(name) and x.keyboard() == origin.window, name
    assert clients("系统设置") == [settings]
    switch("后台", "alt+Tab")
    time.sleep(.35)
    assert switch("系统设置", "Return") == settings
    crash("系统设置", settings)
    assert wait("主页") == origin
    assert not clients("系统设置")
    grid = switch("后台", "alt+Tab")
    time.sleep(.35)
    key("Return")
    time.sleep(.35)
    assert x.keyboard() == grid.window and not clients("系统设置"), "dead Settings card"
    assert switch("主页", "Escape") == origin
    replacement = switch("系统设置", "Return")
    assert replacement.pid != settings.pid
    assert switch("主页", "Escape") == origin
    assert_retired("系统设置", replacement.pid)
    print("Settings process isolation, card retirement, recovery and root B passed")


def snap(name):
    time.sleep(.27)
    frame=ImageGrab.grab()
    frame.thumbnail((1152,648))
    frame.save(out/(name+".png"))
    print(name,active(),flush=True)
def focused_pid():
    return int(run("xdotool","getwindowfocus","getwindowpid"))
def start():
    global session_start
    session_start = (out/"smoke.log").stat().st_size
    return subprocess.Popen([binary,"--preview"],env=env,cwd=home,stderr=log,stdout=log)
def stop():
    p.terminate();p.wait(timeout=10)
    assert p.returncode==0,p.returncode


def memory():
    """Drive real frame handoffs and verify the resulting 1280x720 Xvfb pixels."""
    global p
    p = start()
    wait("主页", 12)
    records = out / "smoke.log"

    def times(offset, event):
        prefix = f"timing {event} "
        with records.open("rb") as stream:
            stream.seek(offset)
            lines = stream.read().decode(errors="replace").splitlines()
        return [int(line[len(prefix):]) for line in lines
                if line.startswith(prefix) and line[len(prefix):].isdigit()]

    def grid(name, shortcut, *, files=True, rounds=1):
        offset = records.stat().st_size
        client = switch("后台", shortcut)
        # A fresh commit, including a return from the sidebar on the same XID.
        committed = times(offset, "session active")[-1]
        assert times(offset, "session frame-ready")[-1] <= committed
        for i in range(rounds):
            deadline = time.monotonic() + (2 if not i else 4)
            while time.monotonic() < deadline:
                sent = times(offset, "session memory-published")
                if len(sent) > i:
                    frames = times(offset, "switcher render")
                    if any(frame >= sent[i] for frame in frames):
                        break
                time.sleep(.025)
            else:
                raise AssertionError((name, i, "missing sample or switcher render", sent))
            queued = times(offset, "session memory-queued")
            assert committed <= queued[i] <= sent[i]
            if i:
                assert 1_900_000 <= queued[i] - queued[i-1] < 3_500_000, queued
            else:
                assert queued[0] - committed < 350_000, "first sample waited for polling"
                time.sleep(.4)  # opening motion
            frame = ImageGrab.grab().convert("RGB")
            frame.save(out / f"{name}-{i}.png")
            assert frame.size == (1280, 720)
            footer = frame.crop((730, 660, 1275, 710))
            # Blue application legend plus the meter track. The Files label
            # occupies only the lower right of the first card, inside the ring.
            assert sum(b > 220 and g > 155 and r < 150 for r,g,b in footer.getdata()) > 15, name
            assert sum(footer.crop((0, 38, 545, 45)).convert("L").histogram()[42:]) > 500, name
            label = frame.crop((270, 297, 414, 315)).convert("L")
            assert (sum(label.histogram()[85:]) > 45) == files, name
            render = next(t for t in frames if t >= sent[i])
            print(name, i, "commit/queue/publish/render (us)", committed, queued[i], sent[i], render)
        return client

    def idle():
        offset = records.stat().st_size
        time.sleep(2.6)
        assert not times(offset, "session memory-queued")
        assert not times(offset, "session memory-published")

    host = grid("empty", "alt+Tab", files=False)
    switch("主页", "Escape")
    key("e", "e")
    system_tile("layouts", "files")
    files = switch("文件管理", "Return")
    assert grid("files", "alt+Tab", rounds=3) == host
    assert switch("后台", "ctrl+alt+q") == host
    idle()
    assert grid("uncovered", "Escape") == host
    assert switch("文件管理", "Escape") == files
    idle()
    for _ in range(3):
        assert switch("后台", "alt+Tab") == host
        assert switch("文件管理", "Escape") == files
    assert grid("reopened", "alt+Tab") == host
    stop()
    print("Committed Switcher memory, two refreshes, sidebar, hide and rapid reopen passed")


def motion():
    global p
    p=start()
    wait("主页",12)
    home_window=int(run("xdotool","getwindowfocus"))
    key("alt+Tab")
    wait("后台")
    key("Return")
    assert active()=="后台","Home must not appear as a task"
    key("Escape")
    wait("主页")
    key("e", "e")
    system_tile("layouts", "files")
    key("Return")
    wait("文件管理")
    files_window=int(run("xdotool","getwindowfocus"))
    key("alt+Tab")
    wait("后台")
    switcher=int(run("xdotool","getwindowfocus"))
    time.sleep(.35)
    def panel():
        w,h=map(int,run("xdotool","getdisplaygeometry").split())
        return ImageGrab.grab(bbox=(w*3//4, h//5, w-10, h*4//5)).convert("L")
    def changed(first,second):
        return sum(abs(a-b)>18 for a,b in zip(first.tobytes(),second.tobytes()))
    before=panel()
    key("ctrl+alt+q")
    time.sleep(.4)
    assert int(run("xdotool","getwindowfocus"))==switcher
    opened=panel()
    assert changed(before,opened)>before.width*before.height//12, "sidebar did not open over the cards"
    key("Escape")
    time.sleep(.4)
    assert int(run("xdotool","getwindowfocus"))==switcher
    assert changed(before,panel())<changed(before,opened)//3, "sidebar did not return to the grid"
    key("Escape")
    wait("文件管理")
    assert int(run("xdotool","getwindowfocus"))==files_window

    def return_home():
        key("alt+Tab")
        wait("后台")
        switcher_window=int(run("xdotool","getwindowfocus"))
        run("xdotool","key","Page_Up")
        deadline=time.monotonic()+4
        rebased=False
        while time.monotonic()<deadline and active()=="后台":
            # xwininfo prints children in top-down stacking order.
            tree=run("xwininfo","-root","-tree")
            switcher_at=tree.find(f"0x{switcher_window:x} ")
            home_at=tree.find(f"0x{home_window:x} ")
            files_at=tree.find(f"0x{files_window:x} ")
            rebased|=0<=switcher_at<home_at<files_at
            time.sleep(.01)
        assert rebased,"Home must become the base before the switcher exits"
        wait("主页")
        time.sleep(.16)

    return_home()
    # Warm resume uses the switcher's preview over Home. Cancel there,
    # then retry and verify we reach the original window, not the grid.
    run("xdotool","key","Return")
    wait("后台")
    run("xdotool","key","Escape")
    wait("主页")
    time.sleep(.16)
    # An explicit Home request during expansion also returns directly.
    run("xdotool","key","Return")
    wait("后台")
    run("xdotool","key","ctrl+alt+h")
    wait("主页")
    time.sleep(.16)
    # Previous and a controller Home double-tap share previous().
    run("xdotool","key","ctrl+alt+Left")
    wait("后台")
    wait("文件管理")
    assert int(run("xdotool","getwindowfocus"))==files_window
    return_home()
    width,height=map(int,run("xdotool","getdisplaygeometry").split())
    unit=min(width/960,height/536)
    x=round(width/4)
    y=round(280*unit)
    run("xdotool","mousemove",x,y,"click",1)
    wait("文件管理")
    assert int(run("xdotool","getwindowfocus"))==files_window
    stop()
    print("Home, Files, switcher focus, LT underlay, cancelled resume, Previous and pointer passed")

def appearance(settings):
    with sqlite3.connect(home / ".local/share/wdeck/library.sqlite") as db:
        def saved():
            return json.loads(db.execute("SELECT value FROM preferences WHERE name='theme'").fetchone()[0])

        original = saved()
        key("Right", "Down", "Down")  # New swatch 9 in the third row.
        assert saved() == original
        key("Return")
        selected = dict(original, accent=9)
        assert saved() == selected
        key("Return", "Down", "Down", "Return", "Down")
        assert saved() == selected
        key("Escape")
        assert saved() == selected
        key("Return", "Down", "Return")
        assert saved() == dict(selected, light=True)
        assert clients("系统设置") == [settings]
    print("Theme focus, confirmation, cancelled appearance choice and live switch passed")


def control_layout():
    # Return from the theme page to Appearance, then open the dual-column catalog.
    key("Escape", "Down", "Down", "Return")
    width, height = map(int, run("xdotool", "getdisplaygeometry").split())
    unit = min(width / 960, height / 536)
    run("xdotool", "mousemove", round(200 * unit), round(135 * unit), "click", 1)
    time.sleep(.2)

    with sqlite3.connect(home / ".local/share/wdeck/library.sqlite") as db:
        def cards():
            row = db.execute("select value from preferences where name='quick_layout'").fetchone()
            assert row is not None, "control center layout was not stored"
            return [(card["id"], card["visible"]) for card in json.loads(row[0])]

        default_order = ["quick.wifi", "quick.bluetooth", "quiet", "quick.mute", "quick.light", "reduced",
                         "quick.auto_keyboard", "sidebar.debug-dark", "quick.hud", "quick.remote"]
        hidden = [(card, True) for card in default_order[1:]] + [("quick.wifi", False)]
        assert cards() == hidden
        # X grabs the focused inactive row. B cancels without leaving the page.
        key("space", "Left", "Page_Up", "Escape")
        assert cards() == hidden
        key("space", "Left", "Page_Up", "Down", "Down", "space")
        assert cards()[:3] == [("quick.bluetooth", True), ("quiet", True), ("quick.wifi", True)]
        key("Return")
        assert cards() == hidden

        # Drag the first enabled card to the top of the disabled column. Its
        # only valid destination is below Wi-Fi in the fixed catalog order.
        run("xdotool", "mousemove", round(444 * unit), round(135 * unit), "mousedown", 1)
        run("xdotool", "mousemove", width - round(80 * unit), round(135 * unit))
        time.sleep(.12)
        run("xdotool", "mouseup", 1)
        time.sleep(.2)
        assert cards()[-2:] == [("quick.wifi", False), ("quick.bluetooth", False)]
        key("Menu")
        assert cards() == [(card, True) for card in default_order]
    print("Control center drag, toggle, cancellation, controller reorder and reset passed")

def update_center():
    global p
    package = home / ".local/share/Steam/package"
    package.mkdir(parents=True)
    (package / "beta").write_text("steamdeck_publicbeta\n")
    for channel, version in (("publicbeta", 1793740892), ("stable", 1792618285)):
        prefix = f"steam_client_steamdeck_{channel}_linuxarm64"
        (package / (prefix+".installed")).write_text("steam,4096;1;1\nVERSION=3\n")
        (package / (prefix+".manifest")).write_text('"linuxarm64" { "version" "%d" }' % version)
    p = start()
    origin = wait("主页",12)
    assert not clients("更新中心"), "Updates must start on demand"
    time.sleep(.35)
    key("e","e","Right")
    updates = switch("更新中心", "Return")
    assert updates.pid != origin.pid and updates.window != origin.window
    snap("updates")
    key("Return")
    time.sleep(.55)
    snap("updates-checked")
    key("Down", "Return")
    snap("updates-wdeck")
    key("Escape", "Down", "Return")
    snap("updates-armada")
    key("Escape", "Down", "Return")
    snap("updates-client")
    # Preview has no writable runner installation.
    key("Escape", "Down", "Return")
    snap("updates-components")
    key("Escape", "Down", "Return")
    snap("updates-advanced")
    key("Return")
    snap("updates-options")
    key("Down","Return")
    snap("updates-disable")
    with sqlite3.connect(home/".local/share/wdeck/library.sqlite") as db:
        prefs = json.loads(db.execute("SELECT value FROM preferences WHERE name='update_center'").fetchone()[0])
        assert prefs["notify"] is False and prefs["schedule"] == "Daily"
        assert prefs["client"] is None, "offline check must not claim success"
    key("Up", "Return", "Down", "Return")
    time.sleep(.35)
    with sqlite3.connect(home/".local/share/wdeck/library.sqlite") as db:
        prefs = json.loads(db.execute("SELECT value FROM preferences WHERE name='update_center'").fetchone()[0])
        assert prefs["schedule"] == "Weekly"
    assert not (home/".config/wdeck/proxy.json").exists()
    # A cold and then a warm direct entry must both return to the actual
    # preference row. Enter alone on the second visit checks its selection.
    key("Down", "Down")
    proxy = switch("系统设置", "Return")
    time.sleep(.45)
    assert switch("更新中心", "Escape") == updates
    assert switch("系统设置", "Return") == proxy
    assert switch("更新中心", "Escape") == updates
    assert not (home/".config/wdeck/proxy.json").exists()
    key("Escape", "Escape")
    assert switch("主页", "Escape") == origin
    assert_retired("更新中心", updates.pid)
    assert switch("更新中心", "Return").pid != updates.pid
    stop()
    print("Update navigation, offline check, notifications and schedule passed")

def preferences():
    global p
    config = home / ".config/wdeck/proxy.json"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(json.dumps(dict(wdeck_mode="custom", wdeck_endpoint="http://test.example:7890",
                                      steam_mode="direct")))
    env_dir = home / ".config/environment.d"
    env_dir.mkdir(parents=True, exist_ok=True)
    legacy = env_dir / "60-test.conf"
    legacy.write_text("http_proxy=http://proxy.invalid:3128\n")
    p = start()
    wait("主页", 12)
    time.sleep(.35)
    key("e", "e", "Return")
    layouts_host = wait("按键布局")
    switch("主页", "ctrl+alt+h")
    key("Right", "Return")
    origin, settings_host = enter_settings()
    key("Return", "Down", "Down", "Down", "Return")
    snap("proxy-migration")
    original = config.read_bytes()
    key("Down")
    snap("proxy-choice")
    covered_choice(origin, settings_host)
    key("Escape")
    time.sleep(.4)
    assert config.read_bytes() == original
    # No saved network exists in this namespace. A legacy direct policy can
    # migrate without a target, retaining inactive entries in the proxy list.
    config.write_text(json.dumps(dict(json.loads(original), wdeck_mode="direct")))
    key("Return")
    snap("proxy-overview")
    assert json.loads(config.read_text())["wdeck_mode"] == "direct"
    key("Down", "Down", "Down", "Return")
    snap("proxy-wdeck")
    time.sleep(.4)
    settings = json.loads(config.read_text())
    assert settings["proxy_schema"] == 3 and not settings["managed"]
    assert not settings["policy"]["network_bindings"]
    assert settings["policy"]["enabled"] == ["wdeck"]
    assert settings["profiles"][0]["endpoint"] == "http://test.example:7890"
    key("Down", "Return")
    snap("proxy-takeover")
    time.sleep(.4)
    key("Escape")
    time.sleep(.35)
    assert json.loads(config.read_text()) == settings
    assert list(env_dir.iterdir()) == [legacy]
    key("Up", "Up", "Up", "Return", "Down", "Return")
    snap("proxy-editor")
    key("Down", "Down", "Return")
    snap("proxy-delete")
    time.sleep(.35)
    key("Escape")
    snap("cancelled-delete")
    key("Escape", "Escape", "Escape")
    snap("proxy-back")
    assert json.loads(config.read_text()) == settings
    key("Escape")
    time.sleep(.3)
    key("Down", "Down", "Down", "Return", "Return")
    assert wait("按键布局") == layouts_host
    assert clients("主页") == [origin]
    snap("layout-management")
    key("Return")
    snap("preset-draft")
    key("Escape")
    snap("preset-cancelled")
    assert wait("按键布局") == layouts_host
    with sqlite3.connect(home / ".local/share/wdeck/library.sqlite") as db:
        def presets():
            return db.execute("SELECT id FROM wdeck_layout_presets").fetchall()
        assert presets() == []
        key("Return")
        snap("preset-editor")
        key("Menu")
        snap("preset-saved")
        [(copy,)] = presets()
        key("space")
        snap("preset-default")
        assert db.execute("SELECT preset FROM wdeck_layout_default WHERE id=1").fetchone() == (copy,)
    stop()
    print("Proxy migration, follow switches, delete cancellation and preset copy/default passed")

def importer_lifetime():
    global p
    p=start()
    wait("主页",12)
    def handoff(name, role, shortcut):
        offset=(out/"smoke.log").stat().st_size
        key(shortcut)
        wait(name)
        # A window can have X focus before the session grants input.
        until=time.monotonic()+4
        while time.monotonic()<until:
            lines=(out/"smoke.log").read_bytes()[offset:]
            rendered, _, after = lines.partition(b"timing session frame-ready ")
            if (f"timing {role} render ".encode() in rendered
                    and f"timing {role} input-ready ".encode() in after.partition(b"timing session active ")[2]):
                return
            time.sleep(.03)
        raise AssertionError(f"no active {role} frame")
    for _ in range(6):
        handoff("导入游戏","import:idle","Return")
        pid=focused_pid()
        handoff("主页","home","Escape")
        assert_retired("导入游戏", pid)
    stop()
    print("Repeated last-draft close and on-demand Import restart passed")

def execute():
    global p
    p=start()
    wait("主页",12)
    snap("01-home")
    home_pid = focused_pid()
    key("e","e","Return")
    wait("按键布局", 12)
    layouts_pid = focused_pid()
    assert layouts_pid != home_pid, "Layouts opened inside Home"
    snap("02-layouts")
    assert switch("主页", "ctrl+alt+h").pid == home_pid
    assert switch("按键布局", "Return").pid == layouts_pid
    assert switch("主页", "Escape").pid == home_pid
    assert_retired("按键布局", layouts_pid)
    assert switch("按键布局", "Return").pid != layouts_pid
    assert switch("主页", "ctrl+alt+h").pid == home_pid
    key("Right","Return");snap("03-update")
    origin, settings = enter_settings()
    snap("04-system")
    key("Down", "Down", "Down", "Down", "Down", "Down", "Return", "Down", "Down", "Down")
    shared_quiet(settings)
    key("Up", "Up", "Up", "Return");snap("05-theme")
    appearance(settings);snap("06-light")
    control_layout()
    key("Escape","Escape")
    assert switch("主页", "ctrl+alt+h") == origin
    recover_settings(origin, settings)
    assert not clients("截图库")
    system_tile("settings", "gallery")
    gallery = switch("截图库", "Return")
    assert gallery.pid != home_pid
    assert switch("主页", "ctrl+alt+h") == origin
    assert switch("截图库", "Return") == gallery
    assert clients("截图库") == [gallery]
    assert switch("主页", "Escape") == origin
    assert_retired("截图库", gallery.pid)
    system_tile("gallery", "files")
    key("Return");wait("文件管理")
    snap("07-files");key("Return","ctrl+t");snap("08-tabs")
    key("alt+Tab");wait("后台");snap("09-switcher")
    key("Escape");wait("文件管理")
    key("ctrl+alt+q");wait("全局侧边栏");snap("10-quick")
    key("e");snap("10-system-sidebar")
    key("e");snap("11-notices")
    key("ctrl+alt+q");wait("文件管理")
    key("ctrl+alt+h");wait("主页")
    key("q","q","space");snap("12-library")
    key("Return");wait("导入游戏");snap("13-draft")
    importer=focused_pid()
    key("Return");snap("14-picker")
    key("Return");snap("15-source")
    key("alt+Tab");wait("后台");snap("16-switcher")
    key("Escape");wait("导入游戏")
    key("ctrl+alt+h");wait("主页")
    old = wait("主页")
    crash("主页", old)
    time.sleep(.55);wait("主页");assert focused_pid()!=old.pid
    snap("17-recovered")
    def active_drafts():
        with sqlite3.connect(home/".local/share/wdeck/library.sqlite") as db:
            rows=db.execute("select task_key,data from workflow_tasks").fetchall()
        assert all(k=="import:"+json.loads(data)["id"] for k,data in rows)
        return {k for k,_ in rows}
    original=active_drafts()
    assert len(original)==1
    key("Return");wait("导入游戏");snap("18-new-draft")
    assert focused_pid()==importer, "drafts must share the live Import client"
    second=active_drafts()
    assert original < second and len(second)==2
    stop()
    p=start();wait("主页");key("Return");wait("导入游戏")
    snap("19-reboot")
    db=sqlite3.connect(home/".local/share/wdeck/library.sqlite")
    assert db.execute("pragma integrity_check").fetchone()==("ok",)
    assert second < active_drafts() and len(active_drafts())==3
    theme = json.loads(db.execute("select value from preferences where name='theme'").fetchone()[0])
    assert theme["light"] and theme["accent"] == 9
    stop()
with tempfile.TemporaryDirectory(prefix="wd-home-") as d, (out/"smoke.log").open("w") as log:
    home=Path(d)
    (home/"Downloads").mkdir()
    env=dict(os.environ,HOME=d,XDG_DATA_HOME=d+"/.local/share",XDG_CACHE_HOME=d+"/.cache",XDG_CONFIG_HOME=d+"/.config",
        SLINT_BACKEND=os.getenv("SLINT_BACKEND","winit-software"),WDECK_TIMING="1")
    env.pop("WDECK_MANAGED",None)
    p = None
    try:
        if sys.argv[3:4] == ["--lifecycle"]:
            from bench_lifecycle import benchmark
            benchmark(sys.modules[__name__], sys.argv[4:])
        elif "--import-lifetime" in sys.argv:
            importer_lifetime()
        elif "--updates-only" in sys.argv:
            update_center()
        elif "--preferences-only" in sys.argv:
            preferences()
        elif "--memory-only" in sys.argv:
            memory()
        elif "--motion-only" in sys.argv:
            motion()
        else:
            execute()
    finally:
        if p is not None and p.poll() is None:stop()
        log.flush()
        print("\n".join(s for s in (out/"smoke.log").read_text().splitlines() if not s.startswith("timing "))[-1200:])
x.close()
print("session checks passed")
