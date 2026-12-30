"""Run with dbus-run-session -- python3 -I tests/platform_test.py."""

import importlib.util
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
from gi.repository import GLib

os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = os.environ["DBUS_SESSION_BUS_ADDRESS"]
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location(
    "wdeck_platform", Path(__file__).resolve().parents[1] / "src" / "platform.py")
platform = importlib.util.module_from_spec(spec)
spec.loader.exec_module(platform)

BLUEZ = platform.BLUEZ
LOGIN = platform.LOGIN
PAD = "/test/adapter/pad"
ADAPTER = "/test/adapter"
ADDRESS = "02:00:00:00:00:01"
NM = platform.NM
WIFI_ADAPTER = "/test/wifi"
AP = "/test/ap"
NEW_AP = "/test/ap2"
PROFILE = platform.NM_ROOT + "/Settings/1"
SAVED_UUID = "00000000-0000-4000-8000-000000000001"
PERSONAL_SECRET = "fixture-password"
POINT_TARGET = ("id", "network", "bssid", "owner", "bus", "active", "proof")
PROFILE_TARGET = ("id", "path", "binding", "owner", "bus")


class RadioFixture(platform.dbus.service.Object):
    SUPPORTS_MULTIPLE_OBJECT_PATHS = True
    powered = True

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="ssv", message_keyword="message")
    def Set(self, interface, key, value, message=None):
        if (self.switch != (message.get_path(), interface, key) or message.get_signature() != "ssv"
                or type(value) is not platform.dbus.Boolean or value.variant_level != 1):
            raise platform.dbus.DBusException("expected Properties.Set with a boolean variant",
                                              name="org.freedesktop.DBus.Error.InvalidArgs")
        self.powered = bool(value)


class BluezFixture(RadioFixture):
    switch = (ADAPTER, BLUEZ + ".Adapter1", "Powered")

    def __init__(self):
        self.name = platform.dbus.service.BusName(BLUEZ, platform.BUS)
        super().__init__(self.name, "/org/bluez")
        self.add_to_connection(platform.BUS, "/")
        self.add_to_connection(platform.BUS, ADAPTER)
        self.add_to_connection(platform.BUS, PAD)
        self.agent = None
        self.paired = False
        self.cancellations = 0

    @platform.dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        return {ADAPTER: {BLUEZ + ".Adapter1": {"Powered": self.powered}}, PAD: {BLUEZ + ".Device1": {
            "Adapter": platform.dbus.ObjectPath(ADAPTER), "Address": ADDRESS, "Paired": self.paired,
        }}}

    @platform.dbus.service.method(BLUEZ + ".AgentManager1", in_signature="os", sender_keyword="sender")
    def RegisterAgent(self, path, _capability, sender=None):
        self.agent = (sender, path)

    @platform.dbus.service.method(BLUEZ + ".AgentManager1", in_signature="o")
    def UnregisterAgent(self, _path):
        self.agent = None

    @platform.dbus.service.method(BLUEZ + ".Device1", async_callbacks=("reply", "error"))
    def Pair(self, reply, error):
        def confirmed():
            self.paired = True
            reply()
        peer, path = self.agent
        self.agent_control = platform.interface(peer, path, platform.AGENT)
        self.agent_control.RequestConfirmation(platform.dbus.ObjectPath(PAD), platform.dbus.UInt32(823),
                                               reply_handler=confirmed, error_handler=error)

    @platform.dbus.service.method(BLUEZ + ".Device1")
    def CancelPairing(self):
        self.cancellations += 1


class LoginFixture(platform.dbus.service.Object):
    SUPPORTS_MULTIPLE_OBJECT_PATHS = True
    active = True

    def __init__(self):
        self.name = platform.dbus.service.BusName(LOGIN, platform.BUS)
        super().__init__(self.name, platform.LOGIN_ROOT)
        self.add_to_connection(platform.BUS, "/test/session")

    @platform.dbus.service.method(LOGIN + ".Manager", in_signature="s", out_signature="o")
    def GetSession(self, _id):
        return "/test/session"

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="s", out_signature="a{sv}")
    def GetAll(self, _interface):
        return {"Id": "25", "User": platform.dbus.Struct((platform.dbus.UInt32(os.geteuid()),
                 platform.dbus.ObjectPath("/test/user"))), "Type": "wayland",
                "Seat": platform.dbus.Struct(("seat0", platform.dbus.ObjectPath("/test/seat"))),
                "Active": self.active, "Remote": False, "LockedHint": False}


class NetworkFixture(RadioFixture):
    switch = (platform.NM_ROOT, NM, "WirelessEnabled")

    def __init__(self):
        self.name = platform.dbus.service.BusName(NM, platform.BUS)
        super().__init__(self.name, platform.NM_ROOT)
        for path in (WIFI_ADAPTER, AP, NEW_AP, platform.NM_SETTINGS_PATH):
            self.add_to_connection(platform.BUS, path)
        self.active = "/"
        self.state = 0
        self.device_state = 30
        self.calls = []
        self.hardware = True
        self.managed = True
        self.last_scan = -1
        self.scan_requests = 0
        self.scan_reads = 0
        self.wireless_reads = 0
        self.ap_reads = 0
        self.scan_delay_ms = 25
        self.discover_on_scan = False
        self.new_ap_visible = False
        self.profiles = {}
        self.ap_auth = (0, 0, 0)
        self.active_profile = "/"
        self.active_ap = AP
        self.specific_object = AP
        self.primary = None
        self.extra_active = {}
        self.hidden_profiles = set()
        self.available = [PROFILE]
        self.activation_delay = 25
        self.activation_hook = None
        self.activation_state = 2
        self.request_new_secret = False
        self.denied = {}
        self.last_trial = None
        self.writes = []
        self.update_error = None
        self.activation_reply_lost = False
        self.reconnect_failed = False
        self.delete_error = None
        self.no_version = False
        self.add_profile(PROFILE, SAVED_UUID)

    def add_profile(self, path, uuid, *, kind="802-11-wireless", security=None, flags=0,
                    filename="/etc/NetworkManager/system-connections/fixture.nmconnection"):
        dbus = platform.dbus
        info = {"connection": {"id": "Wi-Fi fixture", "type": kind, "uuid": uuid,
                               "permissions": dbus.Array([], signature="s")}}
        if kind == "802-11-wireless":
            info["802-11-wireless"] = {"ssid": dbus.ByteArray(b"Wi-Fi fixture")}
        if security is not None:
            info[platform.WIFI_SECURITY] = {"key-mgmt": security, "psk-flags": dbus.UInt32(0)}
        self.profiles[path] = (info, {"Flags": dbus.UInt32(flags), "Unsaved": bool(flags & 1),
                                      "Filename": filename, "VersionId": dbus.UInt64(1)})
        self.add_to_connection(platform.BUS, path)

    def signal(self, path, interface, name, signature, *values):
        message = platform.dbus.lowlevel.SignalMessage(path, interface, name)
        message.append(*values, signature=signature)
        platform.BUS.send_message(message)

    def root_properties(self):
        paths = ([self.active] if self.state in (1, 2) else []) + list(self.extra_active)
        primary = self.primary if self.primary is not None else self.active if self.state == 2 else "/"
        return {"PrimaryConnection": platform.dbus.ObjectPath(primary),
                "ActiveConnections": platform.dbus.Array(paths, signature="o"),
                "ActivatingConnection": platform.dbus.ObjectPath(self.active if self.state == 1 else "/"),
                "WirelessEnabled": self.powered, "WirelessHardwareEnabled": self.hardware}

    @platform.dbus.service.method(NM, out_signature="ao")
    def GetDevices(self):
        return [WIFI_ADAPTER]

    @platform.dbus.service.method(NM, out_signature="a{ss}")
    def GetPermissions(self):
        return {platform.NM_PERMISSION + key: self.denied.get(key, "yes")
                for key in ("network-control", "settings.modify.own", "settings.modify.system")}

    @platform.dbus.service.method(platform.NM_WIRELESS, in_signature="a{sv}")
    def RequestScan(self, _options):
        self.scan_requests += 1

        def done():
            self.last_scan = platform.boottime_ms()
            if self.discover_on_scan:
                self.new_ap_visible = True
            return GLib.SOURCE_REMOVE

        GLib.timeout_add(self.scan_delay_ms, done)

    @platform.dbus.service.method(platform.NM_WIRELESS, out_signature="ao")
    def GetAccessPoints(self):
        self.ap_reads += 1
        return [AP, NEW_AP] if self.new_ap_visible else [AP]

    @platform.dbus.service.method(platform.NM_SETTINGS, out_signature="ao")
    def ListConnections(self):
        return [path for path in self.profiles if path not in self.hidden_profiles]

    @platform.dbus.service.method(platform.NM_SETTINGS, in_signature="s", out_signature="o")
    def GetConnectionByUuid(self, uuid):
        for path, (info, _props) in self.profiles.items():
            if info["connection"]["uuid"] != uuid:
                continue
            if path in self.hidden_profiles:
                raise platform.dbus.DBusException("fixture invisible", name=platform.NM_SETTINGS + ".PermissionDenied")
            return path
        raise platform.dbus.DBusException("fixture missing", name=platform.NM_SETTINGS + ".InvalidConnection")

    @platform.dbus.service.method(platform.NM_PROFILE, out_signature="a{sa{sv}}", path_keyword="path")
    def GetSettings(self, path=None):
        return self.get_profile(path)[0]

    def get_profile(self, path):
        if path in self.hidden_profiles:
            raise platform.dbus.DBusException("fixture invisible", name=platform.NM_SETTINGS + ".PermissionDenied")
        if path not in self.profiles:
            raise platform.dbus.DBusException("fixture missing", name="org.freedesktop.DBus.Error.UnknownObject")
        return self.profiles[path]

    @platform.dbus.service.method(platform.NM_PROFILE, in_signature="a{sa{sv}}ua{sv}",
                                  out_signature="a{sv}", path_keyword="path")
    def Update2(self, info, flags, args, path=None):
        _, props = self.get_profile(path)
        self.writes.append(("update", path, dict(info), int(flags), dict(args)))
        if self.update_error == "version_race":
            props["VersionId"] = platform.dbus.UInt64(props["VersionId"] + 1)
        if "version-id" in args and args["version-id"] != props["VersionId"]:
            raise platform.dbus.DBusException("fixture concurrent edit", name=platform.NM_SETTINGS + ".VersionIdMismatch")
        if self.update_error == "deny":
            raise platform.dbus.DBusException("fixture denied", name=platform.NM_SETTINGS + ".PermissionDenied")
        if self.update_error != "no_reply_before":
            settings = {k: platform.dbus.Dictionary(v, signature="sv") for k, v in info.items()}
            settings.get(platform.WIFI_SECURITY, {}).pop("psk", None)
            if settings["connection"].get("autoconnect", True):
                settings["connection"].pop("autoconnect", None)
            if not settings.get(platform.WIFI_SECURITY, {}).get("psk-flags", 0):
                settings.get(platform.WIFI_SECURITY, {}).pop("psk-flags", None)
            self.profiles[path] = (settings, props | {
                "Flags": platform.dbus.UInt32(0), "Unsaved": False, "VersionId": platform.dbus.UInt64(props["VersionId"] + 1),
                "Filename": "/etc/NetworkManager/system-connections/fixture.nmconnection"})
        if self.update_error in ("no_reply_before", "no_reply_after"):
            raise platform.dbus.DBusException("fixture timeout", name="org.freedesktop.DBus.Error.NoReply")
        return {}

    @platform.dbus.service.method(platform.NM_PROFILE, path_keyword="path")
    def Delete(self, path=None):
        self.get_profile(path)
        self.writes.append(("delete", path))
        if self.delete_error != "no_reply_before":
            self.profiles.pop(path)
        if self.delete_error:
            raise platform.dbus.DBusException("fixture timeout", name="org.freedesktop.DBus.Error.NoReply")

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="s", out_signature="a{sv}", path_keyword="path")
    def GetAll(self, interface, path=None):
        if interface == NM:
            return self.root_properties()
        if interface == platform.NM_PROFILE:
            props = dict(self.get_profile(path)[1])
            if self.no_version:
                props.pop("VersionId")
            return props
        if interface == NM + ".Device":
            return {"DeviceType": 2, "Managed": self.managed, "State": self.device_state,
                    "AvailableConnections": platform.dbus.Array(self.available, signature="o"),
                    "Interface": "wifi0", "ActiveConnection": platform.dbus.ObjectPath(
                        self.active if self.device_state >= 40 else "/")}
        if interface == platform.NM_WIRELESS:
            self.wireless_reads += 1
            return {"ActiveAccessPoint": platform.dbus.ObjectPath(self.active_ap if self.state == 2 else "/"),
                    "LastScan": platform.dbus.Int64(self.last_scan)}
        if interface == platform.NM_AP:
            ssid = b"Discovered network" if path == NEW_AP else b"Wi-Fi fixture"
            bssid = "00:11:22:33:44:56" if path == NEW_AP else "00:11:22:33:44:55"
            private, wpa, rsn = self.ap_auth
            return {"Ssid": platform.dbus.ByteArray(ssid), "HwAddress": bssid,
                    "Flags": private, "WpaFlags": wpa, "RsnFlags": rsn, "Mode": 2,
                    "Strength": 55, "Frequency": 2412}
        if path in self.extra_active and interface == platform.NM_ACTIVE:
            return self.extra_active[path]
        if path == self.active and interface == platform.NM_ACTIVE:
            info = self.get_profile(self.active_profile)[0]
            return {"State": self.state, "Devices": platform.dbus.Array([WIFI_ADAPTER], signature="o"),
                    "Uuid": info["connection"]["uuid"], "Type": info["connection"]["type"],
                    "Connection": platform.dbus.ObjectPath(self.active_profile),
                    "SpecificObject": platform.dbus.ObjectPath(self.specific_object)}
        raise platform.dbus.DBusException("fixture object vanished", name="org.freedesktop.DBus.Error.UnknownObject")

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="ss", out_signature="v", path_keyword="path")
    def Get(self, interface, key, path=None):
        if interface == NM:
            return self.root_properties()[key]
        if interface == platform.NM_WIRELESS and key == "LastScan":
            self.scan_reads += 1
            return platform.dbus.Int64(self.last_scan)
        return self.GetAll(interface, path)[key]

    def activate(self, kind, profile):
        self.calls.append(kind)
        self.active = platform.NM_ROOT + f"/ActiveConnection/{len(self.calls)}"
        self.add_to_connection(platform.BUS, self.active)
        self.active_profile = profile
        self.state = 1
        self.device_state = 50
        if self.activation_hook is not None:
            GLib.idle_add(self.activation_hook)

        def complete():
            if self.state != 1 or self.active_profile != profile:
                return GLib.SOURCE_REMOVE
            if self.request_new_secret:
                self.signal(WIFI_ADAPTER, platform.NM_DEVICE, "StateChanged", "uuu", 60, 50, 8)
            self.state = 4 if kind == "saved" and self.reconnect_failed else self.activation_state
            self.device_state = 100 if self.state == 2 else 120
            return GLib.SOURCE_REMOVE

        if self.activation_delay is not None:
            GLib.timeout_add(self.activation_delay, complete)
        return self.active

    @platform.dbus.service.method(NM, in_signature="a{sa{sv}}ooa{sv}", out_signature="ooa{sv}")
    def AddAndActivateConnection2(self, profile, device, point, options):
        path = platform.NM_SETTINGS_PATH + f"/{len(self.calls) + 9000}"
        self.last_trial = profile, device, point, options
        self.add_profile(path, profile["connection"]["uuid"], flags=5, filename="")
        props = self.profiles[path][1]
        settings = {k: platform.dbus.Dictionary(v, signature="sv") for k, v in profile.items()}
        settings.get(platform.WIFI_SECURITY, {}).pop("psk", None)
        self.profiles[path] = settings, props
        self.specific_object = point
        active = self.activate("volatile", path)
        if self.activation_reply_lost:
            raise platform.dbus.DBusException("fixture timeout", name="org.freedesktop.DBus.Error.NoReply")
        return path, active, platform.dbus.Dictionary({}, signature="sv")

    @platform.dbus.service.method(NM, in_signature="ooo", out_signature="o")
    def ActivateConnection(self, profile, _device, _point):
        self.get_profile(profile)
        return self.activate("saved", profile)

    @platform.dbus.service.method(NM, in_signature="o")
    def DeactivateConnection(self, active):
        self.writes.append(("deactivate", active))
        self.state = 4
        self.device_state = 30
        if int(self.get_profile(self.active_profile)[1]["Flags"]) & 4:
            self.profiles.pop(self.active_profile)

    @platform.dbus.service.method(platform.NM_DEVICE)
    def Disconnect(self):
        self.DeactivateConnection(self.active)


def access_point(**overrides):
    return dict(id="/test/ap", device="/test/adapter", raw_ssid=b"Test", name="Test",
                bssid="00:11:22:33:44:55", strength=42, connected=False, active_uuid="",
                owner=":1.83", bus="bus-fixture", active="",
                security="wpa-psk", auth=(2, 1, 0, 0x100), interface="wifi0",
                mac="000000000001", frequency=2412) | overrides


def saved_profile(**overrides):
    return dict(id="saved", mode="infrastructure", security="wpa-psk", raw_ssid=b"Test",
                bssid="", path="/test/settings", binding="binding",
                owner=":1.83", bus="bus-fixture",
                interface="", mac="", band="", channel=0, proto=[]) | overrides


def call_device(test, request, command=(spec.origin,), *, timeout=5):
    context = GLib.MainContext.default()
    with subprocess.Popen([sys.executable, "-I", "-B", *command],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        child.stdin.write((json.dumps(request) + "\n").encode())
        child.stdin.flush()
        try:
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                while context.pending():
                    context.iteration(False)
                if select.select([child.stdout], [], [], 0.01)[0]:
                    response = child.stdout.readline()
                    test.assertTrue(response, "device adapter exited without a response")
                    return json.loads(response)
            test.fail("device adapter did not answer")
        finally:
            if child.poll() is None:
                child.kill()


class PlatformTests(unittest.TestCase):
    def test_quick_bluetooth_reports_only_connection_presence_from_one_snapshot(self):
        objects = {ADAPTER: {BLUEZ + ".Adapter1": {"Powered": True}},
                   PAD: {BLUEZ + ".Device1": {"Paired": True, "Connected": False}}}
        with patch.object(platform, "bt_objects", return_value=objects) as read:
            self.assertFalse(platform.bt_snapshot(quick=True)["connected"])
            objects["/test/headset"] = {BLUEZ + ".Device1": {"Connected": True, "Alias": "private"}}
            read.reset_mock()
            snapshot = platform.bt_snapshot(quick=True)
            read.assert_called_once_with()
            self.assertTrue(snapshot["connected"])
            self.assertEqual(snapshot["devices"], [])
            self.assertNotIn("private", json.dumps(snapshot))
            objects.clear()
            self.assertFalse(platform.bt_snapshot(quick=True)["connected"])

    def test_radio_switches_send_boolean_variants_and_read_back(self):
        network, bluez, login = NetworkFixture(), BluezFixture(), LoginFixture()
        for fixture in (network, bluez, login):
            self.addCleanup(fixture.remove_from_connection)
        for value in (False, True):
            self.assertEqual(call_device(self, {"op": "wifi.power", "value": value, "session": "25"}), {"ok": {}})
            self.assertIs(call_device(self, {"op": "wifi", "quick": True})["ok"]["enabled"], value)
            self.assertEqual(call_device(self, {"op": "bt.power", "id": ADAPTER, "value": value, "session": "25"}),
                             {"ok": {}})
            bluetooth = call_device(self, {"op": "bluetooth", "quick": True})["ok"]
            self.assertIs(bluetooth["adapters"][0]["powered"], value)

    def test_wifi_auto_scan_uses_cached_age_and_rechecks_activation_on_bus(self):
        network, login = NetworkFixture(), LoginFixture()
        for fixture in (network, login):
            self.addCleanup(fixture.remove_from_connection)
        scan = {"op": "wifi.scan", "session": "25"}
        automatic = scan | {"automatic": True}

        quick = call_device(self, {"op": "wifi", "quick": True})["ok"]
        self.assertIs(quick["scan_due"], False)
        self.assertEqual((network.wireless_reads, network.ap_reads, network.scan_reads), (1, 0, 0))
        initial = call_device(self, {"op": "wifi"})["ok"]
        self.assertIs(initial["scan_due"], True)
        self.assertEqual([point["name"] for point in initial["points"]], ["Wi-Fi fixture"])
        self.assertEqual((network.wireless_reads, network.ap_reads, network.scan_reads), (2, 1, 0))
        network.discover_on_scan = True
        network.scan_delay_ms = 5_250
        self.assertEqual(call_device(self, automatic, timeout=8), {"ok": {}})
        self.assertEqual(network.scan_requests, 1)
        refreshed = call_device(self, {"op": "wifi"})["ok"]
        self.assertIs(refreshed["scan_due"], False)
        self.assertCountEqual([point["name"] for point in refreshed["points"]], ["Wi-Fi fixture", "Discovered network"])
        network.scan_delay_ms = 25
        self.assertEqual(call_device(self, automatic), {"ok": {}})
        self.assertEqual(network.scan_requests, 1)
        self.assertEqual(call_device(self, scan), {"ok": {}})
        self.assertEqual(network.scan_requests, 2)

        network.last_scan = -1
        network.activation_delay = None
        network.activate("volatile", PROFILE)
        snapshot = call_device(self, {"op": "wifi"})["ok"]
        self.assertTrue(snapshot["activating"])
        self.assertIs(snapshot["scan_due"], False)
        self.assertEqual(call_device(self, automatic), {"ok": {}})
        self.assertEqual(network.scan_requests, 2)
        self.assertEqual(call_device(self, scan), {"ok": {}})
        self.assertEqual(network.scan_requests, 3)

    def test_wifi_scan_refuses_disabled_missing_device_and_invalid_requests(self):
        network, login = NetworkFixture(), LoginFixture()
        for fixture in (network, login):
            self.addCleanup(fixture.remove_from_connection)
        scan = {"op": "wifi.scan", "session": "25", "automatic": True}
        self.assertEqual(call_device(self, scan | {"session": "24"}), {"error": "inactive"})
        self.assertEqual(call_device(self, scan | {"automatic": "true"}), {"error": "invalid"})
        for flag in ("powered", "hardware", "managed"):
            with self.subTest(flag=flag):
                setattr(network, flag, False)
                self.assertIs(call_device(self, {"op": "wifi"})["ok"]["scan_due"], False)
                self.assertEqual(call_device(self, scan), {"error": "unavailable"})
                setattr(network, flag, True)
        self.assertEqual(network.scan_requests, 0)

    def test_full_wifi_snapshot_uses_oldest_managed_adapter_scan(self):
        first, second = "/test/wifi/1", "/test/wifi/2"
        now = 60_000
        wireless = {first: {"LastScan": now}, second: {}}
        with (patch.object(platform, "wifi_radio", return_value=(True, True)),
              patch.object(platform, "nm_owner", return_value=":1.83"),
              patch.object(platform, "bus_id", return_value="bus-fixture"),
              patch.object(platform, "wifi_devices", return_value=[(first, {}), (second, {})]),
              patch.object(platform, "all_properties", side_effect=lambda _, path, _name, **kwargs: wireless[path]),
              patch.object(platform, "wifi_points", return_value=[]),
              patch.object(platform, "pending_wifi_devices", return_value=set()),
              patch.object(platform, "wifi_profile_page", return_value=({}, None, False, None)),
              patch.object(platform, "boottime_ms", return_value=now)):
            self.assertIs(platform.wifi_snapshot()["scan_due"], True)
            for timestamp, expected in [(now - 29_999, False), (now - 30_000, True),
                                        (now + 1, True), (-1, True), ("60000", True), (True, True)]:
                with self.subTest(timestamp=timestamp):
                    wireless[second]["LastScan"] = timestamp
                    self.assertIs(platform.wifi_snapshot()["scan_due"], expected)

    def test_wifi_scan_waits_past_five_seconds_and_times_out_without_advancing(self):
        for completes in (True, False):
            with (self.subTest(completes=completes),
                  patch.object(platform, "ALLY_MODE", None),
                  patch.object(platform, "BUS") as bus,
                  patch.object(platform, "wifi_radio", return_value=(True, True)),
                  patch.object(platform, "wifi_devices", return_value=[(WIFI_ADAPTER, {})]),
                  patch.object(platform, "interface") as wireless,
                  patch.object(platform.time, "monotonic") as monotonic,
                  patch.object(platform.time, "sleep") as sleep,
                  patch.object(platform, "prop") as prop,
                  patch.object(platform, "boottime_ms", return_value=80_000)):
                bus.get_name_owner.return_value = ":1.83"
                bus.call_blocking.return_value = ":1.83"
                monotonic.return_value = 0
                sleep.side_effect = lambda delay: setattr(monotonic, "return_value", monotonic.return_value + delay)

                def read_last_scan(_service, _path, _name, _key, *, timeout):
                    self.assertGreater(timeout, 0)
                    self.assertLessEqual(timeout, 10 - monotonic.return_value)
                    if not wireless.return_value.RequestScan.called:
                        return 70_000
                    return 75_000 if completes and monotonic.return_value >= 5.25 else -1

                prop.side_effect = read_last_scan
                if completes:
                    platform.wifi_scan("25")
                    self.assertEqual(monotonic.return_value, 5.25)
                else:
                    with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                        platform.wifi_scan("25")
                    self.assertEqual(monotonic.return_value, 10)
                wireless.assert_called_once_with(":1.83", WIFI_ADAPTER, platform.NM_WIRELESS)
                wireless.return_value.RequestScan.assert_called_once()

    def test_automatic_scan_revisits_unavailable_adapters_after_ready_ones(self):
        first, second = "/test/wifi/1", "/test/wifi/2"
        for adapters, ready_at in [([first], 0.75), ([first, second], 0.75), ([first, second], None)]:
            with (self.subTest(adapters=adapters, ready_at=ready_at),
                  patch.object(platform, "ALLY_MODE", None),
                  patch.object(platform, "BUS") as bus,
                  patch.object(platform, "wifi_radio", return_value=(True, True)),
                  patch.object(platform, "wifi_devices", return_value=[(device, {}) for device in adapters]),
                  patch.object(platform, "all_properties") as properties,
                  patch.object(platform, "wifi_device_activating", return_value=False),
                  patch.object(platform, "interface") as interface,
                  patch.object(platform.time, "monotonic") as monotonic,
                  patch.object(platform.time, "sleep") as sleep,
                  patch.object(platform, "prop") as prop,
                  patch.object(platform, "boottime_ms", return_value=80_000)):
                bus.get_name_owner.return_value = ":1.83"
                bus.call_blocking.return_value = ":1.83"
                monotonic.return_value = 0
                sleep.side_effect = lambda delay: setattr(monotonic, "return_value", monotonic.return_value + delay)
                submitted = {}

                def device_state(_service, device, _interface, *, timeout):
                    ready = device == second or (ready_at is not None and monotonic.return_value >= ready_at)
                    return {"DeviceType": 2, "Managed": True, "State": 30 if ready else 20}

                def adapter(_service, device, _interface):
                    wireless = Mock()

                    def request_scan(_options, *, timeout):
                        self.assertNotIn(device, submitted)
                        submitted[device] = monotonic.return_value

                    wireless.RequestScan.side_effect = request_scan
                    return wireless

                interface.side_effect = adapter
                properties.side_effect = device_state
                prop.side_effect = lambda _, device, _interface, _key, **_kwargs: 75_000 if device in submitted else -1
                expected = {second: 0} if second in adapters else {}
                if ready_at is None:
                    with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                        platform.wifi_scan("25", automatic=True)
                    self.assertEqual(monotonic.return_value, 10)
                else:
                    platform.wifi_scan("25", automatic=True)
                    expected[first] = ready_at
                self.assertEqual(list(submitted.items()), list(expected.items()))

    def test_wifi_scan_refuses_to_retarget_after_network_manager_restarts(self):
        for owners, reads, requests in [([":1.84"], [-1], 0), ([":1.83", ":1.84"], [-1, 1], 1)]:
            with (self.subTest(owners=owners),
                  patch.object(platform, "ALLY_MODE", None),
                  patch.object(platform, "BUS") as bus,
                  patch.object(platform, "wifi_radio", return_value=(True, True)),
                  patch.object(platform, "wifi_devices", return_value=[(WIFI_ADAPTER, {})]),
                  patch.object(platform, "interface") as interface,
                  patch.object(platform, "prop", side_effect=reads) as prop):
                bus.get_name_owner.return_value = ":1.83"
                bus.call_blocking.side_effect = owners
                with self.assertRaisesRegex(platform.DeviceError, "changed"):
                    platform.wifi_scan("25")
                self.assertEqual(interface.return_value.RequestScan.call_count, requests)
                self.assertTrue(all(call.args[0] == ":1.83" for call in prop.call_args_list))

    def test_delayed_wifi_activation_cannot_be_submitted_twice_and_has_an_exact_outcome(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            request = self.connect_request(save=False)
            network.activation_delay = 14_150
            replies = []

            def concurrently():
                pending = call_device(self, {"op": "wifi"})["ok"]
                replies.append(pending["points"][0]["activating"])
                replies.append(call_device(self, request))
                return GLib.SOURCE_REMOVE

            network.activation_hook = concurrently
            self.assertEqual(call_device(self, request, timeout=18), {"ok": {"status": "temporary"}})
            self.assertEqual(replies, [True, {"error": "connect_pending"}])
            self.assertEqual(network.calls, ["volatile"])
            quick = call_device(self, {"op": "wifi", "quick": True})["ok"]
            self.assertTrue(quick["points"][0]["connected"])
            self.assertEqual(quick["points"][0]["identity"]["kind"], "temporary")
            self.assertNotEqual(quick["points"][0]["active_uuid"], SAVED_UUID)
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def connect_request(self, *, save=True, secret=None, stored=False, replace_secret=False):
        snapshot = call_device(self, {"op": "wifi"})["ok"]
        request = {"op": "wifi.connect", "session": "25", "save": save,
                   "point": {k: snapshot["points"][0][k] for k in POINT_TARGET}}
        if secret:
            request["secret"] = secret
        if stored:
            request["profile"] = {k: snapshot["profiles"][0][k] for k in PROFILE_TARGET}
        if replace_secret:
            request["replace_secret"] = True
        return request

    def test_pair_helper_dispatches_confirmation_and_cancels_on_closed_input(self):
        bluez, login = BluezFixture(), LoginFixture()
        context = GLib.MainContext.default()

        def write(child, frame):
            child.stdin.write((json.dumps(frame) + "\n").encode())
            child.stdin.flush()

        def read(child):
            end = time.monotonic() + 5
            while time.monotonic() < end:
                while context.pending():
                    context.iteration(False)
                if select.select([child.stdout], [], [], 0.01)[0]:
                    line = child.stdout.readline()
                    self.assertTrue(line, "pairing helper exited without an event")
                    return json.loads(line)
            self.fail("pairing helper did not publish an event")

        try:
            for request, cancel in [(17, False), (18, True)]:
                with self.subTest(cancel=cancel), subprocess.Popen(
                        [sys.executable, "-I", spec.origin], stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE, bufsize=0) as child:
                    try:
                        bluez.paired = False
                        write(child, {"op":"bt.pair", "id":PAD, "request":request, "session":"25",
                                      "adapter":ADAPTER, "address":ADDRESS})
                        self.assertEqual(read(child), {"event":"confirm", "request":request,
                                                        "target":PAD, "challenge":1, "code":"000823"})
                        if cancel:
                            child.stdin.close()
                        else:
                            write(child, {"action":"confirm", "request":request, "target":PAD, "challenge":1})
                        self.assertEqual(read(child), {"event":"rejected" if cancel else "ok",
                                                        "request":request, "target":PAD})
                        end = time.monotonic() + 5
                        while child.poll() is None and time.monotonic() < end:
                            while context.pending():
                                context.iteration(False)
                            time.sleep(0.01)
                        self.assertEqual(child.poll(), 0)
                        self.assertEqual(bluez.cancellations, int(cancel))
                        self.assertIsNone(bluez.agent)
                        self.assertEqual(bluez.paired, not cancel)
                    finally:
                        if child.poll() is None:
                            child.kill()
        finally:
            bluez.remove_from_connection()
            login.remove_from_connection()

    def test_volatile_wifi_keeps_password_in_the_dbus_request(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.ap_auth = (1, 0, 0x100)
            response = call_device(self, self.connect_request(save=False, secret=PERSONAL_SECRET))
            self.assertEqual(response, {"ok": {"status": "temporary"}})
            self.assertNotIn(PERSONAL_SECRET, json.dumps(response))
            profile, adapter, source, options = network.last_trial
            self.assertEqual((adapter, source), (WIFI_ADAPTER, AP))
            self.assertEqual(dict(options), {"persist": "volatile"})
            self.assertNotIn("bssid", profile["802-11-wireless"])
            self.assertFalse(profile["connection"]["autoconnect"])
            self.assertEqual(profile["connection"]["permissions"], platform.session_permissions())
            self.assertEqual(profile[platform.WIFI_SECURITY]["psk-flags"], 2)
            self.assertEqual(profile[platform.WIFI_SECURITY]["psk"], PERSONAL_SECRET)
            self.assertEqual(network.calls, ["volatile"])
            self.assertEqual(network.writes, [])
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_grouping_keeps_active_network_and_distinguishes_auth_adapter_and_raw_ssid(self):
        active = access_point(id="active", connected=True, active_uuid="current")
        strongest = access_point(id="strong", strength=95, bssid="00:11:22:33:44:77")
        bound = access_point(id="bound", strength=65, bssid="00:11:22:33:44:66")
        current = saved_profile(id="current", bssid="001122334455", interface="wifi0")
        saved = saved_profile(bssid="001122334466", interface="wifi0")
        rows = list(platform.network_rows([
            active, strongest, bound, dict(bound, security="open", auth=(2, 0, 0, 0)),
            dict(bound, security="other", auth=(2, 1, 0, 0x200)),
            dict(bound, device="/test/other_adapter", interface="wifi1"),
            dict(bound, raw_ssid=b"Test\xff"), dict(bound, raw_ssid=b"Test\xfe"),
        ], [current, saved]))
        self.assertEqual(len(rows), 6)
        self.assertEqual(rows[0]["id"], "active")
        self.assertEqual(rows[0]["profiles"], [
            {"profile": "current", "target": platform.point_target(active), "active": True},
            {"profile": "saved", "target": platform.point_target(bound), "active": False},
        ])
        self.assertTrue(all(not row["profiles"] for row in rows[1:]))

    def test_profiles_respect_key_management_protocol_and_adapter_constraints(self):
        sae = access_point(security="sae", auth=(2, 1, 0, 0x400))
        self.assertTrue(platform.matches_profile(sae, saved_profile()))
        self.assertFalse(platform.matches_profile(sae, saved_profile(proto=["wpa"])))
        self.assertFalse(platform.matches_profile(sae, saved_profile(security="wpa-eap")))
        self.assertFalse(platform.matches_profile(sae, saved_profile(mac="000000000002")))
        transition = access_point(security="open", auth=(2, 0, 0, platform.OWE_TRANSITION))
        self.assertTrue(platform.matches_profile(transition, saved_profile(security="owe")))
        self.assertTrue(platform.matches_profile(transition, saved_profile(security="open")))

    def test_join_uses_selected_profile_and_rejects_changed_targets_without_fallback(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.ap_auth = (1, 0, 0x200)
            settings, props = network.profiles[PROFILE]
            settings[platform.WIFI_SECURITY] = {"key-mgmt": "wpa-eap"}
            settings["802-1x"] = {"eap": platform.dbus.Array(["peap"], signature="s")}
            request = self.connect_request(stored=True)
            network.ap_auth = (1, 0, 0x200 | 0x8)
            self.assertEqual(call_device(self, request), {"error": "changed"})
            network.ap_auth = (1, 0, 0x200)
            network.profiles[PROFILE] = settings, props | {"VersionId": platform.dbus.UInt64(2)}
            self.assertEqual(call_device(self, request), {"error": "changed"})
            request = self.connect_request(stored=True, save=False)
            self.assertEqual(call_device(self, request), {"ok": {"status": "connected"}})
            self.assertEqual(network.calls, ["saved"])
            self.assertEqual(network.writes, [])
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_saves_validated_open_owe_psk_and_sae_with_separate_autoconnect_policy(self):
        for key_mgmt, auth, secret in [
                ("open", (0, 0, 0), None), ("owe", (1, 0, 0x800), None),
                ("wpa-psk", (1, 0, 0x100), PERSONAL_SECRET), ("sae", (1, 0, 0x400), PERSONAL_SECRET)]:
            with self.subTest(key_mgmt=key_mgmt):
                network, login = NetworkFixture(), LoginFixture()
                try:
                    network.ap_auth = auth
                    response = call_device(self, self.connect_request(secret=secret))
                    self.assertEqual(response, {"ok": {"status": "saved"}})
                    self.assertNotIn(PERSONAL_SECRET, json.dumps(response))
                    operation, path, info, flags, args = network.writes[0]
                    self.assertEqual((operation, flags, args), ("update", 1, {"version-id": 1}))
                    self.assertEqual(len(network.writes), 1)
                    self.assertEqual(info["connection"]["autoconnect"], secret is not None)
                    if secret:
                        self.assertEqual(info[platform.WIFI_SECURITY]["psk"], secret)
                        self.assertEqual(info[platform.WIFI_SECURITY]["psk-flags"], 0)
                    self.assertEqual(platform.profile_kind(network.profiles[path][1]), "saved")
                    identity = call_device(self, {"op": "network.read"})["ok"]["primary"]["network"]
                    self.assertEqual(identity["kind"], "saved")
                    self.assertNotEqual(identity["uuid"], SAVED_UUID)
                finally:
                    network.remove_from_connection()
                    login.remove_from_connection()

    def test_wifi_uses_only_fresh_trial_credentials_and_does_not_read_agent_secrets(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.ap_auth = (1, 0, 0x100)
            network.activation_state = 4
            self.assertEqual(call_device(self, self.connect_request(secret="wrong-passphrase")),
                             {"error": "connect_failed"})
            self.assertEqual(network.writes, [])
            rejected_uuid = network.last_trial[0]["connection"]["uuid"]
            network.activation_state = 2
            network.request_new_secret = True
            response = call_device(self, self.connect_request(secret=PERSONAL_SECRET))
            self.assertEqual(response, {"ok": {"status": "save_failed", "reason": "credential_unverified"}})
            self.assertEqual(network.writes, [])
            unverified_uuid = network.last_trial[0]["connection"]["uuid"]
            self.assertNotEqual(rejected_uuid, unverified_uuid)
            network.request_new_secret = False
            response = call_device(self, self.connect_request(secret=PERSONAL_SECRET))
            self.assertEqual(response, {"ok": {"status": "saved"}})
            self.assertNotEqual(network.last_trial[0]["connection"]["uuid"], unverified_uuid)
            self.assertEqual(len(network.writes), 1)
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_existing_password_replacement_preserves_profile_and_reconnects(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.ap_auth = (1, 0, 0x100)
            info, props = network.profiles[PROFILE]
            info[platform.WIFI_SECURITY] = {"key-mgmt": "wpa-psk", "psk-flags": platform.dbus.UInt32(0)}
            info["ipv4"] = {"method": "manual", "ignore-auto-dns": True}
            info["ipv6"] = {"method": "disabled"}
            info["connection"]["autoconnect"] = False
            request = self.connect_request(stored=True, replace_secret=True, secret=PERSONAL_SECRET)
            self.assertEqual(call_device(self, request), {"ok": {"status": "saved"}})
            self.assertEqual(network.calls, ["volatile", "saved"])
            self.assertEqual(network.active_profile, PROFILE)
            _, path, settings, flags, args = network.writes[0]
            self.assertEqual((path, flags, args), (PROFILE, 0x41, {"version-id": 1}))
            self.assertEqual(settings["connection"]["uuid"], SAVED_UUID)
            self.assertEqual(settings["connection"]["autoconnect"], False)
            self.assertEqual(settings["ipv4"], info["ipv4"])
            for family in ("ipv4", "ipv6"):
                self.assertEqual(network.last_trial[0][family], info[family])
            self.assertEqual(settings[platform.WIFI_SECURITY]["psk"], PERSONAL_SECRET)
            trial = next(path for path in network.profiles if path != PROFILE)
            self.assertEqual(platform.profile_kind(network.profiles[trial][1]), "temporary")
            self.assertEqual(call_device(self, request), {"error": "changed"})
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_no_cas_disables_old_profile_update_but_can_save_own_trial(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.no_version = True
            network.ap_auth = (1, 0, 0x100)
            network.profiles[PROFILE][0][platform.WIFI_SECURITY] = {
                "key-mgmt": "wpa-psk", "psk-flags": platform.dbus.UInt32(0)}
            old = self.connect_request(stored=True, replace_secret=True, secret=PERSONAL_SECRET)
            self.assertEqual(call_device(self, old), {"error": "unsupported"})
            self.assertEqual(network.calls, [])
            self.assertEqual(call_device(self, self.connect_request(secret=PERSONAL_SECRET)),
                             {"ok": {"status": "saved"}})
            self.assertEqual(network.writes[0][-1], {})
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_resolves_lost_start_reply_without_reissuing_activation(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.activation_reply_lost = True
            self.assertEqual(call_device(self, self.connect_request()), {"ok": {"status": "saved"}})
            self.assertEqual(network.calls, ["volatile"])
            self.assertEqual([entry[0] for entry in network.writes], ["update"])
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_owner_change_during_trial_revokes_save_even_if_old_objects_still_respond(self):
        network, login = NetworkFixture(), LoginFixture()
        alternate = platform.dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
        released = False
        try:
            network.activation_delay = 350
            request = self.connect_request()

            def replace_owner():
                nonlocal released
                platform.BUS.release_name(NM)
                released = True
                alternate.request_name(NM)
                return GLib.SOURCE_REMOVE

            network.activation_hook = replace_owner
            self.assertEqual(call_device(self, request), {"error": "changed"})
            self.assertEqual(network.calls, ["volatile"])
            self.assertEqual(network.writes, [])
            self.assertIn(PROFILE, network.profiles)
        finally:
            if released:
                alternate.release_name(NM)
                platform.BUS.request_name(NM)
            alternate.close()
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_password_update_reports_cas_race_and_reconnect_failure_separately(self):
        for error, reconnect, expected in [
                ("version_race", False, {"status": "save_failed", "reason": "changed"}),
                (None, True, {"status": "saved_reconnect_failed", "reason": "connect_failed"})]:
            with self.subTest(error=error, reconnect=reconnect):
                network, login = NetworkFixture(), LoginFixture()
                try:
                    network.ap_auth = (1, 0, 0x100)
                    network.update_error = error
                    network.reconnect_failed = reconnect
                    network.profiles[PROFILE][0][platform.WIFI_SECURITY] = {
                        "key-mgmt": "wpa-psk", "psk-flags": platform.dbus.UInt32(0)}
                    request = self.connect_request(stored=True, replace_secret=True, secret=PERSONAL_SECRET)
                    self.assertEqual(call_device(self, request), {"ok": expected})
                    self.assertEqual(network.calls, ["volatile", "saved"] if reconnect else ["volatile"])
                    self.assertEqual([entry[0] for entry in network.writes], ["update"])
                    self.assertEqual(network.profiles[PROFILE][0]["connection"]["uuid"], SAVED_UUID)
                finally:
                    network.remove_from_connection()
                    login.remove_from_connection()

    def test_wifi_permissions_and_ambiguous_write_never_trigger_replay_or_delete(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.denied["settings.modify.own"] = "auth"
            self.assertEqual(call_device(self, self.connect_request()), {"error": "denied"})
            self.assertEqual(network.calls, [])
            network.denied.clear()
            network.update_error = "no_reply_after"
            reply = call_device(self, self.connect_request())
            self.assertEqual(reply, {"ok": {"status": "save_unknown"}})
            self.assertEqual([entry[0] for entry in network.writes], ["update"])
            self.assertEqual(platform.profile_kind(network.profiles[network.active_profile][1]), "saved")
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_cancel_releases_only_exact_pending_trial(self):
        network, login = NetworkFixture(), LoginFixture()
        context = GLib.MainContext.default()
        try:
            network.activation_delay = None
            request = self.connect_request()
            with subprocess.Popen([sys.executable, "-I", "-B", spec.origin],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                child.stdin.write((json.dumps(request) + "\n").encode())
                child.stdin.flush()
                end = time.monotonic() + 4
                while not network.calls and time.monotonic() < end:
                    while context.pending():
                        context.iteration(False)
                    time.sleep(0.01)
                self.assertEqual(network.calls, ["volatile"])
                child.stdin.close()
                while time.monotonic() < end and not select.select([child.stdout], [], [], 0.02)[0]:
                    while context.pending():
                        context.iteration(False)
                self.assertEqual(json.loads(child.stdout.readline()), {"error": "cancelled"})
            self.assertEqual(network.writes, [("deactivate", network.active)])
            self.assertIn(PROFILE, network.profiles)
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_wifi_save_rechecks_session_after_activation(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            network.activation_delay = 300
            request = self.connect_request()

            def revoke():
                login.active = False
                return GLib.SOURCE_REMOVE

            network.activation_hook = revoke
            self.assertEqual(call_device(self, request),
                             {"ok": {"status": "save_failed", "reason": "inactive"}})
            self.assertEqual(network.writes, [])
            self.assertEqual(network.state, 2)
            self.assertEqual(platform.profile_kind(network.profiles[network.active_profile][1]), "temporary")
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_forget_checks_write_window_at_deletion(self):
        with (patch.object(platform, "nm_owner", return_value=":1.3"),
              patch.object(platform, "bus_id", return_value="bus"),
              patch.object(platform, "check_profile", return_value=({"path": PROFILE}, {"info": {"connection": {}}})),
              patch.object(platform, "nm_write_authorized", return_value=10),
              patch.object(platform, "boottime_ms", return_value=11),
              patch.object(platform, "interface") as target):
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                platform.wifi_forget({"profile": {}, "was_active": True}, "25")
            target.assert_not_called()

    def test_forget_refuses_newly_active_profile_on_another_adapter(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            profile = call_device(self, {"op": "wifi"})["ok"]["profiles"][0]
            target = {k: profile[k] for k in PROFILE_TARGET}
            path = platform.NM_ROOT + "/ActiveConnection/99"
            network.add_to_connection(platform.BUS, path)
            network.extra_active[path] = {
                "Devices": platform.dbus.Array(["/test/wifi2"], signature="o"),
                "Type": "802-11-wireless", "State": 1, "Uuid": SAVED_UUID,
                "Connection": platform.dbus.ObjectPath(PROFILE)}
            forget = {"op": "wifi.forget", "session": "25", "profile": target, "was_active": False}
            self.assertEqual(call_device(self, forget), {"error": "changed"})
            self.assertIn(PROFILE, network.profiles)
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_forget_distinguishes_denied_visibility_from_certain_deletion(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            profile = call_device(self, {"op": "wifi"})["ok"]["profiles"][0]
            target = {k: profile[k] for k in PROFILE_TARGET}
            network.hidden_profiles.add(PROFILE)
            request = {"op": "wifi.forget_status", "profile": target}
            self.assertEqual(call_device(self, request), {"ok": {"status": "unknown", "uuid": SAVED_UUID}})
            network.hidden_profiles.clear()
            network.delete_error = "no_reply_before"
            forget = request | {"op": "wifi.forget", "session": "25"}
            self.assertEqual(call_device(self, forget), {"ok": {"status": "unknown", "uuid": SAVED_UUID}})
            self.assertEqual(call_device(self, request), {"ok": {"status": "present", "uuid": SAVED_UUID}})
            network.delete_error = "no_reply_after"
            self.assertEqual(call_device(self, forget), {"ok": {"status": "deleted", "uuid": SAVED_UUID}})
            self.assertEqual(call_device(self, request), {"ok": {"status": "deleted", "uuid": SAVED_UUID}})
            self.assertEqual(call_device(self, request | {"profile": target | {"owner": ":1.999"}}),
                             {"ok": {"status": "unknown", "uuid": SAVED_UUID}})
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_profile_navigation_targets_the_saved_uuid_across_batches(self):
        network = NetworkFixture()
        try:
            for i in range(2, 72):
                network.add_profile(platform.NM_SETTINGS_PATH + f"/{i}", f"00000000-0000-4000-8000-{i:012x}")
            first = call_device(self, {"op": "wifi"})["ok"]
            self.assertFalse(first["profile_current"])
            second = call_device(self, {"op": "wifi", "profile_cursor": first["profile_next"]})["ok"]
            uuid = second["profiles"][-1]["id"]
            direct = call_device(self, {"op": "wifi", "profile_uuid": uuid})["ok"]
            self.assertEqual(direct["profile_current"], first["profile_next"])
            self.assertEqual(second["profiles"], direct["profiles"])
            missing = call_device(self, {"op": "wifi", "profile_uuid": "00000000-0000-4000-8000-000000000fff"})["ok"]
            self.assertFalse(missing["profile_current"])
            self.assertEqual(first["profiles"], missing["profiles"])
            self.assertEqual(call_device(self, {"op": "wifi", "profile_uuid": uuid,
                                                "profile_cursor": first["profile_next"]}), {"error": "invalid"})
        finally:
            network.remove_from_connection()

    def test_network_facts_keep_nonprimary_temporary_identity_and_prioritize_active_profiles(self):
        network, login = NetworkFixture(), LoginFixture()
        try:
            for i in range(2, 68):
                network.add_profile(platform.NM_SETTINGS_PATH + f"/{i}", f"00000000-0000-4000-8000-{i:012x}",
                                    kind="802-3-ethernet")
            self.assertEqual(call_device(self, self.connect_request(save=False)), {"ok": {"status": "temporary"}})
            original = call_device(self, {"op": "network.read"})["ok"]["primary"]["network"]
            self.assertEqual(original["type"], "wifi")
            self.assertEqual(original["kind"], "temporary")
            wired = platform.NM_ROOT + "/ActiveConnection/99"
            wired_profile = platform.NM_SETTINGS_PATH + "/67"
            uuid = network.profiles[wired_profile][0]["connection"]["uuid"]
            network.add_to_connection(platform.BUS, wired)
            network.extra_active[wired] = {
                "Devices": platform.dbus.Array(["/test/wired"], signature="o"),
                "Type": "802-3-ethernet", "State": 2, "Uuid": uuid,
                "Connection": platform.dbus.ObjectPath(wired_profile)}
            vpn = platform.NM_ROOT + "/ActiveConnection/101"
            network.add_to_connection(platform.BUS, vpn)
            network.extra_active[vpn] = {"State": 2, "Type": "vpn", "Vpn": True, "Default": True}
            network.primary = wired
            snapshot = call_device(self, {"op": "network.read", "uuid": uuid})["ok"]
            self.assertEqual(snapshot["primary"]["network"]["uuid"], uuid)
            self.assertIn(original, snapshot["active"])
            self.assertCountEqual(snapshot["active_paths"], [network.active, wired, vpn])
            self.assertEqual(snapshot["profile"]["kind"], "saved")
            network.hidden_profiles.add(wired_profile)
            hidden = call_device(self, {"op": "network.read", "uuid": uuid})["ok"]
            self.assertEqual(hidden["primary"], {"state": "unknown"})
            self.assertCountEqual(hidden["active_paths"], [network.active, wired, vpn])
            self.assertIsNone(hidden["profile"])
            network.hidden_profiles.clear()
            network.primary = network.active
            reread = call_device(self, {"op": "network.read"})["ok"]["primary"]["network"]
            self.assertEqual(reread, original)
            wireless = call_device(self, {"op": "wifi"})["ok"]
            self.assertEqual(wireless["points"][0]["identity"], original)
            cursor = wireless["profile_next"]
            self.assertIsNotNone(cursor)
            next_page = call_device(self, {"op": "wifi", "profile_cursor": cursor})["ok"]
            self.assertEqual(next_page["points"][0]["identity"], original)
            network.add_profile(platform.NM_SETTINGS_PATH + "/800", "00000000-0000-4000-8000-000000000800")
            self.assertEqual(call_device(self, {"op": "wifi", "profile_cursor": cursor}), {"error": "changed"})
        finally:
            network.remove_from_connection()
            login.remove_from_connection()

    def test_network_watch_signals_initial_and_coalesced_primary_aba_and_exits_on_eof(self):
        network = NetworkFixture()
        context = GLib.MainContext.default()

        def read(child):
            end = time.monotonic() + 4
            while time.monotonic() < end:
                while context.pending():
                    context.iteration(False)
                if select.select([child.stdout], [], [], 0.01)[0]:
                    return json.loads(child.stdout.readline())
            self.fail("network watch did not report a change")

        try:
            with subprocess.Popen([sys.executable, "-I", "-B", spec.origin],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                child.stdin.write(b'{"op":"network.watch"}\n')
                child.stdin.flush()
                self.assertEqual(read(child), {"event": "network_changed"})
                for primary in ("/test/temporarily", "/"):
                    network.signal(platform.NM_ROOT, platform.PROPERTIES, "PropertiesChanged", "sa{sv}as",
                                   NM, {"PrimaryConnection": platform.dbus.ObjectPath(primary)}, [])
                self.assertEqual(read(child), {"event": "network_changed"})
                child.stdin.close()
                self.assertEqual(child.wait(timeout=3), 0)
        finally:
            network.remove_from_connection()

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
        agent = platform.PairAgent("/org/wDeck/FixtureAgent", "/test/target", 7,
                                   Mock(), "25", ":1.45")
        with patch.object(platform, "emit") as emit:
            reply = Mock()
            error = Mock()
            agent.RequestConfirmation("/test/target", 123, reply, error, ":1.99")
            agent.RequestConfirmation("/test/another", 123, reply, error, ":1.45")
            self.assertEqual(error.call_count, 2)
            emit.assert_not_called()
            agent.RequestConfirmation("/test/target", 123, reply, error, ":1.45")
            emit.assert_called_once_with({"event": "confirm", "code": "000123",
                                          "request": 7, "target": "/test/target", "challenge": 1})
            reply.assert_not_called()
            request = {"request": 7, "target": "/test/target", "challenge": 1, "action": "confirm"}
            with patch.object(platform, "read_request") as read, \
                    patch.object(platform, "input_closed", return_value=False), \
                    patch.object(platform, "verify_session", return_value=("/session", "seat0")):
                for stale in [dict(request, request=6), dict(request, target="/test/stale"),
                              dict(request, challenge=2)]:
                    read.return_value = stale
                    agent.receive(0, 0)
                reply.assert_not_called()
                read.return_value = request
                agent.receive(0, 0)
            reply.assert_called_once_with()
            self.assertIsNone(agent.pending)
        agent.remove_from_connection()

    def test_pair_pin_passkey_rejection_revocation_and_timeout(self):
        for method, action, value, expected in [
                ("RequestPinCode", "pin", "A042", "A042"),
                ("RequestPasskey", "pin", "004242", 4242),
                ("RequestPinCode", "reject", "", "rejected"),
                ("RequestPasskey", "pin", "004242", "closed"),
                ("RequestPinCode", "pin", "A042", "timeout")]:
            with self.subTest(method=method, expected=expected):
                agent = platform.PairAgent("/org/wDeck/FixtureAgent", "/test/target", 9,
                                           Mock(), "25", ":1.45")
                reply, error = Mock(), Mock()
                try:
                    with patch.object(platform, "emit") as emit, \
                            patch.object(platform, "input_closed", return_value=expected == "closed"), \
                            patch.object(platform, "verify_session"), \
                            patch.object(platform, "read_request", return_value={
                                "request": 9, "target": "/test/target", "challenge": 1,
                                "action": action, "value": value}):
                        getattr(agent, method)("/test/target", reply, error, ":1.45")
                        agent.DisplayPasskey("/test/target", 123456, 5, ":1.45")
                        self.assertEqual(emit.call_count, 1)
                        if expected == "timeout":
                            agent.deadline = 0
                        agent.receive(0, 0)
                        if isinstance(expected, int) or expected == "A042":
                            reply.assert_called_once_with(expected)
                            self.assertIsNone(agent.done)
                        else:
                            reply.assert_not_called()
                            self.assertEqual(agent.done, "rejected" if expected == "closed" else expected)
                            self.assertEqual(error.call_count, int(action == "reject"))
                finally:
                    agent.remove_from_connection()

    def test_bluez_display_withdrawal_does_not_invent_a_pairing_result(self):
        agent = platform.PairAgent("/org/wDeck/FixtureAgent", "/test/target", 7,
                                   Mock(), "25", ":1.45")
        try:
            with patch.object(platform, "emit") as emit:
                for entered in (0, 4, 6):
                    agent.DisplayPasskey("/test/target", 123456, entered, ":1.45")
                agent.Cancel(":1.45")
                agent.Cancel(":1.45")
                self.assertEqual([c.args[0]["event"] for c in emit.call_args_list],
                                 ["display", "working"])
                self.assertIsNone(agent.done)
        finally:
            agent.remove_from_connection()


class AllyLoginFixture(platform.dbus.service.Object):
    SUPPORTS_MULTIPLE_OBJECT_PATHS = True
    SEAT = platform.LOGIN_ROOT + "/seat/seat0"
    SESSION = platform.LOGIN_ROOT + "/session/_7"

    def __init__(self, node):
        self.name = platform.dbus.service.BusName(LOGIN, platform.BUS)
        super().__init__(self.name, platform.LOGIN_ROOT)
        self.add_to_connection(platform.BUS, self.SESSION)
        self.add_to_connection(platform.BUS, self.SEAT)
        self.node = node
        self.locked = False
        self.calls = []

    @platform.dbus.service.method(LOGIN + ".Manager", in_signature="s", out_signature="o")
    def GetSession(self, _id):
        return self.SESSION

    @platform.dbus.service.method(LOGIN + ".Manager", in_signature="u", out_signature="o")
    def GetSessionByPID(self, _pid):
        return self.SESSION

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="s", out_signature="a{sv}")
    def GetAll(self, _interface):
        return {"Id": "7", "User": platform.dbus.Struct((platform.dbus.UInt32(os.geteuid()),
                platform.dbus.ObjectPath("/test/user"))), "Type": "wayland",
                "Seat": platform.dbus.Struct(("seat0", platform.dbus.ObjectPath(self.SEAT))),
                "Active": True, "Remote": False, "LockedHint": self.locked, "State": "active"}

    @platform.dbus.service.method(platform.PROPERTIES, in_signature="ss", out_signature="v")
    def Get(self, _interface, key):
        if key == "ActiveSession":
            return platform.dbus.Struct(("7", platform.dbus.ObjectPath(self.SESSION)))
        if key == "PreparingForSleep":
            return False
        raise platform.dbus.DBusException("unknown fixture property")

    @platform.dbus.service.method(LOGIN + ".Session", in_signature="ssu")
    def SetBrightness(self, subsystem, name, level):
        self.calls.append((str(subsystem), str(name), int(level)))
        AllyBacklightTest.brightness(self.node, int(level), int(level))


class AllyBacklightTest(unittest.TestCase):
    def setUp(self):
        folder = self.enterContext(tempfile.TemporaryDirectory())
        self.sysfs = Path(folder) / "sys"
        self.enterContext(patch.object(platform, "SYSFS", self.sysfs))
        self.enterContext(patch.object(platform, "ALLY_MODE", "managed"))
        self.enterContext(patch.object(platform.time, "sleep"))
        self.drm = self.sysfs / "class/drm"
        self.drm.mkdir(parents=True)
        self.backlights = self.sysfs / "class/backlight"
        self.backlights.mkdir()
        self.driver = self.sysfs / "bus/pci/drivers/amdgpu"
        self.driver.mkdir(parents=True)
        self.gpu = self.sysfs / "devices/pci0000:00/0000:00:01.0"
        self.card = self.gpu / "drm/card3"
        self.card.mkdir(parents=True)
        (self.gpu / "vendor").write_text("0x1002\n")
        (self.gpu / "driver").symlink_to(self.driver)
        (self.card / "device").symlink_to(self.gpu)
        (self.drm / self.card.name).symlink_to(self.card)
        self.panel = self.connector("card3-eDP-1")
        self.logind = self.enterContext(patch.object(platform, "ally_session", return_value=(":1.83", "/test/session")))
        self.interface = self.enterContext(patch.object(platform, "interface"))

    def connector(self, name, status="connected"):
        panel = self.card / name
        panel.mkdir()
        (panel / "status").write_text(status + "\n")
        (self.drm / panel.name).symlink_to(panel)
        return panel

    def lamp(self, parent, name="native-panel", kind="raw"):
        node = parent / "backlight" / name
        node.mkdir(parents=True)
        (node / "type").write_text(kind)
        (node / "max_brightness").write_text("255\n")
        self.brightness(node, 79, 77)
        (self.backlights / name).symlink_to(node)
        return node

    @staticmethod
    def brightness(node, requested, actual):
        (node / "brightness").write_text(str(requested))
        (node / "actual_brightness").write_text(str(actual))

    def write(self, **changes):
        return platform.dispatch({"op": "ally.backlight.set", "session": "7",
                                  "expected": 79, "percent": 1} | changes)

    def test_connected_amd_edp_modern_and_legacy_topology_use_actual_reading(self):
        external = self.connector("card3-DP-1")
        self.lamp(external, "external")
        self.lamp(self.panel, "firmware-response", kind="firmware")
        for parent in (self.panel, self.gpu):
            with self.subTest(parent=parent):
                node = self.lamp(parent)
                response = platform.dispatch({"op": "ally.backlight.read"})
                self.assertEqual((response["requested"], response["actual"], response["percent"]), (79, 77, 30))
                (self.backlights / node.name).unlink()
        self.logind.assert_not_called()
        self.interface.assert_not_called()

    def test_undiscoverable_ambiguous_unreadable_and_wrong_driver_do_not_write(self):
        # An external DRM connector, firmware entry, or unrelated backlight
        # may exist without any supported internal panel.
        external = self.connector("card3-DP-1")
        self.lamp(external, "external")
        self.lamp(self.gpu, "firmware", kind="firmware")
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        node = self.lamp(self.panel)
        second = self.connector("card3-eDP-2")
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        (second / "status").write_text("disconnected")
        extra = self.lamp(self.gpu, "second-native")
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        (self.backlights / extra.name).unlink()
        (self.gpu / "vendor").write_text("0x8086")
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        (self.gpu / "vendor").write_text("0x1002")
        writable = node / "brightness"
        writable.chmod(0o444)
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        writable.chmod(0o644)
        (node / "actual_brightness").unlink()
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        self.assertEqual((node / "brightness").read_text(), "79")
        self.logind.assert_not_called()
        self.interface.assert_not_called()

    def test_gpu_bound_backlight_needs_unambiguous_internal_connector(self):
        self.lamp(self.gpu)
        self.connector("card3-LVDS-1")
        with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
            self.write()
        self.logind.assert_not_called()
        self.interface.assert_not_called()

    def test_active_write_never_turns_off_panel_and_requires_two_matching_reads(self):
        node = self.lamp(self.panel)
        set_light = self.interface.return_value.SetBrightness

        def accept(_subsystem, _name, level, **_):
            self.brightness(node, level, 77)

        def advance(*_):
            self.brightness(node, 3, 3)

        set_light.side_effect = accept
        platform.time.sleep.side_effect = advance
        after = self.write()
        self.assertEqual((after["requested"], after["actual"]), (3, 3))
        self.interface.assert_called_once_with(":1.83", "/test/session", platform.LOGIN + ".Session")
        set_light.assert_called_once_with("backlight", node.name, 3, timeout=platform.DBUS_TIMEOUT)
        self.assertEqual(platform.time.sleep.call_count, 2)
        for value in (False, 0, 101):
            with self.subTest(value=value), self.assertRaisesRegex(platform.DeviceError, "invalid"):
                self.write(percent=value)
        self.assertEqual(set_light.call_count, 1)

    def test_reported_actual_mismatch_and_one_matching_sample_are_failure(self):
        node = self.lamp(self.panel)
        set_light = self.interface.return_value.SetBrightness

        def clear_after_match(_):
            self.brightness(node, 3, 77)

        set_light.side_effect = lambda *_args, **_kw: self.brightness(node, 3, 3)
        platform.time.sleep.side_effect = clear_after_match
        with self.assertRaisesRegex(platform.DeviceError, "changed"):
            self.write()
        self.assertEqual(set_light.call_count, 1)
        self.assertEqual((node / "actual_brightness").read_text(), "77")

    def test_stale_value_inactive_seat_and_changed_panel_refuse_before_write(self):
        node = self.lamp(self.gpu)
        with self.assertRaisesRegex(platform.DeviceError, "changed"):
            self.write(expected=1)
        self.logind.assert_not_called()
        self.logind.side_effect = platform.DeviceError("inactive")
        with self.assertRaisesRegex(platform.DeviceError, "inactive"):
            self.write()

        def reconnect(_session):
            alias = self.backlights / node.name
            alias.unlink()
            node.rename(node.with_name("old"))
            self.lamp(self.gpu)
            return ":1.83", "/test/session"

        self.logind.side_effect = reconnect
        with self.assertRaisesRegex(platform.DeviceError, "changed"):
            self.write()
        self.interface.assert_not_called()

    def test_display_review_cannot_retarget_after_replug_or_scale_change(self):
        node = self.lamp(self.panel)
        read = platform.dispatch({"op": "ally.backlight.read"})
        approved = [read["max"], read["proof"]]
        (node / "max_brightness").write_text("256")
        with self.assertRaisesRegex(platform.DeviceError, "changed"):
            self.write(reviewed=approved)
        (self.backlights / node.name).unlink()
        node.rename(node.with_name("old"))
        self.lamp(self.panel)
        with self.assertRaisesRegex(platform.DeviceError, "changed"):
            self.write(reviewed=approved)
        self.logind.assert_not_called()
        self.interface.assert_not_called()

    def test_suspended_time_can_expire_the_backlight_write_before_submission(self):
        self.lamp(self.panel)
        with patch.object(platform.time, "clock_gettime_ns", side_effect=[0, 500_000_000]) as clock:
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                self.write()
        self.assertTrue(all(call.args == (platform.time.CLOCK_BOOTTIME,) for call in clock.call_args_list))
        self.interface.assert_not_called()

    def test_login_bus_uses_shared_ally_seat_and_refuses_after_lock(self):
        node = self.lamp(self.panel)
        login = AllyLoginFixture(node)
        self.addCleanup(login.remove_from_connection)
        helper = Path(__file__).resolve().parents[3] / "platform/armada/ally.py"
        environment = os.environ | {"WDECK_DEVICE_ALLY": "managed", "WDECK_SESSION_ID": "7",
                                    "WDECK_SEAT_PID": str(os.getpid()),
                                    "WDECK_DEVICE_ALLY_HELPER": str(helper)}
        script = ("import runpy, sys; from pathlib import Path; m=runpy.run_path(sys.argv[1]); "
                  "m['main'].__globals__['SYSFS']=Path(sys.argv[2]); m['main']()")
        context = GLib.MainContext.default()

        def call(expected):
            with subprocess.Popen([sys.executable, "-I", "-B", "-c", script, spec.origin, self.sysfs],
                                  env=environment, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                request = {"op": "ally.backlight.set", "session": "7", "expected": expected, "percent": 25}
                child.stdin.write((json.dumps(request) + "\n").encode())
                child.stdin.close()
                try:
                    end = time.monotonic() + 5
                    while time.monotonic() < end:
                        while context.pending():
                            context.iteration(False)
                        if select.select([child.stdout], [], [], 0.01)[0]:
                            line = child.stdout.readline()
                            self.assertTrue(line, "Ally device adapter exited without a response")
                            return json.loads(line)
                    self.fail("Ally device adapter timed out")
                finally:
                    if child.poll() is None:
                        child.kill()

        result = call(79)
        self.assertEqual(result["ok"]["actual"], 64)
        self.assertEqual(login.calls, [("backlight", node.name, 64)])
        login.locked = True
        self.assertEqual(call(64), {"error": "inactive"})
        self.assertEqual(len(login.calls), 1)

    def test_refuses_raw_arm_backlight_and_unmanaged_ally_writes(self):
        self.lamp(self.panel)
        with self.assertRaisesRegex(platform.DeviceError, "invalid"):
            platform.dispatch({"op":"brightness", "id":"ae94000.dsi.0", "value":0, "session":"7"})
        with patch.object(platform, "ALLY_MODE", "blocked"):
            with self.assertRaisesRegex(platform.DeviceError, "inactive"):
                self.write()
            with self.assertRaisesRegex(platform.DeviceError, "unavailable"):
                platform.dispatch({"op":"ally.backlight.read"})
        self.interface.assert_not_called()


class AllySessionTest(unittest.TestCase):
    def test_exact_session_detached_check_and_pinned_login_owner(self):
        with tempfile.TemporaryDirectory() as folder:
            marker = Path(folder) / "detached"
            helper = Path(folder) / "ally.py"
            helper.write_text(
                "from pathlib import Path\n"
                "def check_session(detached=False):\n"
                "    if not detached:\n"
                "        raise RuntimeError()\n"
                f"    Path({str(marker)!r}).write_text('verified')\n")
            environment = {"WDECK_SESSION_ID": "7", "WDECK_DEVICE_ALLY_HELPER": str(helper)}
            with (patch.dict(os.environ, environment),
                  patch.object(platform, "ALLY_MODE", "managed"),
                  patch.object(platform, "BUS") as bus,
                  patch.object(platform, "interface") as interfaces):
                bus.get_name_owner.side_effect = [":1.83", ":1.83", ":1.83", ":1.84"]
                interfaces.return_value.GetSession.return_value = "/test/session"
                with self.assertRaisesRegex(platform.DeviceError, "inactive"):
                    platform.verify_session("8")
                interfaces.assert_not_called()
                self.assertEqual(platform.verify_session("7"), ("/test/session", "seat0"))
                self.assertEqual(marker.read_text(), "verified")
                interfaces.assert_called_once_with(":1.83", platform.LOGIN_ROOT, platform.LOGIN + ".Manager")
                with self.assertRaisesRegex(platform.DeviceError, "inactive"):
                    platform.verify_session("7")

    def test_wireless_does_not_submit_after_preflight_loses_seat(self):
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "verify_session", side_effect=[("/test/session", "seat0"),
                                                                   platform.DeviceError("inactive")]),
              patch.object(platform, "BUS"),
              patch.object(platform, "bt_target"),
              patch.object(platform, "set_prop") as write):
            with self.assertRaisesRegex(platform.DeviceError, "inactive"):
                platform.dispatch({"op":"bt.power", "id":ADAPTER, "value":True, "session":"7"})
        write.assert_not_called()


    def test_radio_owner_restart_during_seat_claim_cannot_retarget(self):
        operations = [
            {"op": "bt.power", "id": ADAPTER, "value": False},
            {"op": "bt.remove", "id": PAD},
        ]
        for request in operations:
            with (self.subTest(op=request["op"]),
                  patch.object(platform, "ALLY_MODE", "managed"),
                  patch.object(platform, "verify_session", return_value=("/test/session", "seat0")),
                  patch.object(platform, "BUS") as bus,
                  patch.object(platform, "interface") as interface,
                  patch.object(platform, "set_prop") as set_prop):
                bus.get_name_owner.side_effect = [":1.83", ":1.84"]
                with self.assertRaisesRegex(platform.DeviceError, "changed"):
                    platform.dispatch(request | {"session": "7"})
                interface.assert_not_called()
                set_prop.assert_not_called()

    def test_bluetooth_power_checks_and_writes_only_same_unique_owner(self):
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "verify_session", return_value=("/test/session", "seat0")),
              patch.object(platform, "BUS") as bus,
              patch.object(platform, "bt_target") as target,
              patch.object(platform, "set_prop") as write):
            bus.get_name_owner.return_value = ":1.83"
            platform.dispatch({"op": "bt.power", "id": ADAPTER, "value": False, "session": "7"})
            target.assert_called_once_with(ADAPTER, "Adapter1", ":1.83")
            write.assert_called_once_with(":1.83", ADAPTER, BLUEZ + ".Adapter1", "Powered", False)

    def test_suspend_during_seat_verification_cannot_issue_a_fresh_audio_permit(self):
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "boottime_ms", return_value=0) as clock,
              patch.object(platform, "verify_session") as verify):
            def verify_after_suspend(_session):
                clock.return_value = 2000
                return "/test/session", "seat0"

            verify.side_effect = verify_after_suspend
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                platform.dispatch({"op": "session", "session": "7"})
            verify.assert_called_once_with("7")

    def test_suspend_during_bluetooth_seat_verification_cannot_refresh_the_permit(self):
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "BUS") as bus,
              patch.object(platform, "boottime_ms", return_value=0) as clock,
              patch.object(platform, "verify_session") as verify,
              patch.object(platform, "bt_target") as target,
              patch.object(platform, "set_prop") as write):
            def verify_after_suspend(_session):
                if verify.call_count == 2:
                    clock.return_value = 2000
                return "/test/session", "seat0"

            verify.side_effect = verify_after_suspend
            bus.get_name_owner.return_value = ":1.83"
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                platform.dispatch({"op": "bt.power", "id": ADAPTER, "value": False, "session": "7"})
            target.assert_not_called()
            write.assert_not_called()

    def test_slow_bluetooth_target_read_cannot_spend_expired_seat_grant(self):
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "verify_session", return_value=("/test/session", "seat0")),
              patch.object(platform, "BUS") as bus,
              patch.object(platform, "boottime_ms", side_effect=[0, 0, 501]),
              patch.object(platform, "bt_target") as target,
              patch.object(platform, "set_prop") as write):
            bus.get_name_owner.return_value = ":1.83"
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                platform.dispatch({"op": "bt.power", "id": ADAPTER, "value": False, "session": "7"})
            target.assert_called_once_with(ADAPTER, "Adapter1", ":1.83")
            write.assert_not_called()

    def test_wifi_scan_reauthorizes_each_adapter_and_stops_on_a_slow_read(self):
        first, second = "/test/wifi/1", "/test/wifi/2"
        with (patch.object(platform, "ALLY_MODE", "managed"),
              patch.object(platform, "verify_session", return_value=("/test/session", "seat0")) as verify,
              patch.object(platform, "BUS") as bus,
              patch.object(platform, "boottime_ms", return_value=1) as clock,
              patch.object(platform, "wifi_radio", return_value=(True, True)),
              patch.object(platform, "wifi_devices", return_value=[(first, {}), (second, {})]),
              patch.object(platform, "prop") as prop,
              patch.object(platform, "interface") as interface):
            def read_last_scan(_service, device, _interface, _key, *, timeout):
                if device == second:
                    clock.return_value += 501
                return 1

            prop.side_effect = read_last_scan
            bus.get_name_owner.return_value = ":1.83"
            bus.call_blocking.return_value = ":1.83"
            with self.assertRaisesRegex(platform.DeviceError, "timeout"):
                platform.wifi_scan("7")
            self.assertEqual(verify.call_count, 3)
            interface.assert_called_once_with(":1.83", first, platform.NM_WIRELESS)
            interface.return_value.RequestScan.assert_called_once()

    def test_wifi_disconnect_checks_latest_ap_and_active_connection(self):
        point = access_point(connected=True, active="/test/active")
        settings = {"ActiveConnection": "/test/active", "DeviceType": 2, "Managed": True}
        connection = {"State": 2}
        for active_props in [["/test/other-ap"], [point["id"], "/test/other-connection"]]:
            with (patch.object(platform, "all_properties",
                               side_effect=[settings, {"ActiveAccessPoint": point["id"]}]),
                  patch.object(platform, "wifi_active", return_value=connection),
                  patch.object(platform, "read_point", return_value=point),
                  patch.object(platform, "interface") as interface,
                  patch.object(platform, "prop", side_effect=active_props)):
                with self.assertRaisesRegex(platform.DeviceError, "changed"):
                    platform.check_point(platform.point_target(point), point["owner"], point["bus"],
                                         active_only=True)
                interface.assert_not_called()


if __name__ == "__main__":
    unittest.main()
