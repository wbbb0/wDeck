#!/usr/bin/env python3
"""Use a disposable HOME on a dedicated Xvfb display. No service overrides."""
import os, subprocess, sys, time, tempfile, signal, sqlite3, json, ctypes
from pathlib import Path
from PIL import ImageGrab
binary=Path(sys.argv[1]).resolve()
out=Path(sys.argv[2]).resolve()
out.mkdir(parents=True, exist_ok=True)
assert "WD_ISOLATED" in os.environ and os.environ["DISPLAY"].startswith(":")
# Keep Xvfb alive across the intentional gap between complete session launches.
# Without a client the server may reset while the next session connects.
x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
display_guard = x11.XOpenDisplay(None)
assert display_guard, "dedicated Xvfb display unavailable"
def run(*args):
    return subprocess.run(list(map(str,args)),text=True,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL).stdout.strip()
def key(*keys):
    for k in keys:
        run("xdotool","key","--delay","35",k);time.sleep(.105)
def active():
    return run("xdotool","getwindowfocus","getwindowname").removeprefix("wDeck · ")
def ready(name):
    roles = {"主页": "home", "文件管理": "files", "导入游戏": "import:idle",
             "后台": "switcher", "全局侧边栏": "shell", "更新中心": "updates"}
    # Focus can precede the first drawable update. Require the UI's commit
    # receipt for this handoff before injecting the next ordinary command.
    lines = (out/"smoke.log").read_bytes()[session_start:].rpartition(b"timing session request ")[2]
    return f"timing {roles[name]} input-ready ".encode() in lines


def wait(name,delay=6):
    until=time.monotonic()+delay
    while time.monotonic()<until:
        if p.poll() is not None: break
        if active()==name and ready(name):return
        time.sleep(.06)
    print(run("xwininfo","-root","-tree"))
    raise AssertionError((name,active()))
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
    key("q","Return")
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
    columns=min(14,int(width/unit/100))
    x=round((width-columns*100*unit)/2+50*unit)
    y=round(144*unit)
    run("xdotool","mousemove",x,y,"click",1)
    wait("文件管理")
    assert int(run("xdotool","getwindowfocus"))==files_window
    stop()
    print("Home, Files, switcher focus, LT underlay, cancelled resume, Previous and pointer passed")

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
                         "quick.keyboard", "quick.auto_keyboard", "sidebar.debug-dark"]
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
    wait("主页",12)
    time.sleep(.35)
    home_pid = focused_pid()
    key("e","e","Right","Return")
    wait("更新中心")
    updates_pid = focused_pid()
    assert updates_pid != home_pid, "Updates must run separately from Home"
    snap("updates")
    key("Return")
    time.sleep(.55)
    snap("updates-checked")
    key("Up", "Up", "Down", "Return")
    snap("updates-armada")
    key("Escape", "Up", "Up", "Down", "Down", "Return")
    snap("updates-client")
    key("Escape", "Down", "Down", "Down", "Down", "Down", "Up", "Return")
    snap("updates-banana")
    key("Escape", "Down", "Down", "Down", "Down", "Down", "Return")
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
    key("Escape", "Escape", "Escape")
    wait("主页")
    assert focused_pid() == home_pid
    key("Return")
    wait("更新中心")
    assert focused_pid() == updates_pid, "ordinary Back must retain the Updates host"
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
    time.sleep(.35)
    key("Escape", "Right", "Return")
    time.sleep(.35)
    key("Escape", "Down", "Return")
    time.sleep(.35)
    key("Return", "Down", "Down", "Return")
    snap("proxy")
    key("Down", "Return")
    snap("proxy-choice")
    key("Up", "Return")
    time.sleep(.4)
    settings = json.loads(config.read_text())
    assert settings["assignments"]["wdeck"] is None and not settings["managed"]
    assert settings["profiles"][0]["endpoint"] == "http://test.example:7890"
    key("Down", "Return", "Down", "Return")
    snap("proxy-takeover")
    time.sleep(.4)
    key("Escape")
    time.sleep(.35)
    assert json.loads(config.read_text()) == settings
    assert list(env_dir.iterdir()) == [legacy]
    key("Up", "Up", "Return", "Down", "Return")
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
    key("Down", "Down", "Return", "Down", "Down", "Return")
    snap("layout-management")
    key("Down", "Down", "Down", "Return")
    snap("preset-library")
    key("space", "Down", "Escape")
    with sqlite3.connect(home / ".local/share/wdeck/library.sqlite") as db:
        assert db.execute("SELECT count(*) FROM wdeck_layout_order").fetchone() == (0,)
        key("space", "Down", "space")
        order = db.execute("SELECT preset FROM wdeck_layout_order ORDER BY position").fetchall()
        assert order[:2] == [("desktop",), ("example-vn",)], order
    stop()
    print("Proxy migration, assignment menu, delete cancellation and preset ordering passed")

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
        until=time.monotonic()+4
        while Path(f"/proc/{pid}").exists() and time.monotonic()<until:
            time.sleep(.05)
        assert not Path(f"/proc/{pid}").exists(), "unused Import client still alive"
    stop()
    print("Repeated last-draft close and on-demand Import restart passed")

def execute():
    global p
    p=start()
    wait("主页",12)
    snap("01-home")
    key("e","e","Return");snap("02-layouts")
    key("Escape","Right","Return");snap("03-update")
    key("Escape","Down","Return");snap("04-system")
    key("Down","Down","Down","Down","Down","Return","Down","Down","Return");snap("05-theme")
    key("Right","Return","Down","Down","Return");snap("06-light")
    control_layout()
    key("Escape","Escape","Escape","Left","Return");wait("文件管理")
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
    old=focused_pid();os.kill(old,signal.SIGKILL)
    time.sleep(.55);wait("主页");assert focused_pid()!=old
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
    assert json.loads(db.execute("select value from preferences where name='theme'").fetchone()[0])["light"]
    stop()
with tempfile.TemporaryDirectory(prefix="wd-home-") as d, (out/"smoke.log").open("w") as log:
    home=Path(d)
    (home/"Downloads").mkdir()
    env=dict(os.environ,HOME=d,XDG_DATA_HOME=d+"/.local/share",XDG_CACHE_HOME=d+"/.cache",XDG_CONFIG_HOME=d+"/.config",
        SLINT_BACKEND=os.getenv("SLINT_BACKEND","winit-software"),WDECK_TIMING="1")
    env.pop("WDECK_MANAGED",None)
    try:
        if "--import-lifetime" in sys.argv:
            importer_lifetime()
        elif "--updates-only" in sys.argv:
            update_center()
        elif "--preferences-only" in sys.argv:
            preferences()
        elif "--motion-only" in sys.argv:
            motion()
        else:
            execute()
    finally:
        if p.poll() is None:stop()
        log.flush()
        print("\n".join(s for s in (out/"smoke.log").read_text().splitlines() if not s.startswith("timing "))[-1200:])
x11.XCloseDisplay(display_guard)
print("session checks passed")
