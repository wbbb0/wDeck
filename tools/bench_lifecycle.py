"""Native UI lifecycle sample for session-smoke.py --lifecycle.

Run from the Linux tree with the same private network, D-Bus and Xvfb setup
as tools/check-linux --ui. Use a fresh output directory for each run.

    unshare --net -- dbus-run-session -- xvfb-run -a -s '-screen 0 1280x720x24 -nolisten tcp +extension GLX +extension RANDR' \
        env -u WAYLAND_DISPLAY WD_ISOLATED=1 SLINT_BACKEND=winit-femtovg \
        python3 -B tools/session-smoke.py target/debug/wdeck-session OUT --lifecycle

Default: 50 full close/reopen cycles for Settings and Files. Once migrated,
add independent system tiles with --tools settings files layouts updates storage.
Use --rounds 1 for a smoke run. Import participates in the resident sample
with a single untouched draft. No game/Steam fixtures or physical devices.
"""

import argparse
from collections import Counter
from contextlib import closing
import json
import os
from pathlib import Path
import runpy
import socket
import sqlite3
import time

library = runpy.run_path(str(Path(__file__).with_name("bench-library.py")))
HOME, IMPORT = "主页", "导入游戏"


def proc_stat(path):
    # Skip comm, which may itself contain whitespace or a right parenthesis.
    return (path / "stat").read_text().rsplit(")", 1)[1].split()


def start(pid):
    try:
        return int(proc_stat(Path("/proc", str(pid)))[19])
    except (FileNotFoundError, ProcessLookupError):
        return None


def status(path):
    return {key: value.strip() for key, _, value in (
        line.partition(":") for line in (path / "status").read_text().splitlines())}


def scheduler_wakeups(task):
    try:
        for line in (task / "sched").read_text().splitlines():
            key, _, value = line.partition(":")
            if key.strip().split(".")[-1] == "nr_wakeups":
                return int(value)
    except (FileNotFoundError, PermissionError):
        pass
    return None


def thread_counters(pid, schedstats):
    # /proc/PID/status only accounts for the leader's context switches.
    result = {}
    for task in Path("/proc", str(pid), "task").iterdir():
        try:
            born = proc_stat(task)[19]
            info = status(task)
            wakeups = scheduler_wakeups(task) if schedstats else None
            if proc_stat(task)[19] == born:
                result[task.name, born] = (
                    int(info["voluntary_ctxt_switches"]), int(info["nonvoluntary_ctxt_switches"]), wakeups)
        except (FileNotFoundError, ProcessLookupError):
            continue
    return result


def changes(before, after):
    common = before.keys() & after.keys()

    def delta(index):
        if not common or any(None in (before[t][index], after[t][index]) for t in common):
            return None
        return sum(after[t][index] - before[t][index] for t in common)

    return dict(threads_matched=len(common), threads_added=len(after.keys() - common),
                threads_removed=len(before.keys() - common), voluntary=delta(0),
                involuntary=delta(1), scheduler_wakeups=delta(2))


def processes(s):
    # Resolve shared wdeck-home hosts by X marker plus the session's real
    # parent/executable checks. Include a standby worker without an X window.
    roles = {s.p.pid: "session"}
    programs = {host.program for host in s.hosts.values()}
    for name, host in s.hosts.items():
        for client in s.clients(name):
            assert s.owned(name, client), ("unexpected X client", name, client)
            assert client.pid not in roles, ("shared process", roles, name, client.pid)
            roles[client.pid] = host.key
    for children in Path("/proc", str(s.p.pid), "task").glob("*/children"):
        try:
            for pid in map(int, children.read_text().split()):
                if pid in roles:
                    continue
                root = Path("/proc", str(pid))
                exe = (root / "exe").resolve(strict=True)
                if exe.parent == s.binary.parent and exe.name in programs and int(proc_stat(root)[1]) == s.p.pid:
                    roles[pid] = exe.name + ":unmapped"
        except (FileNotFoundError, ProcessLookupError):
            continue
    return roles


def memory(pid, role, began):
    root = Path("/proc", str(pid))
    stat = proc_stat(root)
    sample = library["counters"](pid, memory=True)
    if "pss_kib" not in sample:
        raise RuntimeError(f"smaps_rollup unavailable for {role}")
    info = status(root)
    sample.update(pid=pid, role=role, born=int(stat[19]), sampled_s=time.monotonic() - began,
                  rss_anon_kib=int(info["RssAnon"].split()[0]),
                  fds=len(list((root / "fd").iterdir())), threads=int(info["Threads"]),
                  reaped_cpu_ticks=int(stat[13]) + int(stat[14]))
    assert start(pid) == sample["born"], ("retired while sampling", pid)
    return sample


def wait_retired(identities, missing_windows):
    assert all(born is not None for _, born in identities), "client died before close request"
    until = time.monotonic() + 6
    while True:
        live = [(pid, born) for pid, born in identities if start(pid) == born]
        if not live and missing_windows():
            return
        if time.monotonic() >= until:
            raise AssertionError(("unretired process or X window", live))
        time.sleep(.04)


def benchmark(s, argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=50)
    parser.add_argument("--tools", nargs="+", choices=s.system_tiles, default=["settings", "files"])
    args = parser.parse_args(argv)
    if not 1 <= args.rounds <= 500 or len(set(args.tools)) != len(args.tools):
        parser.error("choose 1..500 rounds and distinct tools")
    if not __debug__ or os.getenv("WD_ISOLATED") != "1" or any(
            name != "lo" for _, name in socket.if_nameindex()):
        parser.error("requires assertions, WD_ISOLATED=1 and a private network namespace")
    report = s.out / "lifecycle.json"
    if report.exists():
        parser.error("use a new output directory")
    runtime = s.home / "runtime"
    runtime.mkdir(mode=0o700)
    s.env.update(XDG_RUNTIME_DIR=str(runtime), XDG_STATE_HOME=str(s.home / ".local/state"),
                 TMPDIR=str(s.home))
    names = {host.key: name for name, host in s.hosts.items()}
    targets = [names[tool] for tool in args.tools]
    watched = [*targets, IMPORT]
    log = s.out / "smoke.log"
    ticks = os.sysconf("SC_CLK_TCK")
    try:
        schedstats = Path("/proc/sys/kernel/sched_schedstats").read_text().strip() == "1"
    except OSError:
        schedstats = False
    samples, intervals, observed = [], [], set()
    result = dict(rounds=args.rounds, tools=args.tools, ticks_per_second=ticks, schedstats=schedstats,
                  backend=s.env["SLINT_BACKEND"], geometry=s.run("xdotool", "getdisplaygeometry"),
                  binaries={program: library["sha256"](s.binary.with_name(program))
                            for program in {s.binary.name, *(s.hosts[n].program for n in [HOME, *watched])}},
                  samples=samples, idle=intervals, clean_shutdown=False,
                  scope="Session and direct UI children. Scheduling deltas count only threads at both endpoints. "
                        "No GPU image attribution, application permission audit or physical presentation timing.")
    began = time.monotonic()
    s.p = s.start()
    origin = s.wait(HOME, 12)
    live = {HOME: origin}

    def checkpoint():
        pending = report.with_suffix(".json.part")
        pending.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        pending.replace(report)

    def snapshot(stage, cycle=0):
        rows = [memory(pid, role, began) for pid, role in processes(s).items()]
        for name in [HOME, *watched]:
            assert s.clients(name) == ([live[name]] if name in live else []), (stage, name, live)
        observed.update((row["pid"], row["born"]) for row in rows)
        totals = {key: sum(row[key] for row in rows) for key in ("pss_kib", "rss_anon_kib", "fds")}
        samples.append(dict(stage=stage, cycle=cycle, elapsed_s=round(time.monotonic() - began, 3),
                            focused=s.active(), total=totals, processes=rows))
        return rows

    def idle(label, cycle=0):
        time.sleep(.5)  # Allow the return animation to finish before measuring.
        assert s.x.keyboard() == origin.window
        before = snapshot(label + "-start", cycle)
        previous = {row["pid"]: thread_counters(row["pid"], schedstats) for row in before}
        offset = log.stat().st_size
        mark = time.monotonic()
        time.sleep(8)
        seconds = time.monotonic() - mark
        with log.open("rb") as handle:
            handle.seek(offset)
            renders = Counter(parts[1].decode() for line in handle if len(parts := line.split()) == 4
                              and parts[0] == b"timing" and parts[2] == b"render")
        assert s.x.keyboard() == origin.window
        after = snapshot(label + "-end", cycle)
        old = {(r["pid"], r["born"]): r for r in before}
        usage = []
        for row in after:
            pid = row["pid"]
            initial = old.pop((pid, row["born"]), None)
            if initial is None:
                continue
            delta = changes(previous[pid], thread_counters(pid, schedstats))
            elapsed = row["sampled_s"] - initial["sampled_s"]
            cpu = (row["cpu_ticks"] - initial["cpu_ticks"]) * 100 / (elapsed * ticks)
            usage.append(dict(pid=pid, role=row["role"], one_core_pct=round(cpu, 3), **delta))
        intervals.append(dict(stage=label, seconds=seconds, renders=dict(renders), processes=usage,
                              retired_pids=[pid for pid, _ in old],
                              started_pids=sorted({r["pid"] for r in after} - {r["pid"] for r in usage})))

    def home(shortcut="ctrl+alt+h"):
        assert s.switch(HOME, shortcut) == origin, "Home was recreated"

    cursor = s.system_tiles[0]

    def activate(name):
        nonlocal cursor
        target = s.hosts[name].key
        s.system_tile(cursor, target)
        cursor = target
        client = s.switch(name, "Return")
        if name in live:
            assert client == live[name], ("hidden client replaced", name)
        live[name] = client
        return client

    idle("home")
    s.key("e", "e")
    for cycle in range(1, args.rounds + 1):
        for name in targets:
            activate(name)
            if cycle == 1:
                snapshot("first-" + s.hosts[name].key)
            home()
        snapshot("resident", cycle)
        if cycle == 1:
            # In the empty library Return creates an untouched draft. Previous
            # resumes it. Return on the Home tile would create another draft.
            s.key("q", "q")
            draft = live[IMPORT] = s.switch(IMPORT, "Return")
            snapshot("first-import")
            home()
            idle("all-hidden")
            assert s.switch(IMPORT, "ctrl+alt+Left") == draft
            proof = (draft.pid, start(draft.pid))
            home("Escape")
            wait_retired([proof], lambda: not s.clients(IMPORT))
            del live[IMPORT]
            s.key("e", "e")
        for name in targets:
            client = activate(name)
            if cycle == 1:
                snapshot("resume-" + s.hosts[name].key)
            assert s.owned(name, client) and s.x.keyboard() == client.window
            proof = (client.pid, start(client.pid))
            offset = log.stat().st_size
            s.x.request_close(client.window)  # WM_DELETE_WINDOW -> Command::Exit -> Session
            assert s.wait(HOME, after=offset) == origin
            wait_retired([proof], lambda: not s.clients(name))
            del live[name]
        snapshot("closed", cycle)
        if cycle == 1 or cycle % 5 == 0:
            checkpoint()
            print("lifecycle", cycle, samples[-1]["total"], flush=True)

    idle("after-close", args.rounds)
    s.stop()
    wait_retired(observed, lambda: not any(s.clients(name) for name in s.hosts))
    database = s.home / ".local/share/wdeck/library.sqlite"
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert not db.execute("SELECT 1 FROM workflow_tasks LIMIT 1").fetchone(), "draft left behind"
    result["first_process_kib"] = {
        row["role"]: {key: row[key] for key in ("pss_kib", "rss_anon_kib")}
        for sample in samples if sample["stage"].startswith("first-")
        for row in sample["processes"] if sample["stage"] == "first-" + row["role"].split(":")[0]
    }
    for stage in ("resident", "closed"):
        totals = [sample["total"] for sample in samples if sample["stage"] == stage]
        result[stage + "_change"] = {key: totals[-1][key] - value for key, value in totals[0].items()}
    result["clean_shutdown"] = True
    checkpoint()
    print(report, flush=True)
