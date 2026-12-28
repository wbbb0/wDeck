#!/usr/bin/env python3
"""Exercise simultaneous shoulders through the real leased virtual pad and XTest backend."""
import argparse
import ctypes as c
import json
from pathlib import Path
import time

from controller_check import BUTTON, LB, RB, diagnostic, check, report, virtual_pad
from focus_check import Trial, private_directory, load
from x11 import X11, XID, UINT, INT, PTR


def pointer(x):
    root,child=XID(),XID()
    rx,ry,tx,ty,mask=INT(),INT(),INT(),INT(),UINT()
    args=[root,child,rx,ry,tx,ty,mask]
    x.call("QueryPointer",INT,(XID,x.root),*((c.POINTER(type(i)),c.byref(i)) for i in args))
    return child.value,mask.value & 0x1f00


def exercise(t,pad,cycles):
    x=t.x
    t.check_scope()
    t.verify_windows()
    t.record.mark_start()
    side=next(k for k in t.fixtures if t.focus(k))
    check(pointer(x)[1]==0,'another button is held')

    def state(want):
        deadline=time.monotonic()+.4
        while time.monotonic()<deadline:
            child,buttons=pointer(x)
            if buttons==want:
                return
            time.sleep(.005)
        raise RuntimeError(f'unexpected pointer mask {buttons}, expected {want}')

    def verify(snapshot):
        t.check_scope()
        t.verify_windows(snapshot)
        check(t.focus(side, snapshot=snapshot) and snapshot["scope"]["gamepad"], "focus changed")

    for n in range(cycles):
        other='B' if side=='A' else 'A'
        first,second=(LB,RB) if n%2==0 else (RB,LB)
        snapshot = t.snapshot()
        pressed = False
        try:
            with x.grabbed():
                verify(snapshot)
                w=t.fixtures[side]['window']
                attrs=x.attrs(w)
                move=x.xtest.XTestFakeMotionEvent
                move.argtypes=[PTR,INT,INT,INT,XID]
                check(move(x.display,-1,attrs.width//2,attrs.height//2,0),'motion rejected')
                x.sync()
                check(pointer(x)==(w,0),'pointer is not on the test window')
                pressed = True
                report(pad,(BUTTON,first,1),(BUTTON,second,1))
            state(0x100)
            report(pad,(BUTTON,first,0))
            time.sleep(.023)
            state(0x100)
            current = t.snapshot()
            with x.grabbed():
                verify(current)
                check(current["scope"]["generation"] == snapshot["scope"]["generation"], "new input epoch")
                report(pad,(BUTTON,first,1))
            time.sleep(.023)
            t.batch(side,'left',('ctrl','alt'))
            t.wait_focus(other)
            state(0)
            t.record.complete(t.timeout)
        finally:
            if pressed:
                report(pad,(BUTTON,first,0),(BUTTON,second,0))
        time.sleep(.025)
        state(0)
        t.probe(other)
        side=other
    t.record.complete(t.timeout)
    print(json.dumps(dict(switches=cycles,pressed_mask=256,held_on_single_release=True,
                          released_at_handoff=True,neutral_after_release=True,
                          key_events=t.record.counts(t.record.seen)),indent=2))


def main():
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('directory',type=Path)
    ap.add_argument('--cycles',type=int,default=20)
    args=ap.parse_args()
    info=diagnostic()
    folder=private_directory(args.directory)
    cfg=load(folder/'session.json')
    check(cfg['pid']==info['pid'] and cfg['start']==info['start'] and cfg['kind']=='managed','wrong session')
    x=X11(info['display'],xtest=True)
    try:
        fixtures={k:load(folder/f'{k}.json') for k in ('A','B')}
        t=Trial(x,folder,cfg,fixtures,2)
        with virtual_pad(info) as pad:
            exercise(t,pad,args.cycles)
    finally:
        x.close()


if __name__=='__main__':
    main()
