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
def wait(name,delay=6):
    until=time.monotonic()+delay
    while time.monotonic()<until:
        if p.poll() is not None: break
        if active()==name:return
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
    # Warm launch drives the Home exit animation. Reopening Home must restore
    # its input before a repeat launch of the same preserved Files window.
    key("Return")
    wait("文件管理")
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
    print("Home, Files and switcher focus, LT underlay, keyboard and pointer passed")

def control_layout():
    # Return from the theme page to Appearance, then open the layout and Wi-Fi.
    key("Escape", "Down", "Down", "Return", "Return")
    width, height = map(int, run("xdotool", "getdisplaygeometry").split())
    unit = min(width / 960, height / 536)
    run("xdotool", "mousemove", width // 2, round(99 * unit), "click", 1)
    time.sleep(.2)

    with sqlite3.connect(home / ".local/share/wdeck/library.sqlite") as db:
        def cards():
            row = db.execute("select value from preferences where name='quick_layout'").fetchone()
            assert row is not None, "control center layout was not stored"
            return [(card["id"], card["visible"]) for card in json.loads(row[0])]

        default_order = ["quick.wifi", "quick.bluetooth", "quiet", "quick.mute", "quick.light", "reduced",
                         "quick.keyboard", "quick.auto_keyboard"]
        assert cards() == [(card, card != "quick.wifi") for card in default_order]

        # Choose the third position and return. A should reopen the moved card.
        key("Down", "Return", "Down", "Down", "Return")
        assert cards()[:3] == [("quick.bluetooth", True), ("quiet", True), ("quick.wifi", False)]
        key("Escape", "Return", "Up", "Return")
        assert cards()[2] == ("quick.wifi", True)

        key("Escape", "Page_Down", "Return")
        assert cards() == [(card, True) for card in default_order]
    print("Control center layout touch toggle, controller reorder, restored focus and reset passed")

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
    key("e","e","e");snap("11-notices")
    key("ctrl+alt+q");wait("文件管理")
    key("ctrl+alt+h");wait("主页")
    key("q","q","space");snap("12-library")
    key("Return");wait("导入游戏");snap("13-draft")
    key("Return");snap("14-picker")
    key("Return");snap("15-source")
    key("alt+Tab");wait("后台");snap("16-switcher")
    key("Escape");wait("导入游戏")
    key("ctrl+alt+h");wait("主页")
    old=focused_pid();os.kill(old,signal.SIGKILL)
    time.sleep(.55);wait("主页");assert focused_pid()!=old
    snap("17-recovered")
    key("Return");wait("导入游戏");snap("18-resumed")
    stop()
    p=start();wait("主页");key("Return");wait("导入游戏")
    snap("19-reboot")
    db=sqlite3.connect(home/".local/share/wdeck/library.sqlite")
    assert db.execute("pragma integrity_check").fetchone()==("ok",)
    assert db.execute("select count(*) from workflow_tasks").fetchone()==(1,)
    assert json.loads(db.execute("select value from preferences where name='theme'").fetchone()[0])["light"]
    stop()
with tempfile.TemporaryDirectory(prefix="wd-home-") as d, (out/"smoke.log").open("w") as log:
    home=Path(d)
    (home/"Downloads").mkdir()
    env=dict(os.environ,HOME=d,XDG_DATA_HOME=d+"/.local/share",XDG_CACHE_HOME=d+"/.cache",XDG_CONFIG_HOME=d+"/.config",
        SLINT_BACKEND=os.getenv("SLINT_BACKEND","winit-software"),WDECK_TIMING="1")
    env.pop("WDECK_MANAGED",None)
    try:
        if "--motion-only" in sys.argv:
            motion()
        else:
            execute()
    finally:
        if p.poll() is None:stop()
        log.flush()
        print("\n".join(s for s in (out/"smoke.log").read_text().splitlines() if not s.startswith("timing "))[-1200:])
x11.XCloseDisplay(display_guard)
print("session checks passed")
