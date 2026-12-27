#!/usr/bin/env python3
"""Use a real Home on a disposable X server. No session or user library."""
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest


class Showcase(unittest.TestCase):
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
            child = subprocess.Popen([program, "--showcase"], env=env, cwd=tmp)
            try:
                def x(*args):
                    return subprocess.check_output(["xdotool", *args], timeout=12)
                window = x("search", "--sync", "--onlyvisible", "--class", "^wdeck-home$").strip()
                self.assertTrue(window.isdigit())
                self.assertEqual(x("getwindowname", window.decode()).decode().strip(), "wDeck · 主页")
                x("windowfocus", "--sync", window.decode())
                time.sleep(.4)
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
