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
def execute():
    global p
    p=start()
    wait("主页",12)
    snap("01-home")
    key("e","e","Return");snap("02-layouts")
    key("Escape","Right","Return");snap("03-update")
    key("Escape","Down","Return");snap("04-system")
    key("Down","Down","Down","Down","Down","Return");snap("05-theme")
    key("Right","Return","Down","Down","Return");snap("06-light")
    key("Escape","Escape","Left","Return");wait("文件管理")
    snap("07-files");key("Return","ctrl+t");snap("08-tabs")
    key("alt+Tab");wait("后台");snap("09-switcher")
    key("Escape");wait("文件管理")
    key("ctrl+alt+q");wait("全局侧边栏");snap("10-quick")
    key("Down","Down","Return");snap("11-notices")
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
    try:execute()
    finally:
        if p.poll() is None:stop()
        log.flush()
        print("\n".join(s for s in (out/"smoke.log").read_text().splitlines() if not s.startswith("timing "))[-1200:])
x11.XCloseDisplay(display_guard)
print("session checks passed")
