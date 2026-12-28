#!/usr/bin/env python3
"""Limited evdev replay into the leased virtual Pocket DS pad in a trial only."""
import errno
import fcntl
import os
from pathlib import Path
import re
import stat
import struct
import time
from focus_check import guard_session, online
from ui_check import check, diagnostic, input_window
from x11 import X11

SYN, BUTTON, AXIS = 0, 1, 3
HAT_X,HAT_Y=16,17
LB,RB=0x136,0x137
DIRECTIONS={"down":(HAT_Y,1),"up":(HAT_Y,-1),"left":(HAT_X,-1),"right":(HAT_X,1)}
EVIOCGRAB=0x40044590
def virtual_pad(info):
    guard_session(info,check_heartbeat=True)
    root=Path(info['heartbeat']).parent
    manifest=root/'controller-targets'
    st=manifest.lstat()
    check(stat.S_ISREG(st.st_mode) and st.st_uid==os.getuid() and st.st_mode&0o077==0,'not private')
    lines=[line.split() for line in manifest.read_text().splitlines() if line.startswith('xb360 ')]
    check(len(lines)==1,'missing or multiple virtual targets')
    _,event,sys,dev,ino,rdev=lines[0]
    check(re.fullmatch('event[0-9]+',event) and re.fullmatch('/sys/devices/virtual/input/input[0-9]+/'+event,sys),'not virtual')
    node=Path('/dev/input')/event
    check((Path('/sys/class/input')/event).resolve(strict=True)==Path(sys),'changed sysfs identity')
    parent=Path(sys).parent
    for attr,expected in [('name','Microsoft X-Box 360 pad'),('id/vendor','045e'),('id/product','028e')]:
        check((parent/attr).read_text().strip()==expected,'not the leased Xbox target')
    file=os.fdopen(os.open(node,os.O_RDWR|os.O_NOFOLLOW|os.O_NONBLOCK),'r+b',buffering=0)
    meta=os.fstat(file.fileno())
    check(stat.S_ISCHR(meta.st_mode) and (meta.st_dev,meta.st_ino,meta.st_rdev)==tuple(map(int,[dev,ino,rdev])),'device changed')
    check(any(f.resolve()==node for f in Path('/proc',str(info['pid']),'fd').glob('[0-9]*')),'not owned by core')
    try:
        fcntl.ioctl(file,EVIOCGRAB,1)
    except OSError as exc:
        if exc.errno!=errno.EBUSY:raise
    else:
        fcntl.ioctl(file,EVIOCGRAB,0)
        raise RuntimeError('expected an already grabbed pad')
    keys=bytearray(96)
    fcntl.ioctl(file,0x80604518,keys,True)
    check(not any(keys),'physical buttons are pressed')
    for axis in [HAT_X,HAT_Y]:
        data=bytearray(24)
        fcntl.ioctl(file,0x80184540+axis,data,True)
        check(struct.unpack('i',data[:4])[0]==0,'D-pad already held')
    return file

def report(file,*changes):
    events=[]
    for kind,code,value in changes:
        check((kind==AXIS and code in (HAT_X,HAT_Y) and value in (-1,0,1)) or
              (kind==BUTTON and code in (LB,RB) and value in (0,1)), 'unexpected input')
        events.append(struct.pack('@llHHi',0,0,kind,code,value))
    events.append(struct.pack('@llHHi',0,0,0,0,0))
    packet=b''.join(events)
    now=time.monotonic_ns()//1000
    check(file.write(packet)==len(packet),'input write failed')
    return now

def step(info,x,pad,direction):
    snapshot = online(info)
    code,value=DIRECTIONS[direction]
    pressed = False
    try:
        with x.grabbed():
            win = input_window(x, info, "home", snapshot, gamepad=True)
            check(x.graphics() == (win, 902611), "Home must be focused")
            pressed = True
            at = report(pad, (AXIS, code, value))
        time.sleep(.024)
        return at
    finally:
        if pressed:
            report(pad, (AXIS, code, 0))

if __name__=='__main__':
    info=diagnostic()
    x=X11(info['display'])
    with virtual_pad(info) as pad:
        print(step(info,x,pad,'right'))
