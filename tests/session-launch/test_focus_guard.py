#!/usr/bin/env python3
"""The passive native fixture and the input driver have different permissions."""
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import MagicMock, patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/check-focus"))
import focus_check as check


class WindowGuard(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name) / "fixture"
        self.folder.mkdir(mode=0o700)
        self.beat = self.folder.parent / "heartbeat"
        self.pid = os.getpid()
        self.beat.write_text(f"{self.pid} 1\n")
        self.beat.chmod(0o600)
        self.cfg = dict(kind="managed", pid=self.pid, start=check.process_stat(self.pid)[0],
                        heartbeat=str(self.beat), display=":5")
        self.env = dict(DISPLAY=":5", WDECK_GAME_RUN_ID=str(uuid.uuid4()))

    def probe(self, *, comm="wdeck-session", **changes):
        with patch.dict(os.environ, self.env, clear=True), patch.object(Path, "read_text", autospec=True,
                side_effect=self.read_proc(comm)), patch.object(check, "executable_name", side_effect=PermissionError), \
                patch.object(check, "read_environment", side_effect=PermissionError):
            check.guard_window(self.folder, self.cfg | changes)
            check.executable_name.assert_not_called()
            check.read_environment.assert_not_called()

    def read_proc(self, comm):
        original = Path.read_text
        return lambda path: comm if path == Path(f"/proc/{self.pid}/comm") else original(path)

    def test_passive_only_inside_game(self):
        self.probe()
        self.env["WDECK_APP_RUN_ID"] = self.env.pop("WDECK_GAME_RUN_ID")
        self.probe()
        with patch.object(check, "read_environment", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                check.session_for(self.pid)
            with patch.object(check, "executable_name", return_value="wdeck-session"), self.assertRaises(PermissionError):
                check.guard_session(self.cfg, check_heartbeat=True)
        with patch.object(check, "executable_name", side_effect=PermissionError), self.assertRaises(PermissionError):
            check.guard_session(self.cfg)

    def test_changed_context(self):
        for changes in (dict(start=0), dict(comm="other"), dict(kind="other"), dict(display=":6"),
                        dict(heartbeat=str(self.folder / "heartbeat"))):
            with self.subTest(changes=changes), self.assertRaises(check.Refused):
                self.probe(**changes)

    def test_invalid_heartbeat(self):
        for data in ("0 1", f"{self.pid} 0", f"{self.pid} 1 stale"):
            self.beat.write_text(data)
            with self.assertRaises(check.Refused):
                self.probe()
        self.beat.write_text(f"{self.pid} 2")
        stale = time.time() - 90
        os.utime(self.beat, (stale, stale))
        with self.assertRaises(check.Refused):
            self.probe()
        target = self.beat.rename(self.folder / "renamed")
        self.beat.symlink_to(target)
        with self.assertRaises(OSError):
            self.probe()

    def test_launch_owner_must_be_unique(self):
        other = dict(WDECK_APP_RUN_ID=str(uuid.uuid4()))
        for env in ({}, self.env | other, dict(WDECK_APP_RUN_ID=str(uuid.UUID(int=0))),
                    dict(WDECK_GAME_RUN_ID="invalid")):
            with self.assertRaises((check.Refused, ValueError)):
                check.launch_token(env)


class ResidentWindows(unittest.TestCase):
    def player(self, role):
        x = MagicMock()
        x.children.return_value = [1001]
        x.attrs.return_value = SimpleNamespace(map_state=2, window_class=1, width=800, height=600)
        x.word.side_effect = lambda w, name: {check.UI_MARKER: role, "_NET_WM_PID": 221}[name]
        x.keyboard.return_value = 1001
        x.graphics.return_value = (1002, 99)
        x.codes = {"left": 113}
        return check.Trial(x, None, {"pid": 200, "app_ids": {"A": 99}}, {"A": {"window": 1002}}, 1)

    def test_resident_window_is_not_a_keyboard_target(self):
        for role, name in [(902612, "wdeck-files"), (902613, "wdeck-import")]:
            player = self.player(role)
            with self.subTest(role=role), patch.object(check, "descendant", return_value=True), \
                    patch.object(check, "executable_name", return_value=name), \
                    patch.object(check, "process_stat", return_value=(10, 200)) as stat:
                player.verify_windows()
                with patch.object(player.record, "complete"), patch.object(player, "check_scope"), \
                        patch.object(check, "guard_session"):
                    for target in (None, check.SHELL, check.SWITCHER, role):
                        with self.assertRaises(check.Refused):
                            player.batch("A", "left", ui=target)
                self.assertEqual(player.sent, 0)
                player.x.inject.assert_not_called()
                stat.return_value = (11, 200)
                with self.assertRaises(check.Refused):
                    player.verify_windows()

    def test_wrong_owner_or_binary(self):
        for related, name in [(False, "wdeck-import"), (True, "other")]:
            with patch.object(check, "descendant", return_value=related), \
                    patch.object(check, "executable_name", return_value=name), self.assertRaises(check.Refused):
                self.player(902613).verify_windows()


if __name__ == "__main__":
    unittest.main()
