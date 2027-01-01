"""Start each shared-program host on a private Xvfb display using the matching IPC driver."""
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import runpy
import socket
import subprocess
import sys
import tempfile

from x11 import X11


driver = runpy.run_path(str(Path(__file__).resolve().parents[1] / "ui-smoke.py"))
send, read = driver["send"], driver["read"]


@contextmanager
def client(app, tmp, greeting):
    with ExitStack() as stack:
        link, child = socket.socketpair()
        stack.enter_context(link)
        stack.enter_context(child)
        link.settimeout(10)
        env = dict(os.environ, WDECK_PIPE="stdin", SLINT_BACKEND="winit-software")
        proc = subprocess.Popen([app], env=env, stdin=child, cwd=tmp)
        child.close()
        try:
            send(link, greeting)
            yield proc, link
        finally:
            if proc.poll() is None:
                try:
                    send(link, "Exit")
                    proc.wait(timeout=4)
                except (OSError, subprocess.TimeoutExpired):
                    proc.kill()
                    proc.wait()


def hello(role):
    return {"Hello": dict(role=role, theme={}, status={})}


def main(app):
    kinds = ["settings", "game", "saves", "layouts", "storage", "updates", "steam_list", "gallery", "downloads"]
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as hosts:
        x = X11(os.environ["DISPLAY"])
        hosts.callback(x.close)
        for invalid in [hello("files"), hello("shell"), hello({"app": "home"}), {"Ping": 1}]:
            with client(app, tmp, invalid) as (proc, link):
                assert proc.wait(timeout=5) != 0
        seen = set()
        for role, marker in [("home", 902611)] + [({"app": k}, 902617 + i) for i, k in enumerate(kinds)]:
            with ExitStack() as one:
                # Keep Home alive throughout so a management window cannot reuse its XID.
                proc, link = (hosts if role == "home" else one).enter_context(client(app, tmp, hello(role)))
                online = read(link)
                window = online["command"]["Online"]["window"]
                assert online["generation"] == 0 and online["seq"] == 1
                assert (proc.pid, window) not in seen
                seen.add((proc.pid, window))
                assert x.word(window, "_NET_WM_PID") == proc.pid
                assert x.word(window, "_WDECK_CLIENT") == x.word(window, "STEAM_GAME") == marker
                if role == "home":
                    home, home_link, home_window = proc, link, window
                else:
                    assert window != home_window and proc.pid != home.pid
                    send(home_link, {"Ping": marker})
                    assert read(home_link)["command"] == {"Pong": marker}
                send(link, {"Ping": 9})
                assert read(link)["command"] == {"Pong": 9}
        print("Verified Home and seven independent management hosts, including rejected greetings")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
