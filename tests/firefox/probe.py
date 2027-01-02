#!/usr/bin/env python3
"""Firefox MV3 response-header ownership experiment. Run in a loopback-only namespace."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid
import zipfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from driver import check, emit, firefox, until
from site_fixture import BROWSER, DOCUMENTS, RULES, body, counts, site

ACTOR = "pages::download::tests::connection::probe::firefox_headers_owner"
SAVED = ("browser", "legacy", "closed", "both", "external")
EXT = "downloads@wdeck.local"


def package(root, s, observe, blocking=True):
    permissions = ["webRequest"]
    if blocking:
        permissions.append("webRequestBlocking")
    if not observe:
        permissions.append("nativeMessaging")
    manifest = {
        "manifest_version": 3, "name": "Local attachment test", "version": "1.0",
        "browser_specific_settings": {"gecko": {"id": EXT, "strict_min_version": "140.0",
            "data_collection_permissions": {"required": ["browsingActivity", "websiteContent", "websiteActivity"]}}},
        "incognito": "not_allowed", "permissions": permissions,
        "host_permissions": ["http://127.0.0.1/*"],
        "background": {"scripts": ["fixture.js", "headers.js"]},
    }
    config = dict(base=s.base, cdn=s.cdn, cases=RULES + BROWSER + DOCUMENTS, observe=observe, blocking=blocking,
                  profile=str(uuid.uuid4()), epoch=str(uuid.uuid4()))
    xpi = root / ("test.xpi" if blocking else "nonblocking.xpi")
    with zipfile.ZipFile(xpi, "w") as z:
        z.writestr("manifest.json", json.dumps(manifest))
        z.writestr("fixture.js", "const fixture = " + json.dumps(config) + ";")
        z.write(HERE / "headers.js", "headers.js")
        z.writestr("control.html", '<button id="pause">Pause</button><button id="resume">Resume</button>'
                   '<button id="idle">Idle</button><script src="control.js"></script>')
        z.writestr("control.js", 'document.onclick = e => browser.runtime.sendMessage(e.target.id);')
    return xpi


def events(s, name, step=None):
    return [e for e in s.events if e.get("name") == name and (not step or e["step"] == step)]


def loaded(m, script, *args):
    try:
        return m.script(script, *args)
    except RuntimeError as exc:
        if "javascript error" not in str(exc):
            raise
        return False  # transient document teardown during cross-process navigation


def page(m, s):
    if not loaded(m, "return location.href===arguments[0] && document.title==='Fixture links'", s.base):
        m.call("WebDriver:Navigate", url=s.base)
        until(lambda: loaded(m, "return document.title") == "Fixture links", "cannot open test page")


def evidence(s, name):
    records = [r for r in s.records if r["name"] == name or name == "redirect" and r["name"] == "cdn"]
    timeline = sorted(events(s, name), key=lambda e: e["at"])
    at = timeline[0]["at"] if timeline else 0
    emit("case", name=name, **counts(records),
         timeline=[{k: (v - at if k == "at" else v) for k, v in event.items()
                    if k not in ("boot", "name")} for event in timeline])


def reset(s, name):
    with s.lock:
        s.events[:] = [e for e in s.events if e.get("name") != name]
        s.records[:] = [r for r in s.records if r["name"] != name]


def observe(m, s, out, xpi):
    m.click("tiny")
    until(lambda: events(s, "tiny", "complete") and matching(out, body("tiny")), "nonblocking control failed")
    until(lambda: events(s, "tiny", "cancel"), "control callback did not return cancel")
    evidence(s, "tiny")
    emit("nonblocking", saved=True)
    reset(s, "tiny")
    reload_extension(m, s, xpi)
    for name in ("tiny", "direct.zip", "unknown", "redirect", "page", "login", "preview", "post", "script"):
        page(m, s)
        m.click(name)
        try:
            until(lambda: events(s, name, "complete") or events(s, name, "error"), "no terminal event", 6)
            time.sleep(.2)
            if name == "tiny":
                check(events(s, name, "error")[-1]["error"] == "NS_ERROR_ABORT"
                      and not events(s, name, "started") and matching(out, body(name)) == 1,
                      "blocking failed to prevent second browser save")
            else:
                check(events(s, name, "complete"), "unexpected cancellation")
        finally:
            evidence(s, name)
    emit("browser_files", count=len(list(out.iterdir())))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--idle", action="store_true", help="also wait for real MV3 event-page suspension")
    parser.add_argument("--firefox", type=Path, required=True)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--actor", type=Path)
    group.add_argument("--observe", action="store_true", help="API-only check without the native bridge")
    args = parser.parse_args()
    check({n for i, n in socket.if_nameindex()} == {"lo"}, "a loopback-only network namespace is required")
    check(os.geteuid() != 0, "run the isolated fixtures as an unprivileged user")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="ff-") as tmp, contextlib.ExitStack() as stack:
        root = Path(tmp).resolve()
        s = site(stack)
        xpi = package(root, s, args.observe)
        actor = None if args.observe else stack.enter_context(receiver(root, args.actor.resolve(), s))
        paths = actor.paths if actor else None
        with firefox(root, s, args.firefox.resolve(), paths) as m:
            reload_extension(m, s, package(root, s, True, False) if args.observe else xpi)
            page(m, s)
            if args.observe:
                observe(m, s, root / "out", xpi)
            else:
                exercise(m, s, actor, root / "out", xpi, args.idle)
    emit("done", temporary_files_removed=True)


class Receiver:
    def __init__(self, root, proc):
        self.root, self.proc, self.seq = root, proc, 0
        config = self.read("ready.json")
        self.paths = {key: Path(config[key]).resolve(strict=True) for key in ("home", "out", "runtime")}
        for path in self.paths.values():
            check(path.is_relative_to(root) and path != root, "receiver is outside test root")
        check((self.paths["runtime"] / "wdeck-downloads.sock").is_socket(), "no native socket")

    def read(self, name):
        path = self.root / name

        def poll():
            if path.exists():
                value = json.loads(path.read_bytes())
                path.unlink()
                return value
            check(self.proc.poll() is None, "receiver exited before " + name)

        return until(poll, "receiver timeout " + name, 20)

    def command(self, op="status"):
        self.seq += 1
        path = self.root / "cmd.new"
        path.write_text(json.dumps({"seq": self.seq, "op": op}))
        path.replace(self.root / "cmd.json")
        status = self.read("reply.json")
        check(status["seq"] == self.seq, "unexpected command sequence")
        return status


@contextlib.contextmanager
def receiver(root, binary, s):
    check(os.getenv("WD_ISOLATED") == "1" and os.getenv("WD_STORAGE_BIN"), "isolated Session test required")
    (root / "input.json").write_text(json.dumps({"rules": [s.base + name for name in RULES]}))
    env = dict(os.environ, WDECK_FIREFOX_PROBE=str(root), TMPDIR=str(root), HOME=str(root),
               XDG_CONFIG_HOME=str(root / "config"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_DATA_HOME=str(root / "data"), XDG_RUNTIME_DIR=str(root))
    with subprocess.Popen([binary, "--ignored", "--exact", ACTOR, "--nocapture"],
                          env=env, start_new_session=True, stdin=subprocess.DEVNULL) as proc:
        try:
            actor = Receiver(root, proc)
            yield actor
            actor.command("stop")
            check(proc.wait(10) == 0, "Session test failed")
        finally:
            if proc.poll() is None:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGTERM)
                try:
                    proc.wait(5)
                except subprocess.TimeoutExpired:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(proc.pid, signal.SIGKILL)


def control(m, s, action):
    before = len(events(s, None, action))
    m.chrome("""
      const p = WebExtensionPolicy.getByID(arguments[0]);
      window.openTrustedLinkIn(p.getURL("control.html"), "current");
    """, EXT)
    until(lambda: loaded(m, "return !!document.getElementById(arguments[0])", action), "no test button")
    m.click(action)
    until(lambda: len(events(s, None, action)) > before, "test action not received")
    page(m, s)


def files(path):
    result = {}
    for p in path.iterdir():
        with contextlib.suppress(FileNotFoundError):
            if p.is_file() and not p.is_symlink():
                result[p.name] = p.stat().st_size
    return result


def matching(path, data):
    found = 0
    for name, size in files(path).items():
        if size == len(data):
            with contextlib.suppress(FileNotFoundError):
                found += (path / name).read_bytes() == data
    return found


def terminal(s, name):
    return events(s, name, "complete") or events(s, name, "error")


def trigger(m, s, actor, name, outcome, before):
    concurrent = outcome == "both"
    if outcome == "tab":
        original = m.call("WebDriver:GetWindowHandle")
        tab = m.call("WebDriver:NewWindow", type="tab")
        m.call("WebDriver:SwitchToWindow", handle=tab["handle"])
        page(m, s)
    if name == "pair" or concurrent:
        m.click(name + "1")
        until(lambda: any(r["name"] == name for r in s.records), "missing first transfer")
        m.click(name + "2")
    else:
        m.click(name)
    if name in ("close", "disconnect") and outcome != "closed":
        until(lambda: events(s, name, "held") and len(events(s, name, "before")) == 1 + concurrent,
              "missing reservation or overlapping browser requests", 3)
        active = actor.command()
        check(1 <= active["held"] <= 1 + concurrent and active["tasks"] == before["tasks"]
              and active["pending"] == before["pending"], "wrong held, task or pending count before cancellation")
        if outcome == "tab":
            m.call("WebDriver:CloseWindow")
            m.call("WebDriver:SwitchToWindow", handle=original)
        else:
            actor.command(name)
        s.gate.set()


def check_result(s, actor, name, outcome, before, out, data):
    engine = actor.paths["out"]
    if name in ("lost", "delay", "legacy"):
        result = until(lambda: events(s, name, "query"), "missing result query")[-1]
        expected = {"lost": ["queued"], "delay": ["unknown", "rejected"], "legacy": ["pending"]}
        check(result["status"] in expected[name], "unexpected query result")
    if outcome in ("engine", "pending", "pause"):
        if name != "lost":
            result = until(lambda: events(s, name, "commit"), "missing commit")[-1]
            check(result["status"] == ("pending" if outcome == "pending" else "queued"), "wrong commit status")
        check(events(s, name, "cancel") and not events(s, name, "started")
              and events(s, name, "error")[-1]["error"] == "NS_ERROR_ABORT", "missing expected browser cancellation")
        if outcome == "engine":
            until(lambda: matching(engine, data), "no verified engine file", 20)
        if outcome == "pause":
            until(lambda: any(r["owner"] == "engine" and r["name"] == name and r["sent"] > 1024
                              for r in s.records), "worker never started")
            actor.command("close")
            until(lambda: actor.command()["paused"] > before["paused"], "close did not pause")
    elif outcome == "tab":
        error = until(lambda: events(s, name, "error"), "no error on tab close")[-1]
        check(error["error"] == "NS_BINDING_ABORTED" and not events(s, name, "cancel"),
              "tab close misclassified as extension cancellation")
        until(lambda: not actor.command()["held"], "tab close left a reservation")
    elif outcome == "both":
        until(lambda: len(events(s, name, "complete")) == 2 and matching(out, data) == 2,
              "concurrent authorized links did not fall back")
        check(len({e["key"] for e in events(s, name, "before")}) == 2 and
              not any(e["timeout"] for e in events(s, name, "pass")), "merged or expired concurrent links")
    elif name == "pair":
        until(lambda: len(events(s, name, "complete")) == 2, "pair did not finish")
        check(s.overlap and len({e["key"] for e in events(s, name, "before")}) == 2,
              "same URL was not concurrent")
        for n in (1, 2):
            until(lambda: matching(out, body(name + str(n))), "missing distinct browser bytes")
    elif name != "blob":
        until(lambda: terminal(s, name), "missing terminal browser event")
    if outcome in SAVED and name != "pair":
        until(lambda: matching(out, data), "no browser file for " + name)
    if outcome == "external":
        check(not events(s, name, "before")[-1]["source"] and not events(s, name, "held"),
              "unapproved source intercepted")
    if name == "delay":
        check(events(s, name, "pass")[-1]["timeout"], "slow reservation did not time out")
    if outcome == "closed":
        check(not events(s, name, "held"), "closed manager acquired a reservation")
    if name == "redirect":
        check(events(s, name, "redirect")[-1]["cdn"] and events(s, name, "follow") and
              events(s, name, "before")[0]["source"] and
              len({e["key"] for e in events(s, name, "headers")}) == 1, "redirect chain changed")


def exercise(m, s, actor, out, xpi, idle):
    engine = actor.paths["out"]

    def ready():
        configs = events(s, None, "config")
        return configs and configs[-1]["ready"]

    def verify(name, outcome, action=None):
        if outcome == "external":
            m.call("WebDriver:Navigate", url=s.cdn)
            until(lambda: loaded(m, "return document.title") == "Other origin", "no alternate origin")
        else:
            page(m, s)
        if action:
            actor.command(action)
        reset(s, name)
        if outcome == "closed":
            until(lambda: not ready(), "receiver still accepting reservations")
        elif outcome != "browser" or name in ("close", "delay", "disconnect"):
            until(ready, "receiver not accepting reservations")
        before = actor.command()
        browser_before = files(out)
        browser_count = len(browser_before)
        record_start = len(s.records)
        data = body("cdn" if name == "redirect" else name)
        engine_before = matching(engine, data)
        delivered = outcome == "engine"
        published = outcome in ("pending", "legacy")
        saved = outcome in SAVED
        concurrent = outcome == "both"
        s.gate.clear()
        try:
            trigger(m, s, actor, name, outcome, before)
            check_result(s, actor, name, outcome, before, out, data)
            # Also catch a late Firefox save after the expected terminal event.
            time.sleep(.15)
            state = actor.command()
            check(state["pending"] == before["pending"] + int(published), "wrong pending count")
            check(state["tasks"] == before["tasks"] + int(delivered or outcome == "pause"), "wrong task count")
            check(not state["held"], "stale held reservation")
            browser_after = files(out)
            received = len(browser_after) - browser_count
            check(received == (2 if name == "pair" or concurrent else int(saved)), "wrong Firefox file count")
            if saved and name != "pair":
                check(all((out / f).read_bytes() == data for f in browser_after.keys() - browser_before.keys()),
                      "wrong Firefox output bytes")
            rows = s.records[record_start:]
            browser_rows = [r for r in rows if r["owner"] == "browser"]
            expected = 0 if name == "blob" else 2 if name in ("pair", "redirect") or concurrent else 1
            check(len(browser_rows) == expected, "unexpected browser traffic")
            engine_rows = [r for r in rows if r["owner"] == "engine"]
            check(bool(engine_rows) == (delivered or outcome == "pause"), "unexpected engine traffic")
            if engine_rows:
                check(engine_rows[0]["start"] + 2 >= events(s, name, "error")[-1]["at"],
                      "engine started before browser cancellation")
            if delivered:
                probe = int(name != "unknown")
                check(len(engine_rows) == 1 + probe and sum(r["sent"] for r in engine_rows) == len(data) + probe,
                      "unexpected re-fetch or incomplete engine transfer")
            produced = matching(engine, data) - engine_before
            check(produced == int(delivered) and state["completed"] == before["completed"] + produced,
                  "wrong engine file or completed task count")
            first = events(s, name, "before")
            sample = time.time_ns() // 1000000 - first[0]["at"] if first else None
            emit("verified", name=name, outcome=outcome, browser_files=received, checked_ms=sample,
                 engine_files=produced, tasks=state["tasks"], completed=state["completed"],
                 pending=state["pending"], paused=state["paused"])
        finally:
            s.gate.set()
            evidence(s, name)
        if name in ("background", "ask", "slow") or outcome == "closed":
            actor.command("foreground")
        if name == "disconnect":
            reload_extension(m, s, xpi)
            until(ready, "no reconnect")

    until(ready, "no native handshake")
    verify("tiny", "external")
    for name in ("page", "preview", "login", "script"):
        verify(name, "document")
    for name in ("post", "blob", "once", "redirect", "pair"):
        verify(name, "browser")
    control(m, s, "pause")
    verify("tiny", "browser")
    check(events(s, "tiny", "paused"), "pause did not guard an allowed rule")
    control(m, s, "resume")
    if idle:
        sleep_test(m, s, lambda: verify("tiny", "engine"))
    else:
        verify("tiny", "engine")
    for name in ("direct.zip", "noext", "unknown", "lost"):
        verify(name, "engine")
    verify("background", "engine", "background")
    verify("delay", "browser", "delay")
    verify("close", "tab")
    verify("close", "both")
    verify("close", "closed")
    verify("disconnect", "browser")
    verify("slow", "pause")
    verify("ask", "pending", "ask")
    verify("legacy", "legacy", "legacy")


def reload_extension(m, s, xpi):
    before = len(events(s, None, "boot"))
    check(m.call("Addon:Install", path=str(xpi), temporary=True) == EXT, "reload failed")
    until(lambda: len(events(s, None, "boot")) > before, "no new extension page")


def sleep_test(m, s, download):
    control(m, s, "idle")
    previous = len(events(s, None, "boot"))

    def asleep():
        return m.chrome("""
            const p=WebExtensionPolicy.getByID(arguments[0]);
            return p.extension.backgroundState === "stopped";
        """, EXT)

    until(asleep, "event page did not suspend", 50)
    download()
    until(lambda: len(events(s, None, "boot")) > previous, "event page did not wake up")
    check(events(s, "tiny", "before")[-1]["boot"] == events(s, None, "boot")[-1]["boot"],
          "old event page handled request")
    emit("woke", browser_events=len(events(s, "tiny")), native_reconnected=True)


if __name__ == "__main__":
    main()
