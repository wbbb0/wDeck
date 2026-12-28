#!/usr/bin/env python3
"""XTest for the private wDeck diagnostics desktop. Only sends keys into our own UI."""
import ctypes as c
import os
from pathlib import Path
import re
import sys
import time
from focus_check import (assert_condition, display_name, host_name, online, read_environment,
                         session_for, verified_host)
from x11 import X11, XID, UINT, PTR, INT

# Recognition of a new role never extends the existing input exercise.
INPUT_TARGETS = {"home", "files", "import", "shell", "switcher", "bottom"}
ALIASES = {"Ctrl":"Control_L","Alt":"Alt_L","Shift":"Shift_L","A":"Return","B":"Escape",
           "X":"space","Y":"Menu","LB":"q","RB":"e","LT":"Page_Up","RT":"Page_Down"}
def check(ok, error):
    if not ok:
        raise SystemExit(error)
def diagnostic():
    path = Path(os.environ["XDG_RUNTIME_DIR"])/"wdeck/heartbeat"
    return session_for(int(path.read_text().split()[0]))


def identify(x, info, window, snapshot=None):
    host = verified_host(x, info, snapshot if snapshot is not None else online(info), window)
    return host_name(host) if host else None


def input_window(x, info, role, snapshot, *, gamepad=False):
    scope = snapshot["scope"]
    window = x.keyboard()
    attrs = x.attrs(window)
    assert_condition(role in INPUT_TARGETS and scope and attrs and attrs.map_state == 2 and
                     attrs.window_class == 1 and identify(x, info, window, snapshot) == role,
                     "No eligible window for this input")
    if role == "bottom":
        assert_condition(scope["bottom"] == window, "Secondary input is inactive")
    else:
        assert_condition(scope["keyboard"] == window and tuple(scope["graphics"]) == x.graphics(),
                         "Session and display focus disagree")
    assert_condition(not gamepad or scope["gamepad"], "Controller is unavailable or captured")
    return window


def keycode(x,s):
    k = ALIASES.get(s,s)
    symbol = x.bind("StringToKeysym",XID,c.c_char_p)(k.encode("ascii"))
    code = x.call("KeysymToKeycode",c.c_ubyte,(XID,symbol)) if symbol else 0
    check(code,"unavailable key " + s)
    return code
def key(x,info,role,op):
    held=[keycode(x,s) for s in op.split("+")]
    snapshot = online(info)
    with x.grabbed():
        input_window(x, info, role, snapshot)
        check(not x.any_key_down(held),"test key already held")
        x.inject([(code,True) for code in held] + [(code,False) for code in reversed(held)])
def mouse(x,info,role,op):
    button,px,py,*end = map(int,op.split(","))
    check(not end or len(end)==2 and button==1, "invalid drag")
    check(button in (1,3,4,5), "unsupported pointer command")
    snapshot = online(info)
    with x.grabbed():
        window = input_window(x, info, role, snapshot)
        attrs=x.attrs(window)
        check(attrs and
              0<=px<attrs.width and 0<=py<attrs.height, "invalid click target")
        check(not end or 0<=end[0]<attrs.width and 0<=end[1]<attrs.height, "invalid drag target")
        xt=x.xtest
        move=xt.XTestFakeMotionEvent
        move.argtypes=[PTR, INT, INT, INT, XID]
        click=xt.XTestFakeButtonEvent
        click.argtypes=[PTR, UINT, INT, XID]
        check(move(x.display,-1,px,py,0),"motion failed")
        x.sync()
        root,child=XID(),XID()
        rx,ry,tx,ty,mask=INT(),INT(),INT(),INT(),UINT()
        args=[root,child,rx,ry,tx,ty,mask]
        x.call("QueryPointer",INT,(XID,x.root),*((c.POINTER(type(i)),c.byref(i)) for i in args))
        check(child.value==window,"pointer recipient mismatch")
        click(x.display,button,1,0)
        try:
            if end:
                for step in range(1,13):
                    move(x.display,-1,px+(end[0]-px)*step//12,py+(end[1]-py)*step//12,0)
        finally:
            click(x.display,button,0,0)
        x.sync()
def main():
    info=diagnostic()
    target=sys.argv[1]
    if target=="bottom":
        host = next((h for h in online(info)["hosts"] if host_name(h) == "bottom"), None)
        check(host and host["binding"], "no online secondary client")
        env = read_environment(host["binding"]["pid"])
        check(env.get("GAMESCOPE_WAYLAND_DISPLAY") == "gamescope-secondary", "unexpected display")
        display = display_name(env.get("DISPLAY"))
        check(display != info["display"], "secondary client uses the main display")
    else:
        display=info["display"]
    x=X11(display,xtest=True)
    try:
        for op in sys.argv[2:]:
            if re.fullmatch(r"wait[0-9]{1,4}",op):
                time.sleep(int(op[4:])/1000)
                continue
            if op.startswith("delay="):
                delay_ms=int(op[6:])
                check(10<=delay_ms<=2000,"unreasonable delay")
                os.environ["CHECK_KEY_INTERVAL"]=str(delay_ms)
                continue
            if "," in op:
                mouse(x,info,target,op)
            else:
                key(x,info,target,op)
            time.sleep(int(os.environ.get("CHECK_KEY_INTERVAL","135"))/1000)
        snapshot = online(info)
        print("keyboard",x.keyboard(),identify(x,info,x.keyboard(),snapshot),"graphics",x.graphics())
        for w in x.children():
            role=identify(x,info,w,snapshot)
            a=x.attrs(w)
            if role and a:
                print(role,w,a.width,a.height,"mapped" if a.map_state==2 else "hidden")
    finally:
        x.close()
if __name__=="__main__":
    main()
