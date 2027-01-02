"""Minimal Marionette client for an isolated, temporary Firefox installation."""

import contextlib
import json
import signal
import socket
import subprocess
import time
from pathlib import Path

TIMEOUT = 12


def emit(stage, **data):
    print(json.dumps(dict(stage=stage, **data), ensure_ascii=False), flush=True)


def check(value, error):
    if not value:
        raise RuntimeError(error)
    return value


def until(test, error, seconds=TIMEOUT):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = test()
        if value:
            return value
        time.sleep(.08)
    raise RuntimeError(error)


class Marionette:
    def __init__(self, sock):
        self.sock = sock
        self.seq = 0
        self.input = sock.makefile("rb")
        greeting = self.receive()
        check(greeting.get("marionetteProtocol") == 3, "unexpected Marionette protocol")

    def receive(self):
        prefix = b""
        while True:
            c = self.input.read(1)
            if c == b":":
                break
            check(c.isdigit() and len(prefix) < 8, "invalid or closed Marionette stream")
            prefix += c
        size = int(prefix)
        check(0 < size <= 2**22, "unexpected Marionette packet size")
        return json.loads(self.input.read(size))

    def call(self, name, **args):
        self.seq += 1
        data = json.dumps([0, self.seq, name, args], ensure_ascii=False).encode()
        self.sock.sendall(str(len(data)).encode() + b":" + data)
        while True:
            result = self.receive()
            if result[0] != 2:
                break
        kind, seq, err, value = result
        check(kind == 1 and seq == self.seq, "Marionette response out of order")
        if err:
            raise RuntimeError(name + " " + str(err.get("error")))
        if isinstance(value, dict) and "value" in value:
            return value["value"]
        return value

    def script(self, js, *args):
        return self.call("WebDriver:ExecuteScript", script=js, args=args, newSandbox=True)

    def click(self, link, button=0):
        x, y = self.script("""
        const link = document.getElementById(arguments[0]);
        link.scrollIntoView({block:"center"});
        const r = link.getBoundingClientRect();
        return [Math.floor(r.x + r.width/2), Math.floor(r.y + r.height/2)];
        """, link)
        self.call("WebDriver:PerformActions", actions=[{
            "type": "pointer", "id": "testmouse", "parameters": {"pointerType": "mouse"},
            "actions": [{"type": "pointerMove", "duration": 40, "origin": "viewport", "x": x, "y": y},
                        {"type": "pointerDown", "button": button},
                        {"type": "pointerUp", "button": button}]}])

    def chrome(self, script, *args):
        self.call("Marionette:SetContext", value="chrome")
        try:
            return self.script(script, *args)
        finally:
            self.call("Marionette:SetContext", value="content")


def configure(root, port, web, paths):
    for name in ("profile", "out", "run", "cache", "data", "config", "tmp"):
        (root / name).mkdir(mode=0o700, exist_ok=True)
    env = dict(PATH="/usr/bin:/bin", HOME=str(root), LANG="C.UTF-8", TMPDIR=str(root / "tmp"),
               XDG_RUNTIME_DIR=str(root / "run"), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"),
               MOZ_HEADLESS="1", MOZ_REMOTE_ALLOW_SYSTEM_ACCESS="1", MOZ_NO_REMOTE="1", MOZ_CRASHREPORTER_DISABLE="1",
               MOZ_DISABLE_NONLOCAL_CONNECTIONS="1", MOZ_HEADLESS_WIDTH="1120", MOZ_HEADLESS_HEIGHT="800",
               DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(root / "run" / "no-bus"))
    if paths:
        env.update(HOME=str(paths["home"]), XDG_RUNTIME_DIR=str(paths["runtime"]),
                   XDG_CONFIG_HOME=str(paths["home"] / ".config"))
    prefs = {
        "marionette.port": port, "browser.shell.checkDefaultBrowser": False,
        "browser.startup.page": 0, "browser.startup.homepage": "about:blank",
        "browser.startup.homepage_override.mstone": "ignore", "browser.aboutwelcome.enabled": False,
        "browser.newtabpage.enabled": False, "browser.download.dir": str(root / "out"),
        "browser.download.folderList": 2, "browser.download.useDownloadDir": True,
        "browser.download.alwaysOpenPanel": False, "browser.download.always_ask_before_handling_new_types": False,
        "browser.helperApps.neverAsk.saveToDisk": "application/octet-stream",
        "browser.download.manager.showWhenStarting": False, "browser.download.start_downloads_in_tmp_dir": False,
        "network.proxy.type": 1, "network.proxy.no_proxies_on": "127.0.0.1,localhost",
        "network.proxy.http": "127.0.0.1", "network.proxy.http_port": web.server_port,
        "network.proxy.ssl": "127.0.0.1", "network.proxy.ssl_port": web.server_port,
        "network.proxy.failover_direct": False, "network.dns.disablePrefetch": True,
        "network.prefetch-next": False, "network.predictor.enabled": False,
        "network.trr.mode": 5, "network.connectivity-service.enabled": False,
        "network.captive-portal-service.enabled": False, "network.http.speculative-parallel-limit": 0,
        "browser.safebrowsing.downloads.remote.enabled": False, "extensions.update.enabled": False,
        "extensions.systemAddon.update.enabled": False, "app.update.auto": False,
        "datareporting.healthreport.uploadEnabled": False, "datareporting.policy.dataSubmissionEnabled": False,
        "toolkit.telemetry.enabled": False, "toolkit.telemetry.server": "data:,",
        "services.settings.server": "data:,", "app.normandy.enabled": False,
        "browser.discovery.enabled": False, "browser.urlbar.suggest.searches": False,
        "browser.tabs.warnOnClose": False, "browser.warnOnQuitShortcut": False,
    }
    (root / "profile" / "user.js").write_text("".join(
        f'user_pref("{name}", {json.dumps(val)});\n' for name, val in prefs.items()))
    return env


@contextlib.contextmanager
def firefox(root, web, binary, paths):
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
        env = configure(root, port, web, paths)
    args = [binary, "--headless", "--no-remote", "--new-instance", "--profile", str(root / "profile"),
            "--marionette", "--remote-allow-system-access", "about:blank"]
    with open(root / "browser.log", "wb") as log:
        proc = subprocess.Popen(args, cwd=root, env=env, stdin=subprocess.DEVNULL, stdout=log,
                                stderr=log, start_new_session=True)

        def connect():
            check(proc.poll() is None, "new isolated Firefox exited before Marionette startup")
            try:
                return socket.create_connection(("127.0.0.1", port), .2)
            except OSError:
                return None

        try:
            with until(connect, "new isolated Firefox did not start Marionette", 35) as sock:
                sock.settimeout(30)
                m = Marionette(sock)
                with m.input:
                    caps = m.call("WebDriver:NewSession", capabilities={
                        "alwaysMatch": {"pageLoadStrategy": "none", "browserName": "firefox"}})["capabilities"]
                    check(Path(caps["moz:profile"]).resolve() == (root / "profile").resolve(), "wrong Firefox profile")
                    check(caps.get("moz:headless") is not False, "unexpected non-headless Firefox")
                    emit("firefox", version=caps["browserVersion"], build=caps.get("moz:buildID"), private_home=True)
                    try:
                        yield m
                    finally:
                        with contextlib.suppress(Exception):
                            sock.settimeout(4)
                            m.call("Marionette:Quit", flags=["eForceQuit"])
        finally:
            for sig in (signal.SIGTERM, signal.SIGKILL):
                try:
                    proc.wait(timeout=4)
                    break
                except subprocess.TimeoutExpired:
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(proc.pid, sig)
            proc.wait(timeout=4)
