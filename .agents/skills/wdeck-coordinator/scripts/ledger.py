"""Local coordination for one wDeck Git common directory. No external actions."""
import argparse
import json
import re
import sqlite3
import subprocess
import sys
import time
import uuid
from pathlib import Path

DAY = 86400
STALE = 1800
KEEP = 256
BATCH = 32
DEVICES = {"odin3", "pocket-ds", "ally"}
SCOPES = DEVICES | {"main", "protocol", "ui", "loop", "db", "cargo", "release",
                    "input", "runtime", "storage", "device", "network", "import", "saves"}
SLOTS = {"handoff", "decisions"} | {"session." + s for s in SCOPES - DEVICES}
SCHEMA = """
CREATE TABLE job (
    id TEXT PRIMARY KEY, owner TEXT NOT NULL, rev TEXT NOT NULL, updated INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','ready','done','cancelled')),
    plan TEXT NOT NULL, intent TEXT NOT NULL, receipt TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '', takeover TEXT NOT NULL DEFAULT '', resources TEXT NOT NULL,
    closed_order INTEGER UNIQUE,
    CHECK ((closed_order IS NOT NULL) = (state IN ('done','cancelled')))
);
CREATE INDEX history ON job(closed_order) WHERE state IN ('done','cancelled');
CREATE TABLE held (scope TEXT PRIMARY KEY, job TEXT NOT NULL REFERENCES job(id));
CREATE TABLE pin (name TEXT PRIMARY KEY, rev TEXT NOT NULL, updated INTEGER NOT NULL, body TEXT NOT NULL);
PRAGMA user_version=1;
"""
CLOSED = "state IN ('done','cancelled')"


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def location():
    path = subprocess.check_output(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
        encoding="utf-8").strip()
    return Path(path).resolve(strict=True) / "wdeck-coordination.sqlite3"


def bounded(text, limit=1536):
    require(text.strip() and len(text.encode()) <= limit, f"expected 1..{limit} bytes")
    return text.strip()


def identity(text):
    require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}", text), "invalid id")
    return text


def collect(db, now, apply):
    # Newest KEEP are still subject to expiry. Drop only one bounded batch per write.
    ids = [r[0] for r in db.execute(f"""
        SELECT id FROM job WHERE {CLOSED} AND NOT EXISTS
            (SELECT 1 FROM held WHERE held.job=job.id)
            AND (updated < ? OR id NOT IN
                (SELECT id FROM job WHERE closed_order IS NOT NULL ORDER BY closed_order DESC LIMIT ?))
        ORDER BY closed_order LIMIT ?""", (now - 30 * DAY, KEEP, BATCH))]
    old = [r[0] for r in db.execute("""SELECT name FROM pin WHERE name LIKE 'session.%'
        AND updated < ? AND NOT EXISTS (SELECT 1 FROM held WHERE 'session.'||scope=pin.name)
        """, (now - 30 * DAY,))]
    if apply:
        db.executemany("DELETE FROM job WHERE id=?", [(key,) for key in ids])
        db.executemany("DELETE FROM pin WHERE name=?", [(key,) for key in old])
    return {"jobs": ids, "sessions": old, "applied": apply}


def fetch(db, key, now):
    row = db.execute("SELECT * FROM job WHERE id=?", (key,)).fetchone()
    require(row, "unknown or expired job, reconcile before creating another")
    result = dict(row)
    if result["state"] == "pending":
        result["previous_receipt"] = result.pop("receipt")
    result["scopes"] = [r[0] for r in db.execute("SELECT scope FROM held WHERE job=?", (key,))]
    result["stale"] = row["state"] in ("ready", "pending") and now - row["updated"] >= STALE
    return result


def execute(db, a, now):
    command = a.cmd
    rev = uuid.uuid4().hex
    if command == "gc":
        return collect(db, now, a.apply)
    if command == "list":
        require(0 <= a.page <= 1000000, "invalid page")
        order = "closed_order DESC" if a.history else "updated DESC,id DESC"
        rows = db.execute(f"""SELECT id,owner,updated,state FROM job
            WHERE {CLOSED if a.history else 'NOT (' + CLOSED + ')'}
            ORDER BY {order} LIMIT 17 OFFSET ?""", (a.page * 16,)).fetchall()
        return {"jobs": [dict(r) for r in rows[:16]], "has_more": len(rows) > 16,
                "held": dict(db.execute("SELECT scope,job FROM held")),
                "stale": [r[0] for r in db.execute(
                    f"SELECT id FROM job WHERE NOT ({CLOSED}) AND updated<=?", (now - STALE,))],
                "pins": [r[0] for r in db.execute("SELECT name FROM pin ORDER BY name")]}
    if command == "read":
        row = db.execute("SELECT * FROM pin WHERE name=?", (a.name,)).fetchone()
        return dict(row) if row else {"name": a.name, "rev": "new"}
    if command == "pin":
        require(a.name in SLOTS, "invalid pin name")
        body = bounded(a.body, 4096)
        if a.rev == "new":
            db.execute("INSERT INTO pin VALUES(?,?,?,?)", (a.name, rev, now, body))
        else:
            cursor = db.execute("UPDATE pin SET rev=?,updated=?,body=? WHERE name=? AND rev=?",
                                (rev, now, body, a.name, a.rev))
            require(cursor.rowcount, "stale pin revision")
        return {"name": a.name, "rev": rev}

    key = identity(a.id)
    if command == "get":
        return fetch(db, key, now)
    owner = identity(a.owner)
    if command == "begin":
        scopes = set(a.scopes)
        require(len(scopes & DEVICES) <= 1, "use one job per device")
        db.execute("""INSERT INTO job(id,owner,rev,updated,state,plan,intent,resources)
            VALUES(?,?,?,?,'pending',?,?,?)""",
                   (key, owner, rev, now, bounded(a.plan), bounded(a.intent), ",".join(sorted(scopes))))
        for scope in sorted(scopes):
            existing = db.execute("SELECT job FROM held WHERE scope=?", (scope,)).fetchone()
            if existing:
                raise ValueError(f"{scope} held by {existing[0]}")
            db.execute("INSERT INTO held VALUES(?,?)", (scope, key))
    else:
        job = fetch(db, key, now)
        require(job["state"] in ("pending", "ready"), "already closed")
        require((job["owner"], job["rev"]) == (owner, a.rev), "stale owner or revision")
        data = bounded(a.text)
        fields = {"updated": now, "rev": rev}
        if command == "adopt":
            require(a.new_owner != owner, "expected different owner")
            fields.update(owner=identity(a.new_owner), takeover=data)
        elif command == "note":
            fields.update(note=data)
        elif command == "prepare":
            require(job["state"] == "ready", "reconcile pending intent first")
            fields.update(state="pending", intent=data)
        elif command == "ack":
            require(job["state"] == "pending", "no pending intent")
            fields.update(state="ready", receipt=data)
        elif command == "close":
            require(job["state"] == "ready", "cannot release unresolved intent")
            # Wall time may jump backwards and multiple completions may share a second.
            seq = db.execute("SELECT coalesce(max(closed_order),0)+1 FROM job").fetchone()[0]
            fields.update(state=a.result, note=data, closed_order=seq)
            for device in DEVICES.intersection(job["scopes"]):
                db.execute("INSERT OR REPLACE INTO pin VALUES(?,?,?,?)",
                           ("device." + device, uuid.uuid4().hex, now, data))
            db.execute("DELETE FROM held WHERE job=?", (key,))
        else:
            raise ValueError(command)
        assignments = ",".join(field + "=?" for field in fields)
        db.execute(f"UPDATE job SET {assignments} WHERE id=?", (*fields.values(), key))
    return fetch(db, key, now)


def run(path, args, now=None):
    cmd = args.cmd
    write = cmd not in ("list", "get", "read") and (cmd != "gc" or args.apply)
    if cmd == "init":
        path.touch(exist_ok=False)
    else:
        require(path.is_file(), f"missing {path}, verify host and existing owners before init")
    db = sqlite3.connect(path.as_uri() + ("?mode=rw" if write else "?mode=ro"),
                         uri=True, timeout=5, isolation_level=None)
    db.row_factory = sqlite3.Row
    try:
        db.execute("PRAGMA foreign_keys=ON")
        if cmd == "init":
            db.executescript("BEGIN IMMEDIATE;\n" + SCHEMA + "\nCOMMIT;")
            return {"created": str(path)}
        db.execute("BEGIN IMMEDIATE" if write else "BEGIN")
        require(db.execute("PRAGMA user_version").fetchone()[0] == 1, "unexpected ledger version")
        now = int(time.time()) if now is None else now
        result = execute(db, args, now)
        if write and cmd != "gc":
            removed = collect(db, now, True)
            result["pruned"] = len(removed["jobs"]) + len(removed["sessions"])
        db.commit()
        return result
    finally:
        db.close()  # rolls back any incomplete transaction


def parse(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest="cmd", required=True)
    commands.add_parser("init")
    ls = commands.add_parser("list")
    ls.add_argument("--history", action="store_true")
    ls.add_argument("--page", type=int, default=0)
    commands.add_parser("gc").add_argument("--apply", action="store_true")
    commands.add_parser("read").add_argument("name")
    pin = commands.add_parser("pin")
    for name in ("name", "rev", "body"):
        pin.add_argument(name)
    commands.add_parser("get").add_argument("id")
    start = commands.add_parser("begin")
    for name in ("id", "owner", "plan", "intent"):
        start.add_argument(name)
    start.add_argument("scopes", choices=sorted(SCOPES), nargs="+")
    for name in ("adopt", "note", "prepare", "ack", "close"):
        sub = commands.add_parser(name)
        for field in ("id", "owner", "rev"):
            sub.add_argument(field)
        if name == "adopt":
            sub.add_argument("new_owner")
        if name == "close":
            sub.add_argument("result", choices=["done", "cancelled"])
        sub.add_argument("text")
    return cli.parse_args(argv)


if __name__ == "__main__":
    try:
        # Windows pipes may use a different code page than the PowerShell reader.
        print(json.dumps(run(location(), parse()), ensure_ascii=True))
    except (OSError, ValueError, sqlite3.Error, subprocess.CalledProcessError) as error:
        sys.exit(f"ledger stopped: {ascii(str(error))}")
