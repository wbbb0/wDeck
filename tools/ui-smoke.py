#!/usr/bin/env python3
"""Drive the real UI over a private test socket. Run on an isolated X server."""
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
from PIL import ImageGrab, Image, ImageDraw

def read(link):
    header = link.recv(6, socket.MSG_WAITALL)
    assert len(header)==6, "client closed unexpectedly"
    version, size = struct.unpack("<HI", header)
    assert version==1 and 0<size<131072
    return json.loads(link.recv(size,socket.MSG_WAITALL))

def send(link, obj):
    data = json.dumps(obj).encode()
    link.sendall(struct.pack("<HI",1,len(data))+data)

def xd(*args):
    return subprocess.check_output(["xdotool",*map(str,args)], text=True)

def key(*keys):
    xd("key","--delay","72",*keys)
    time.sleep(0.27)

def screenshot(dir,name):
    time.sleep(0.12)
    frame=ImageGrab.grab()
    assert frame.getextrema()[0][1]>35,"frame did not render"
    frame.thumbnail((1152,648))
    frame.save(dir / (name + ".png"))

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
                            favorite=i%3==2,available=True,last_played=99-i,
                            art=dict(cover=str(file),hero=str(file))))
    return entries

def exercise(app,dir,tmp):
    link,child=socket.socketpair()
    link.settimeout(10)
    env=dict(os.environ,WDECK_PIPE="stdin")
    p=subprocess.Popen([app],env=env,stdin=child,cwd=tmp)
    child.close()
    try:
        send(link,{"Hello":dict(role="home",theme={},status={"clock":"17:40","wifi":True,"battery":"78%","bluetooth":True})})
        win=read(link)["command"]["Online"]["window"]
        xd("windowfocus","--sync",win)
        send(link,{"Activation":{"generation":1,"active":True,"visible":True,"task":"home"}})
        send(link,{"Library":{"games":[],"apps":[]}})
        time.sleep(.4)
        screenshot(dir,"empty")
        send(link,{"Library":{"games":fixtures(tmp),"apps":[]}})
        time.sleep(.55)
        screenshot(dir,"home")
        key("Down")
        screenshot(dir,"grid")
        key("Menu")
        screenshot(dir,"menu")
        key("Return")
        request=read(link)["command"]
        assert request=={"Game":{"id":"fixture-4","action":"Favorite"}}, request
        key("e","e")
        screenshot(dir,"system")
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
        print("UI smoke passed")
    finally:
        try: send(link,"Exit")
        except OSError:pass
        link.close()
        try: p.wait(timeout=4)
        except subprocess.TimeoutExpired:
            p.terminate()
            p.wait()
        if p.returncode: print("client status",p.returncode,file=sys.stderr)

if __name__=="__main__":
    with tempfile.TemporaryDirectory(prefix="wdeck-ui-") as path:
        out=Path(sys.argv[2])
        out.mkdir(exist_ok=True,parents=True)
        exercise(str(Path(sys.argv[1]).resolve()),out,Path(path))
