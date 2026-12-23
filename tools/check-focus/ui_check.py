#!/usr/bin/env python3
"""XTest for the private wDeck diagnostics desktop. Only sends keys into our own UI."""
import ctypes as c
import os
from pathlib import Path
import re
import sys
import time
from focus_check import session_for, guard_session, descendant, executable_name
from x11 import X11, XID, UINT, PTR, INT

ROLES = {902611: "home", 902612: "files", 902613: "import", 902614: "shell",
         902615: "switcher", 902616: "bottom"}
ALIASES = {"Ctrl":"Control_L","Alt":"Alt_L","Shift":"Shift_L","A":"Return","B":"Escape",
           "X":"space","Y":"Menu","LB":"q","RB":"e","LT":"Page_Up","RT":"Page_Down"}
def check(ok, error):
    if not ok:
        raise SystemExit(error)
def diagnostic():
    path = Path(os.environ["XDG_RUNTIME_DIR"])/"wdeck/heartbeat"
    info = session_for(int(path.read_text().split()[0]))
    check(b"WDECK_TRIAL=1" in Path('/proc',str(info['pid']),'environ').read_bytes().split(b'\0'),
          "requires arm trial")
    return info
def identify(x, info, window):
    role = ROLES.get(x.word(window, "_WDECK_CLIENT"))
    pid = x.word(window, "_NET_WM_PID")
    if not role or not pid or not descendant(pid, info["pid"]):
        return None
    exe = "wdeck-" + ("shell" if role == "bottom" else role)
    return role if executable_name(pid) == exe else None
def keycode(x,s):
    k = ALIASES.get(s,s)
    symbol = x.bind("StringToKeysym",XID,c.c_char_p)(k.encode("ascii"))
    code = x.call("KeysymToKeycode",c.c_ubyte,(XID,symbol)) if symbol else 0
    check(code,"unavailable key " + s)
    return code
def key(x,info,role,op):
    held=[keycode(x,s) for s in op.split("+")]
    guard_session(info,check_heartbeat=True)
    with x.grabbed():
        check(identify(x,info,x.keyboard())==role,"focus changed, no keys sent")
        check(not x.any_key_down(held),"test key already held")
        x.inject([(code,True) for code in held] + [(code,False) for code in reversed(held)])
def mouse(x,info,role,op):
    button,px,py,*end = map(int,op.split(","))
    check(not end or len(end)==2 and button==1, "invalid drag")
    check(button in (1,3,4,5), "unsupported pointer command")
    guard_session(info,check_heartbeat=True)
    with x.grabbed():
        window=x.keyboard()
        attrs=x.attrs(window)
        check(identify(x,info,window)==role and attrs and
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
        matches=[]
        for p in Path("/proc").glob("[0-9]*"):
            try:
                pid=int(p.name)
                if executable_name(pid)=="wdeck-shell" and descendant(pid,info["pid"]):
                    env=(p/"environ").read_bytes().split(b"\0")
                    if b"GAMESCOPE_WAYLAND_DISPLAY=gamescope-secondary" in env:
                        matches.extend(e[8:].decode() for e in env if e.startswith(b"DISPLAY="))
            except (ValueError, OSError):
                pass
        check(len(matches)==1,"no unique secondary client")
        display=matches[0]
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
        print("keyboard",x.keyboard(),identify(x,info,x.keyboard()),"graphics",x.graphics())
        for w in x.children():
            role=identify(x,info,w)
            a=x.attrs(w)
            if role and a:
                print(role,w,a.width,a.height,"mapped" if a.map_state==2 else "hidden")
    finally:
        x.close()
if __name__=="__main__":
    main()
