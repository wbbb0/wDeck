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
import zipfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from driver import check, emit, firefox, until
from site_fixture import ATTACHMENTS, BROWSER, DOCUMENTS, body, counts, site

ACTOR = "pages::download::tests::connection::probe::firefox_headers_owner"
OBSERVER = "observer@wdeck.invalid"
EXT = "downloads@wdeck.local"


def observer(root, s, observe, blocking=False):
    permissions = ["webRequest"]
    if blocking:
        permissions.append("webRequestBlocking")
    manifest = {
        "manifest_version": 3, "name": "Local attachment test", "version": "1.0",
        "browser_specific_settings": {"gecko": {"id": OBSERVER, "strict_min_version": "140.0",
            "data_collection_permissions": {"required": ["browsingActivity", "websiteContent", "websiteActivity"]}}},
        "incognito": "not_allowed", "permissions": permissions,
        "host_permissions": ["http://127.0.0.1/*"],
        "background": {"scripts": ["fixture.js", "headers.js"]},
    }
    config = dict(base=s.base, cdn=s.cdn, cases=ATTACHMENTS + BROWSER + DOCUMENTS,
                  observe=observe, blocking=blocking)
    xpi = root / ("test.xpi" if blocking else "nonblocking.xpi")
    with zipfile.ZipFile(xpi, "w") as z:
        z.writestr("manifest.json", json.dumps(manifest))
        z.writestr("fixture.js", "const fixture = " + json.dumps(config) + ";")
        z.write(HERE / "headers.js", "headers.js")
    return xpi


def package(root, source, major="3"):
    # The production script files and manifest are copied byte for byte.
    # Only this temporary, unsigned test archive includes a permission button.
    manifest = json.loads((source / "manifest.json").read_bytes())
    check(manifest["version"].split(".")[0] == major and manifest["incognito"] == "not_allowed",
          "unexpected Firefox source version")
    xpi = root / ("production-" + major + ".xpi")
    with zipfile.ZipFile(xpi, "w") as z:
        for name in ("manifest.json", "pause.js" if major == "3" else "downloads.js", "capture.js", "background.js",
                     "panel.html", "panel.css", "panel.js"):
            z.write(source / name, name)
        z.writestr("control.html", '<button id="grant">Grant</button><button id="remove">Revoke</button>'
                   '<button id="audit">Audit</button>'
                   '<script src="control.js"></script>')
        z.writestr("control.js", """
          const origins = ["http://127.0.0.1/*"];
          document.onclick = async event => {
            if (event.target.id === "grant") {
              await browser.permissions.request({origins});
              const {profile, epoch} = await browser.storage.local.get(["profile", "epoch"]);
              if (profile && epoch) await browser.storage.local.set({fixtureProfile: profile});
            } else if (event.target.id === "audit") {
              const old = await browser.storage.local.get(["profile", "epoch", "fixtureProfile"]);
              if (!old.profile || old.profile !== old.fixtureProfile || old.epoch) {
                document.title = "migration failed";
                return;
              }
            } else await browser.permissions.remove({origins});
            document.title = await browser.permissions.contains({origins}) ? "on" : "off";
          };
        """)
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
    install_observer(m, s, xpi)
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
    parser.add_argument("--source", type=Path,
                        default=HERE.parents[1] / "apps/session/src/downloads/firefox/extension")
    parser.add_argument("--previous", type=Path, help="also upgrade a disposable copy of the v2 extension")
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
        actor = None if args.observe else stack.enter_context(receiver(root, args.actor.resolve()))
        with firefox(root, s, args.firefox.resolve(), actor.paths if actor else None) as m:
            install_observer(m, s, observer(root, s, args.observe))
            page(m, s)
            if args.observe:
                observe(m, s, root / "out", observer(root, s, True, True))
            else:
                if args.previous:
                    previous = package(root, args.previous, "2")
                    check(m.call("Addon:Install", path=str(previous), temporary=True) == EXT, "v2 install failed")
                    permission(m, s, "grant")
                exercise(m, s, actor, root / "out", package(root, args.source), args.idle, args.previous)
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

    def command(self, op="status", **options):
        self.seq += 1
        path = self.root / "cmd.new"
        path.write_text(json.dumps({"seq": self.seq, "op": op, **options}))
        path.replace(self.root / "cmd.json")
        status = self.read("reply.json")
        check(status["seq"] == self.seq, "unexpected command sequence")
        return status


@contextlib.contextmanager
def receiver(root, binary):
    check(os.getenv("WD_ISOLATED") == "1" and os.getenv("WD_STORAGE_BIN"), "isolated Session test required")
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


def extension_page(m, name):
    m.chrome("""
      const p = WebExtensionPolicy.getByID(arguments[0]);
      window.openTrustedLinkIn(p.getURL(arguments[1]), "current");
    """, EXT, name)


def permission(m, s, action):
    extension_page(m, "control.html")
    until(lambda: loaded(m, "return !!document.getElementById(arguments[0])", action), "no permission button")
    m.click(action)

    def confirm():
        if loaded(m, "return document.title === 'on'"):
            return True
        return m.chrome("""
          const panel = window.PopupNotifications.panel;
          if (panel.state !== "open") return false;
          const prompt = [...panel.querySelectorAll("popupnotification")].find(
            el => !el.hidden && el.id === "addon-webext-permissions-notification");
          if (!prompt?.button || prompt.button.disabled) return false;
          prompt.button.click();
          return true;
        """)

    if action == "grant":
        until(confirm, "no Firefox permission prompt")
    expected = "on" if action == "grant" else "off"
    until(lambda: loaded(m, "return document.title") == expected, "permission did not change")
    page(m, s)


def toggle_pause(m, s, paused):
    extension_page(m, "panel.html")
    until(lambda: loaded(m, """
        const item = document.querySelector("#all input:not(:disabled)");
        if (!item) return false;
        item.id = "pause-test";
        return item.checked !== arguments[0];
    """, paused), "pause control not ready")
    m.click("pause-test")
    until(lambda: loaded(m, """
        const item = document.getElementById("pause-test");
        return item && !item.disabled && item.checked === arguments[0];
    """, paused), "pause setting not confirmed")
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


def install_observer(m, s, xpi):
    previous = len(events(s, None, "boot"))
    check(m.call("Addon:Install", path=str(xpi), temporary=True) == OBSERVER, "observer failed to load")
    until(lambda: len(events(s, None, "boot")) > previous, "no observer event page")


def install(m, actor, xpi):
    check(m.call("Addon:Install", path=str(xpi), temporary=True) == EXT, "production add-on failed to load")
    until(lambda: actor.command()["ready"], "production add-on did not connect")


def suspend(m, actor):
    # Exhaust the first two short reconnect delays. No privileged event-page
    # termination or adjustment of the browser's idle threshold.
    for _ in range(2):
        actor.command("disconnect")
        until(lambda: actor.command()["ready"], "no reconnect", 25)
    actor.command("disconnect")
    until(lambda: m.chrome("""
      return WebExtensionPolicy.getByID(arguments[0]).extension.backgroundState === "stopped";
    """, EXT), "event page did not suspend", 50)
    emit("suspended")


def trigger(m, s, actor, name, outcome):
    if name == "pair":
        m.click("pair1")
        until(lambda: any(r["name"] == "pair" for r in s.records), "missing first transfer")
        m.click("pair2")
    elif outcome == "tab":
        original = m.call("WebDriver:GetWindowHandle")
        tab = m.call("WebDriver:NewWindow", type="tab")
        m.call("WebDriver:SwitchToWindow", handle=tab["handle"])
        page(m, s)
        actor.command("delay", ms=360)
        m.click(name)
        until(lambda: events(s, name, "headers"), "no headers for tab closure")
        m.call("WebDriver:CloseWindow")
        m.call("WebDriver:SwitchToWindow", handle=original)
    else:
        m.click(name)


def check_browser(s, out, name, outcome):
    if name == "pair":
        until(lambda: len(events(s, name, "complete")) == 2, "pair did not finish")
        check(s.overlap and len({e["key"] for e in events(s, name, "before")}) == 2,
              "same URL was not concurrent")
        for n in (1, 2):
            until(lambda: matching(out, body(name + str(n))), "missing distinct browser bytes")
        return
    if name == "blob":
        return
    until(lambda: terminal(s, name), "missing terminal browser event")
    if outcome in ("engine", "pending", "pause", "tab"):
        expected = "NS_BINDING_ABORTED" if outcome == "tab" else "NS_ERROR_ABORT"
        check(not events(s, name, "started") and events(s, name, "error")
              and events(s, name, "error")[-1]["error"] == expected, "unexpected browser cancellation")
    else:
        check(events(s, name, "complete"), "browser did not complete")
    if name == "redirect":
        check(events(s, name, "redirect")[-1]["cdn"] and events(s, name, "follow")
              and events(s, name, "before")[0]["source"]
              and len({e["key"] for e in events(s, name, "headers")}) == 1, "redirect chain changed")


def exercise(m, s, actor, out, xpi, idle, previous):
    engine = actor.paths["out"]

    def verify(name, outcome, op=None, **options):
        page(m, s)
        reset(s, name)
        if op:
            actor.command(op, **options)
        before = actor.command()
        browser_before = files(out)
        record_start = len(s.records)
        data = body("cdn" if name == "redirect" else name)
        engine_before = matching(engine, data)
        delivered = outcome == "engine"
        saved = 2 if name == "pair" else int(outcome == "browser")
        committed = outcome in ("pending", "engine", "pause")
        try:
            trigger(m, s, actor, name, outcome)
            check_browser(s, out, name, outcome)
            if delivered:
                until(lambda: matching(engine, data) > engine_before, "no verified engine file", 20)
            if saved and name != "pair":
                until(lambda: len(files(out)) > len(browser_before) and matching(out, data), "no browser file")
            if outcome == "pause":
                until(lambda: any(r["owner"] == "engine" and r["name"] == name and r["sent"] > 1024
                                  for r in s.records), "worker never started")
                actor.command("close")
                until(lambda: actor.command()["paused"] > before["paused"], "close did not pause")
            if op == "delay" or outcome == "tab":
                until(lambda: actor.command()["abort"] > before["abort"], "reservation not withdrawn", 4)
            if op == "drop":
                until(lambda: actor.command()["query"] > before["query"], "commit reply not reconciled")
            # Catch late Firefox saves and allow the actor to finish publishing.
            time.sleep(.2)
            state = actor.command()
            if state["held"]:
                until(lambda: not actor.command()["held"], "stale reservation")
                state = actor.command()
            wire = {k: state[k] - before[k] for k in ("reserved", "abort", "commit", "query")}
            check(state["pending"] == before["pending"] + int(outcome == "pending"), "wrong pending count")
            check(state["tasks"] == before["tasks"] + int(delivered or outcome == "pause"), "wrong task count")
            check(wire["commit"] == int(committed), "wrong commit count")
            if committed or op == "interrupt":
                check(wire["reserved"] == 1, "missing successful reservation")
            if op == "delay":
                check(wire["abort"] == 1, "late reservation not aborted")
            if op == "drop":
                check(wire["query"] == 1, "unexpected query count")
            browser_after = files(out)
            received = len(browser_after) - len(browser_before)
            check(received == saved, "wrong Firefox file count")
            if saved and name != "pair":
                check(all((out / f).read_bytes() == data for f in browser_after.keys() - browser_before.keys()),
                      "wrong Firefox output bytes")
            rows = s.records[record_start:]
            browser_rows = [r for r in rows if r["owner"] == "browser"]
            expected = 0 if name == "blob" else 2 if name in ("pair", "redirect") else 1
            check(len(browser_rows) == expected, "unexpected browser traffic")
            workers = [r for r in rows if r["owner"] == "engine"]
            check(len(workers) == int(delivered or outcome == "pause"), "unexpected engine traffic")
            if workers:
                check(workers[0]["start"] + 2 >= events(s, name, "error")[-1]["at"],
                      "engine started before browser cancellation")
                check(not workers[0]["range"], "unexpected range probe for an unknown link")
            if delivered:
                check(workers[0]["sent"] == len(data), "wrong engine transfer size")
            produced = matching(engine, data) - engine_before
            check(produced == int(delivered) and state["completed"] == before["completed"] + produced,
                  "wrong engine file or completed task count")
            first = events(s, name, "before")
            sample = time.time_ns() // 1000000 - first[0]["at"] if first else None
            emit("verified", name=name, outcome=outcome, browser_files=received, checked_ms=sample,
                 engine_files=produced, tasks=state["tasks"], completed=state["completed"],
                 pending=state["pending"], paused=state["paused"], wire=wire)
        finally:
            evidence(s, name)

    install(m, actor, xpi)
    if previous:
        permission(m, s, "audit")
        emit("upgrade", same_profile=True, old_permission=False)
    verify("tiny", "browser")
    permission(m, s, "grant")
    for name in ("page", "preview", "login", "script"):
        verify(name, "document")
    for name in ("post", "blob", "once", "html.zip", "pair"):
        verify(name, "browser")
    toggle_pause(m, s, True)
    verify("tiny", "browser")
    toggle_pause(m, s, False)
    if idle:
        suspend(m, actor)
    verify("tiny", "engine")
    for name in ("direct.zip", "noext", "unknown", "safe", "redirect"):
        verify(name, "engine")
    verify("lost", "engine", "drop")
    verify("background", "engine", "background")
    actor.command("foreground")
    verify("delay", "browser", "delay")
    verify("close", "tab")
    verify("close", "browser", "interrupt", kind="close")
    verify("close", "browser")
    actor.command("foreground")
    verify("disconnect", "browser", "interrupt", kind="disconnect")
    install(m, actor, xpi)
    permission(m, s, "grant")
    verify("slow", "pause")
    actor.command("foreground")
    verify("ask", "pending", "ask")
    actor.command("foreground")
    permission(m, s, "remove")
    verify("tiny", "browser")


if __name__ == "__main__":
    main()
