#!/usr/bin/env python3
"""Use a real Home on a disposable X server. No session or user library."""
import json
import os
import socket
import struct
from pathlib import Path
import subprocess
import tempfile
import time
import unittest


class Showcase(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("WD_ISOLATED") == "1", "requires an isolated display")
    def test_old_handshake_is_refused(self):
        home = Path(os.environ["WD_SHOWCASE_BIN"]).resolve().with_name("wdeck-home")
        with tempfile.TemporaryDirectory() as tmp:
            channel, child = socket.socketpair()
            with channel, child, subprocess.Popen([home], cwd=tmp, stdin=child,
                    env=dict(os.environ, WDECK_PIPE="stdin", HOME=tmp), stderr=subprocess.PIPE) as ui:
                data = json.dumps({"Hello": dict(role="home", theme={}, status={})}).encode()
                channel.sendall(struct.pack("<HI", 1, len(data)) + data)
                channel.shutdown(socket.SHUT_WR)
                _, err = ui.communicate(timeout=5)
                self.assertNotEqual(ui.returncode, 0)
                self.assertIn(b"incompatible protocol", err)

    @unittest.skipUnless(os.environ.get("WD_ISOLATED") == "1", "requires an isolated display")
    def test_preview(self):
        program = Path(os.environ["WD_SHOWCASE_BIN"]).resolve()
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            home = base / "empty"
            home.mkdir(mode=0o700)
            env = dict(os.environ, HOME=str(home), XDG_DATA_HOME=str(home / "data"),
                       XDG_CONFIG_HOME=str(home / "config"), XDG_STATE_HOME=str(home / "state"),
                       XDG_CACHE_HOME=str(home / "cache"), WDECK_MANAGED="1",
                       WDECK_PLATFORM="gamescope-x86_64")
            env["WDECK_TIMING"] = "1"
            output = base / "showcase.log"
            with output.open("wb") as log:
                child = subprocess.Popen([program, "--showcase"], env=env, cwd=tmp, stderr=log)
            try:
                def x(*args):
                    return subprocess.check_output(["xdotool", *args], timeout=12)
                window = x("search", "--sync", "--onlyvisible", "--class", "^wdeck-home$").strip()
                self.assertTrue(window.isdigit())
                self.assertEqual(x("getwindowname", window.decode()).decode().strip(), "wDeck · 主页")
                x("windowfocus", "--sync", window.decode())
                until = time.monotonic() + 8
                while b"timing home input-ready " not in output.read_bytes():
                    self.assertIsNone(child.poll())
                    self.assertLess(time.monotonic(), until, "showcase did not commit a frame")
                    time.sleep(.02)
                x("key", "--delay", "100", "Right", "Right", "Return")
                time.sleep(.3)
                self.assertIsNone(child.poll())
                x("key", "--delay", "80", "Escape")
                self.assertEqual(child.wait(6), 0)
                self.assertFalse((home / "data" / "wdeck").exists())
                self.assertFalse((home / ".local").exists())
                self.assertFalse(list(home.rglob("*.sqlite")))
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()


if __name__ == "__main__":
    unittest.main()
