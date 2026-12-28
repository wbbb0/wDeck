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
import ui_check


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


class ActiveSeat(unittest.TestCase):
    def test_only_the_current_local_unlocked_session_is_eligible(self):
        dbus = MagicMock()
        dbus.DBusException = RuntimeError
        dbus.SystemBus.return_value.get_name_owner.return_value = ':1.1'
        props = dbus.Interface.return_value
        props.Get.return_value = ('c2', '/org/freedesktop/login1/session/c2')
        valid = dict(Id='c2', User=(1000, '/user'), Seat=('seat0', '/seat'), Remote=False,
                     Active=True, LockedHint=False, Type='wayland')
        with patch.dict(sys.modules, dbus=dbus), patch.object(os, 'geteuid', return_value=1000, create=True):
            props.GetAll.return_value = valid
            check.guard_seat('c2')
            for change in (dict(Id='c3'), dict(User=(1001, '/user')), dict(Seat=('seat1', '/seat')),
                           dict(Remote=True), dict(Active=False), dict(LockedHint=True), dict(Type='tty')):
                props.GetAll.return_value = valid | change
                with self.subTest(change=change), self.assertRaises(check.Refused):
                    check.guard_seat('c2')
            props.GetAll.return_value = valid
            props.Get.return_value = ('c3', '/org/freedesktop/login1/session/c3')
            with self.assertRaises(check.Refused):
                check.guard_seat('c2')
            props.Get.side_effect = RuntimeError('unavailable')
            with self.assertRaises(check.Refused):
                check.guard_seat('c2')


class ResidentWindows(unittest.TestCase):
    def setUp(self):
        self.snapshot = {"hosts": [], "scope": {"keyboard": 1002, "graphics": [1002, 99],
                                               "bottom": None, "gamepad": True}}
        for name, value in (("online", self.snapshot), ("read_environment", {"DISPLAY": ":5"})):
            mock = patch.object(check, name, return_value=value)
            mock.start()
            self.addCleanup(mock.stop)

    def player(self, role):
        name, program = {902611: ("home", "wdeck-home"), 902612: ("files", "wdeck-files"),
                         902613: ("import", "wdeck-import"), 902617: ({"app": "settings"}, "wdeck-home")}[role]
        self.snapshot["hosts"] = [{"role": name, "program": program, "app_id": role,
                                    "binding": dict(window=1001, pid=221, start=10, epoch=7)}]
        x = MagicMock()
        x.display_name = ":5"
        x.children.return_value = [1001]
        x.attrs.return_value = SimpleNamespace(map_state=2, window_class=1, width=800, height=600)
        x.word.side_effect = lambda w, name: {check.UI_MARKER: role, "_NET_WM_PID": 221, "STEAM_GAME": role}[name]
        x.keyboard.return_value = 1001
        x.graphics.return_value = (1002, 99)
        x.codes = {"left": 113}
        return check.Trial(x, None, {"pid": 200, "display": ":5", "app_ids": {"A": 99}}, {"A": {"window": 1002}}, 1)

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

    @patch.object(check, "process_stat", return_value=(10, 200))
    @patch.object(check, "descendant", return_value=True)
    @patch.object(check, "executable_name", return_value="wdeck-home")
    def test_swapped_marks_before_first_probe_and_late_replacement(self, *_):
        player = self.player(902611)
        home = self.snapshot["hosts"][0]
        settings = dict(role={"app": "settings"}, program="wdeck-home", app_id=902617,
                        binding=dict(window=1003, pid=222, start=10, epoch=8))
        self.snapshot["hosts"].append(settings)
        original = player.x.word.side_effect
        player.x.word.side_effect = lambda w, key: 902617 if key == check.UI_MARKER else original(w, key)
        with self.assertRaises(check.Refused):
            player.verify_windows()
        player.x.word.side_effect = original
        player.verify_windows()
        for change in (dict(window=1003), dict(pid=222), dict(start=11), dict(epoch=8)):
            original_binding = home["binding"]
            home["binding"] = original_binding | change
            with self.subTest(change=change), self.assertRaises(check.Refused):
                player.verify_windows()
            home["binding"] = original_binding
        home["binding"] = None
        with self.assertRaises(check.Refused):
            player.verify_windows()
        player.x.inject.assert_not_called()

    @patch.object(check, "process_stat", return_value=(10, 200))
    @patch.object(check, "descendant", return_value=True)
    @patch.object(check, "executable_name", return_value="wdeck-home")
    def test_identity_does_not_grant_input_or_survive_changed_focus(self, *_):
        player = self.player(902617)
        player.verify_windows()
        self.snapshot["scope"].update(keyboard=1001, graphics=[1001, 902617])
        player.x.graphics.return_value = (1001, 902617)
        with self.assertRaises(check.Refused):
            ui_check.input_window(player.x, player.cfg, "settings", self.snapshot)
        player = self.player(902611)
        self.snapshot["scope"].update(keyboard=1001, graphics=[1001, 902611])
        player.x.graphics.return_value = (1001, 902611)
        self.assertEqual(ui_check.input_window(player.x, player.cfg, "home", self.snapshot), 1001)
        player.x.keyboard.return_value = 1002
        with self.assertRaises(check.Refused):
            ui_check.input_window(player.x, player.cfg, "home", self.snapshot)
        player.x.keyboard.return_value = 1001
        self.snapshot["scope"] = None
        with self.assertRaises(check.Refused):
            ui_check.input_window(player.x, player.cfg, "home", self.snapshot)
        player.x.inject.assert_not_called()

    @patch.object(check, "process_stat", return_value=(10, 200))
    def test_wrong_owner_or_binary(self, _stat):
        for related, name in [(False, "wdeck-import"), (True, "other")]:
            with patch.object(check, "descendant", return_value=related), \
                    patch.object(check, "executable_name", return_value=name), self.assertRaises(check.Refused):
                self.player(902613).verify_windows()


if __name__ == "__main__":
    unittest.main()
