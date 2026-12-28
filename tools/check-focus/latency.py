#!/usr/bin/env python3
"""In a trial start on the first featured game, or first grid row for grid. No game is opened."""
import argparse
import bisect
import json
import math
import os
from pathlib import Path
import re
import subprocess
import threading
import time
from controller_check import diagnostic, check, X11, virtual_pad, step
from focus_check import online
from ui_check import input_window
from present import Feedback


def distribution(values):
    nums = sorted(values)
    if not nums:
        return {"n": 0}
    return {"n": len(nums), **{key: round(nums[math.ceil(len(nums)*q)-1], 3) for key, q in
                               (("min", .0001), ("p50", .5), ("p95", .95), ("p99", .99), ("max", 1))}}


def completed():
    raw=subprocess.check_output(["gamescopectl","backend_info"],stderr=subprocess.STDOUT,timeout=2)
    return time.monotonic(),int(re.search(rb'Total Presents Completed: (\d+)',raw)[1])


def timing(info, home, since):
    def events(pid, pattern):
        data=subprocess.check_output(["journalctl","--user","-o","cat","--no-pager","--since",f"@{since}",
                                      f"_PID={pid}"],timeout=8)
        # Older diagnostic releases could split a single line at the space
        # between fields when the compositor shared stderr with another PID.
        return [int(t) for t in re.findall(pattern.replace(b' ',rb'\s+') + rb'\s+(\d+)',data)]
    return events(info["pid"],rb'timing session nav'), events(home,rb'timing home render')


def main():
    cli=argparse.ArgumentParser(description=__doc__)
    cli.add_argument('mode', choices=['snap','rapid','shift','first','grid'])
    cli.add_argument('--cycles',type=int,choices=range(1,51),metavar='1..50',
                     help='repeat full navigation cycles, overriding the default event count')
    args=cli.parse_args()
    info=diagnostic()
    x=X11(info['display'])
    window = input_window(x, info, "home", online(info), gamepad=True)
    home=x.word(window,'_NET_WM_PID')
    refresh=x.word(x.root,'GAMESCOPE_DISPLAY_REFRESH_RATE_FEEDBACK')
    check(refresh and home,'missing feedback')
    os.environ["WAYLAND_DISPLAY"]=next(s.split(b'=',1)[1].decode() for s in
        Path('/proc',str(info['pid']),'environ').read_bytes().split(b'\0') if s.startswith(b'GAMESCOPE_WAYLAND_DISPLAY='))
    ctrl=Feedback()
    mode=args.mode
    directions, count, delay={
        'snap':(('down','up'),32,.175),
        'rapid':(('right','left'),80,.075),
        'shift':(('right',)*13+('left',)*13,78,.074),
        'first':(('right','left','down','up'),32,.465),
        'grid':(('down',)*22+('up',)*22,88,.083),
    }[mode]
    if args.cycles is not None:
        count=len(directions)*args.cycles
    since=int(time.time())-1
    feedback=[]
    sent=[]
    errors=[]
    done=threading.Event()
    def watch():
        try:
            while not done.is_set():
                dt=ctrl.next_ms(902611)
                feedback.append((time.monotonic_ns()//1000,dt))
        except TimeoutError:
            if not done.is_set():errors.append('frame callback timeout')
        except Exception as err: errors.append(type(err).__name__)
    with virtual_pad(info) as pad:
        t=threading.Thread(target=watch,daemon=True)
        t.start()
        a,n=completed()
        start=time.monotonic()
        try:
            for i in range(count):
                sent.append(step(info,x,pad,directions[i%len(directions)]))
                time.sleep(max(0,start+(i+1)*delay-time.monotonic()))
            b,m=completed()
        finally:
            done.set()
        t.join(2.5)
        check(not t.is_alive(),'Gamescope callback blocked')
    ctrl.close()
    check(not errors,str(errors))
    nav,renders=timing(info,home,since)
    def after(array,stamp):
        index=bisect.bisect_left(array,stamp)
        return array[index] if index<len(array) else None
    route,draw,first,second=[],[],[],[]
    active=[(at,dt) for at,dt in feedback if sent[0]<=at<=sent[-1]+int(delay*1e6)]
    for i,stamp in enumerate(sent):
        # Disjoint intervals. A delayed input must never supply the missing
        # event, render or callback of the previous stimulus.
        stop=stamp+round(delay*1e6)
        if i+1<len(sent):
            stop=min(stop,sent[i+1])
        event=after(nav,stamp)
        if event is None or event>=stop:
            continue
        route.append((event-stamp)/1000)
        if mode=='first':
            frame=after(renders,event)
            if frame is None or frame>=stop:
                continue
            draw.append((frame-stamp)/1000)
            commits=[(at,dt) for at,dt in active if frame<=at<stop]
            if commits:first.append((commits[0][0]-stamp)/1000)
            if len(commits)>1:second.append(commits[1][1])
    out=dict(mode=mode,refresh=refresh,events=len(sent),route_ms=distribution(route),elapsed_s=round(b-a,3))
    if mode=='first':
        out.update(first_render_ms=distribution(draw),first_feedback_ms=distribution(first),
                   second_frame_ms=distribution(second),slow_second_frames=sum(i>1500/refresh for i in second),
                   missing_renders=len(sent)-len(draw),missing_feedback=len(sent)-len(first),
                   missing_second_frames=len(sent)-len(second))
    else:
        dt=[diff for _,diff in active[1:]]
        out.update(completed_hz=round((m-n)/(b-a),2),callback_hz=round(len(active)/(b-a),2),
                   frame_ms=distribution(dt),above_1_5_frames=sum(d>1500/refresh for d in dt))
    out['missing_routes']=len(sent)-len(route)
    out['all_routed']=len(route)==len(sent)
    print(json.dumps(out,indent=2))
    check(out['all_routed'],'not every input was routed')
    if mode=='first':
        check(len(second)==len(sent),'not every input received two frame callbacks')
    else:
        check(len(active)>1,'insufficient frame callbacks')


if __name__=='__main__':
    main()
