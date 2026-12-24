"""Run with dbus-run-session -- python3 -I tests/platform_test.py."""

import importlib.util
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = os.environ["DBUS_SESSION_BUS_ADDRESS"]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "wdeck_platform", Path(__file__).resolve().parents[1] / "src" / "platform.py")
platform = importlib.util.module_from_spec(spec)
spec.loader.exec_module(platform)


class PlatformTests(unittest.TestCase):
    def test_volatile_wifi_keeps_password_in_the_dbus_request(self):
        point = {"id": "/test/ap", "device": "/test/adapter", "raw_ssid": b"Test",
                 "security": "wpa-psk", "connected": False}
        manager = Mock()
        manager.AddAndActivateConnection2.return_value = ("/test/profile", "/test/active", {})
        with patch.object(platform, "wifi_points", return_value=[point]), \
                patch.object(platform, "saved_wifi", return_value=[]), \
                patch.object(platform, "prop", return_value=2), \
                patch.object(platform, "nm", return_value=manager):
            platform.wifi_connect("/test/ap", "test12345", platform.network_key(point), None)
        profile, adapter, source, options = manager.AddAndActivateConnection2.call_args.args
        self.assertEqual((adapter, source), ("/test/adapter", "/test/ap"))
        self.assertEqual(options["persist"], "volatile")
        self.assertEqual(profile["802-11-wireless-security"]["psk-flags"], 2)
        self.assertEqual(profile["802-11-wireless-security"]["psk"], "test12345")
        manager.ActivateConnection.assert_not_called()

    def test_grouping_keeps_active_network_and_distinguishes_auth_adapter_and_raw_ssid(self):
        active = dict(id="active", device="a", raw_ssid=b"Test", name="Test", bssid="11:22",
                      strength=42, connected=True, security="wpa-psk")
        other = dict(active, id="other", strength=90, connected=False, bssid="33:44")
        profile = dict(id="saved", mode="infrastructure", security="wpa-psk", raw_ssid=b"Test", bssid="1122")
        rows = list(platform.network_rows([active, other, dict(other, security="open"),
                                           dict(other, device="b"), dict(other, raw_ssid=b"test")], [profile]))
        self.assertEqual(len(rows), 4)
        self.assertEqual(rows[0]["id"], "active")
        self.assertEqual([r["profiles"] for r in rows], [["saved"], [], [], []])

    def test_join_uses_selected_profile_and_rejects_changed_targets_without_fallback(self):
        point = dict(id="/test/ap", device="/test/adapter", raw_ssid=b"Test", bssid="11:22",
                     security="wpa-psk", connected=False)
        profile = dict(id="a", mode="infrastructure", security="wpa-psk",
                       raw_ssid=b"Test", bssid="", path="/test/a")
        manager = Mock()
        manager.ActivateConnection.return_value = "/test/active"
        network = platform.network_key(point)
        with patch.object(platform, "wifi_points", return_value=[point]), \
                patch.object(platform, "saved_wifi", return_value=[profile, dict(profile, id="b", path="/test/b")]), \
                patch.object(platform, "prop", return_value=2), patch.object(platform, "nm", return_value=manager):
            platform.wifi_connect(point["id"], None, network, "b")
            for key, selected in [(network, "missing"), ("changed", "a")]:
                with self.assertRaises(platform.DeviceError):
                    platform.wifi_connect(point["id"], None, key, selected)
        manager.ActivateConnection.assert_called_once()
        self.assertEqual(manager.ActivateConnection.call_args.args[0], "/test/b")
        manager.AddAndActivateConnection2.assert_not_called()

    def test_session_guard_rejects_remote_inactive_and_locked_sessions(self):
        session = {"Id": "25", "User": (os.geteuid(), "/user"), "Type": "wayland",
                   "Seat": ("seat0", "/seat"), "Active": True, "Remote": False,
                   "LockedHint": False}
        with patch.object(platform, "session_path", return_value="/test/session"):
            with patch.object(platform, "all_properties", return_value=session):
                self.assertEqual(platform.verify_session("25"), ("/test/session", "seat0"))
            for key, value in (("Active", False), ("Remote", True), ("LockedHint", True),
                               ("User", (os.geteuid() + 1, "/user"))):
                with patch.object(platform, "all_properties", return_value=session | {key: value}):
                    with self.assertRaises(platform.DeviceError):
                        platform.verify_session("25")

    def test_pair_challenge_requires_matching_service_target_and_an_explicit_answer(self):
        agent = platform.PairAgent("/org/wDeck/FixtureAgent", "/test/target", Mock(),
                                   "25", ":1.45")
        with patch.object(platform, "emit") as emit:
            reply = Mock()
            error = Mock()
            agent.RequestConfirmation("/test/target", 123, reply, error, ":1.99")
            agent.RequestConfirmation("/test/another", 123, reply, error, ":1.45")
            self.assertEqual(error.call_count, 2)
            emit.assert_not_called()
            agent.RequestConfirmation("/test/target", 123, reply, error, ":1.45")
            emit.assert_called_once_with({"event": "confirm", "code": "000123"})
            reply.assert_not_called()
            with patch.object(platform, "read_request", return_value={"action": "confirm"}), \
                    patch.object(platform, "verify_session", return_value=("/session", "seat0")):
                agent.receive(0, 0)
            reply.assert_called_once_with()
            self.assertIsNone(agent.pending)
        agent.remove_from_connection()


if __name__ == "__main__":
    unittest.main()
