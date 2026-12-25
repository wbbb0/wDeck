#!/usr/bin/env python3
"""Read-only CPU and PSS sample of a single wDeck core scope. Run on the handheld."""
from pathlib import Path
import json,os,time,sys
base=Path('/proc')
pid=int((Path(os.environ['XDG_RUNTIME_DIR'])/'wdeck/heartbeat').read_text().split()[0])
proc=base/str(pid)
assert (proc/'exe').resolve().name=='wdeck-session'
group=(proc/'cgroup').read_text().strip().split(':',2)[2]
cg=Path('/sys/fs/cgroup')/group.lstrip('/')
if cg.name == "session":
    cg = cg.parent
assert cg.name.startswith("wdeck-core-") and cg.name.endswith(".scope")


def members():
    # cpu.stat already accounts for descendants. Keep the per-process sample
    # aligned with that scope on both delegated and flat installations.
    for path in cg.rglob("cgroup.procs"):
        try:
            yield from path.read_text().split()
        except FileNotFoundError:
            pass


def snapshot():
    usage=int(dict(line.split() for line in (cg/'cpu.stat').read_text().splitlines())['usage_usec'])
    tasks={}
    for item in set(members()):
        p=base/item
        try:
            fields=(p/'stat').read_text().rsplit(')',1)[1].split()
            name=(p/'comm').read_text().strip()
            if name=='wdeck-shell':
                name+='-bottom' if b'--bottom' in (p/'cmdline').read_bytes().split(b'\0')[1:] else '-primary'
            if name=='python3':
                script=next((os.path.basename(s.decode()) for s in (p/'cmdline').read_bytes().split(b'\0') if s.endswith(b'.py')),None)
                name=script if script in ('buttons.py','notifications.py') else name
            tasks[(item,fields[19])]=(name,int(fields[11])+int(fields[12]),int(next(v.split()[1] for v in (p/'smaps_rollup').read_text().splitlines() if v.startswith('Pss:'))))
        except (OSError,StopIteration):pass
    return time.monotonic(),usage,tasks
a,u,old=snapshot()
time.sleep(int(sys.argv[1]) if len(sys.argv)>1 else 30)
b,v,new=snapshot()
print(json.dumps(dict(seconds=round(b-a,2),one_core_pct=round((v-u)/(b-a)/1e4,2),pss_mib=round(sum(r[2] for r in new.values())/1024,2),added=len(new.keys()-old.keys()),removed=len(old.keys()-new.keys()),tasks=[dict(name=n,cpu=round((t-old[k][1])/os.sysconf('SC_CLK_TCK')*100/(b-a),2),pss_mib=round(p/1024,2)) for k,(n,t,p) in new.items() if k in old]),indent=2))
