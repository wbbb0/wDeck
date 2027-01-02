"""Run with dbus-run-session -- /usr/bin/python3 -I -B crates/device/src/links/tests.py."""

import importlib.util
import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

# The existing wireless fixtures redirect the system bus to this private bus.
if not os.getenv("DBUS_SESSION_BUS_ADDRESS"):
    raise SystemExit("run under dbus-run-session")
here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("fixtures", here.parents[1] / "tests/platform_test.py")
fixtures = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixtures)
p = fixtures.platform
for part in ("netlink.py", "lan.py", "hotspot.py"):
    source = here / part
    exec(compile(source.read_bytes(), str(source), "exec"), vars(p))

dbus = p.dbus
IP4, WIRED, WIRED_ACTIVE, WIRED_IP4 = "/test/ip4", "/test/wired", "/test/active", "/test/ip4wired"
CLIENT = [sys.executable, "-I", "-B", __file__, "client"]


def client():
    # No kernel links, interfaces, UDP ports or routing tables are used.
    class Pipe:
        def __init__(self, *_):
            self.input, self.output = os.pipe()

        def fileno(self):
            return self.input

        def close(self):
            os.close(self.input)
            os.close(self.output)

        def bind(self, _):
            pass

        def setblocking(self, _):
            pass

    p.physical = {"wifi0": 3, "eth0": 7}.get
    p.addresses = lambda _: {(3, "192.168.8.2", 24), (7, "169.254.4.4", 16), (3, "10.11.11.1", 24)}
    p.secrets.randbelow = lambda _: 11
    p.forwarding_off = lambda name: True
    p.dump = lambda kind, end: ()
    p.dhcp_socket = Pipe
    with patch.object(p.socket, "socket", Pipe):
        p.main()


class Network(fixtures.NetworkFixture):
    def __init__(self):
        super().__init__()
        self.active, self.active_profile = "/test/original", fixtures.PROFILE
        self.add_to_connection(p.BUS, self.active)
        self.state, self.device_state = 2, 100
        self.activation_delay = 10
        self.wifi_ip = "192.168.8.2"
        self.senders = []
        for path in (IP4, WIRED, WIRED_ACTIVE, WIRED_IP4):
            self.add_to_connection(p.BUS, path)

    @dbus.service.method(p.NM, out_signature="ao")
    def GetDevices(self):
        return [fixtures.WIFI_ADAPTER, WIRED]

    @dbus.service.method(p.NM, in_signature="a{sa{sv}}ooa{sv}", out_signature="ooa{sv}",
                         sender_keyword="sender")
    def AddAndActivateConnection2(self, settings, device, point, options, sender=None):
        self.senders.append(sender)
        self.wifi_ip = settings["ipv4"]["address-data"][0]["address"]
        return super().AddAndActivateConnection2(settings, device, point, options)

    @dbus.service.method(p.NM, in_signature="o", sender_keyword="sender")
    def DeactivateConnection(self, active, sender=None):
        self.senders.append(sender)
        super().DeactivateConnection(active)

    @dbus.service.method(p.PROPERTIES, in_signature="s", out_signature="a{sv}", path_keyword="path")
    def GetAll(self, interface, path=None):
        if path == WIRED:
            return {"DeviceType": 1, "State": 100, "Managed": True, "Interface": "eth0",
                    "IpInterface": "eth0", "Ip4Config": dbus.ObjectPath(WIRED_IP4),
                    "ActiveConnection": dbus.ObjectPath(WIRED_ACTIVE)}
        if path == WIRED_ACTIVE:
            return {"State": 2, "Devices": dbus.Array([WIRED], signature="o"),
                    "Ip4Config": dbus.ObjectPath(WIRED_IP4), "Vpn": False,
                    "Type": "802-3-ethernet", "Connection": dbus.ObjectPath("/test/wiredprofile"),
                    "Uuid": "00000000-0000-4000-8000-000000000002"}
        if interface == p.NM_IP4:
            address, prefix = (self.wifi_ip, 24) if path == IP4 else ("169.254.4.4", 16)
            return {"AddressData": dbus.Array([dbus.Dictionary(
                {"address": address, "prefix": dbus.UInt32(prefix)}, signature="sv")], signature="a{sv}")}
        fields = super().GetAll(interface, path)
        if interface == p.NM_DEVICE:
            fields.update(IpInterface="wifi0", Ip4Config=dbus.ObjectPath(IP4))
        if interface == p.NM_ACTIVE:
            fields.update(Vpn=False, Ip4Config=dbus.ObjectPath(IP4))
        if interface == p.NM_WIRELESS:
            fields.update(Mode=3 if self.last_trial else 2, WirelessCapabilities=0x60)
        return fields

    def changed(self, path, name, **fields):
        self.signal(path, p.PROPERTIES, "PropertiesChanged", "sa{sv}as", name, fields, [])


class Login(fixtures.LoginFixture):
    locked = False
    preparing = False
    current = "25"

    def __init__(self):
        super().__init__()
        self.add_to_connection(p.BUS, "/test/seat")

    @dbus.service.method(p.PROPERTIES, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return super().GetAll(interface) | {"State": "active", "LockedHint": self.locked}

    @dbus.service.method(p.PROPERTIES, in_signature="ss", out_signature="v")
    def Get(self, interface, key):
        if (interface, key) == (p.LOGIN + ".Seat", "ActiveSession"):
            return dbus.Struct((self.current, dbus.ObjectPath("/test/session")))
        if (interface, key) == (p.LOGIN + ".Manager", "PreparingForSleep"):
            return dbus.Boolean(self.preparing)
        raise dbus.DBusException("unexpected property")


class BusTests(unittest.TestCase):
    def setUp(self):
        self.network = Network()
        self.login = Login()
        self.addCleanup(self.network.remove_from_connection)
        self.addCleanup(self.login.remove_from_connection)

    def open(self, **request):
        child = subprocess.Popen(CLIENT, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 env=os.environ | {"WDECK_SESSION_ID": "25"})
        self.addCleanup(child.__exit__, None, None, None)
        self.addCleanup(child.kill)
        child.stdin.write((json.dumps(request | {"session": "25"}) + "\n").encode())
        child.stdin.flush()
        return child

    def read(self, child, *, quiet=False):
        context = p.GLib.MainContext.default()
        end = time.monotonic() + (0.1 if quiet else 5)
        while time.monotonic() < end:
            while context.pending():
                context.iteration(False)
            if select.select([child.stdout], [], [], 0.005)[0]:
                self.assertFalse(quiet, "unexpected revocation")
                line = child.stdout.readline()
                self.assertTrue(line, "adapter exited without result")
                return json.loads(line)
        if not quiet:
            self.fail("adapter timed out")

    def test_multiple_lans_ignore_primary_proxy_and_other_adapter_then_revoke(self):
        links = self.read(self.open(op="list"))["ok"]
        self.assertEqual([link["address"] for link in links], ["192.168.8.2", "169.254.4.4"])
        watch = self.open(op="watch", link=links[0])
        self.assertEqual(self.read(watch), {"ok": None})
        self.network.changed(p.NM_ROOT, p.NM, PrimaryConnection=dbus.ObjectPath(WIRED_ACTIVE))
        self.network.changed(WIRED, p.NM_DEVICE, State=30)
        self.network.changed(self.network.active, p.NM_ACTIVE, Default=False)
        self.network.changed(IP4, p.NM_IP4, Nameservers=dbus.Array([], signature="u"))
        self.read(watch, quiet=True)
        self.network.changed(IP4, p.NM_IP4, AddressData=dbus.Array([], signature="a{sv}"))
        self.assertEqual(self.read(watch), {"error": "changed"})
        self.network.wifi_ip = "192.168.8.3"
        self.assertEqual(self.read(self.open(op="watch", link=links[0])), {"error": "changed"})

    def test_input_checks_the_active_unlocked_seat_before_readiness(self):
        link = self.read(self.open(op="list"))["ok"][0]
        for name, value in (("active", False), ("locked", True),
                            ("preparing", True), ("current", "26")):
            with patch.object(self.login, name, value):
                self.assertEqual(self.read(self.open(op="watch_input", link=link)), {"error": "inactive"})

    def test_input_login_events_permanently_revoke_only_the_input_watch(self):
        link = self.read(self.open(op="list"))["ok"][0]
        files = self.open(op="watch", link=link)
        self.assertEqual(self.read(files), {"ok": None})
        manager, login = p.LOGIN + ".Manager", p.LOGIN + ".Session"
        for signal in (
                ("/test/session", login, "Lock", ""),
                (p.LOGIN_ROOT, manager, "PrepareForSleep", "b", True),
                (p.LOGIN_ROOT, manager, "SessionRemoved", "so", "25", "/test/session"),
                (p.LOGIN_ROOT, manager, "SeatRemoved", "so", "seat0", "/test/seat"),
                ("/test/session", p.PROPERTIES, "PropertiesChanged", "sa{sv}as",
                 login, {"Active": False}, []),
                ("/test/session", p.PROPERTIES, "PropertiesChanged", "sa{sv}as",
                 login, {"LockedHint": True}, []),
                ("/test/seat", p.PROPERTIES, "PropertiesChanged", "sa{sv}as",
                 p.LOGIN + ".Seat", {}, ["ActiveSession"])):
            child = self.open(op="watch_input", link=link)
            self.assertEqual(self.read(child), {"ok": None})
            self.network.signal(*signal)
            self.assertEqual(self.read(child), {"error": "changed"})
        child = self.open(op="watch_input", link=link)
        self.assertEqual(self.read(child), {"ok": None})
        self.network.signal("/other/session", login, "Lock", "")
        self.network.signal(p.LOGIN_ROOT, manager, "SessionRemoved", "so", "other", "/other/session")
        self.read(child, quiet=True)
        p.BUS.release_name(p.LOGIN)
        self.assertEqual(self.read(child), {"error": "changed"})
        self.read(files, quiet=True)

    def test_generation_and_disconnect(self):
        link = self.read(self.open(op="list"))["ok"][0]
        forged = link | {"generation": "stale"}
        self.assertEqual(self.read(self.open(op="watch", link=forged)), {"error": "changed"})
        watch = self.open(op="watch", link=link)
        self.assertEqual(self.read(watch), {"ok": None})
        self.network.changed(fixtures.WIFI_ADAPTER, p.NM_DEVICE, State=30)
        self.assertEqual(self.read(watch), {"error": "changed"})

    def hotspot(self):
        target = self.read(self.open(op="hotspots"))["ok"]["targets"][0]
        self.assertTrue(target["connected"])
        child = self.open(op="start", target=target)
        self.assertEqual(self.read(child)["ok"]["link"]["address"], "10.11.11.1")
        settings, _, _, options = self.network.last_trial
        self.assertEqual(options, {"persist": "volatile", "bind-activation": "dbus-client"})
        self.assertEqual(settings["ipv4"]["method"], "manual")
        self.assertEqual(settings["ipv6"]["method"], "disabled")
        self.assertFalse(settings["connection"]["autoconnect"])
        self.assertEqual(settings[p.WIFI_SECURITY]["psk-flags"], 2)
        return child

    def stop(self, child):
        child.stdin.write(b"stop\n")
        child.stdin.flush()
        return self.read(child)

    def test_stop_owns_single_client_and_checked_restore(self):
        child = self.hotspot()
        active = self.network.active
        self.assertEqual(self.stop(child), {"ok": None})
        self.assertEqual(self.network.calls, ["volatile", "saved"])
        self.assertEqual(self.network.writes, [("deactivate", active)])
        self.assertEqual(len(self.network.senders), 2)
        self.assertEqual(*self.network.senders)

    def test_changed_saved_profile_no_restore(self):
        child = self.hotspot()
        self.network.profiles[fixtures.PROFILE][1]["VersionId"] = dbus.UInt64(2)
        self.assertEqual(self.stop(child), {"error": "changed"})
        self.assertEqual(self.network.calls, ["volatile"])

    def test_replaced_activation_is_never_deactivated(self):
        child = self.hotspot()
        self.network.active = "/test/original"
        self.network.active_profile = fixtures.PROFILE
        self.assertEqual(self.stop(child), {"error": "changed"})
        self.assertFalse(self.network.writes)
        self.assertEqual(self.network.calls, ["volatile"])

    def test_changed_target_or_lost_session_never_starts(self):
        target = self.read(self.open(op="hotspots"))["ok"]["targets"][0]
        self.network.profiles[fixtures.PROFILE][1]["VersionId"] = dbus.UInt64(2)
        self.assertEqual(self.read(self.open(op="start", target=target)), {"error": "changed"})
        self.login.active = False
        self.assertEqual(self.read(self.open(op="start", target=target)), {"error": "inactive"})
        self.assertFalse(self.network.calls)

    def test_user_radio_off_does_not_restore_or_deactivate(self):
        child = self.hotspot()
        self.network.powered = False
        self.network.changed(p.NM_ROOT, p.NM, WirelessEnabled=False)
        self.assertEqual(self.read(child), {"error": "changed"})
        self.assertEqual(self.network.calls, ["volatile"])
        self.assertFalse(self.network.writes)

    def test_permission_denied_and_radio_off_never_activate(self):
        self.network.denied["settings.modify.own"] = "auth"
        self.assertEqual(self.read(self.open(op="hotspots")), {"error": "denied"})
        self.network.powered = False
        self.assertEqual(self.read(self.open(op="hotspots"))["ok"]["reason"], "radio")
        self.assertFalse(self.network.calls)


class ProtocolTests(unittest.TestCase):
    def test_no_dhcp_permission_or_ap_capability_rejects_before_writing(self):
        state = {"Interface": "test", "Managed": True, "DeviceType": 2, "State": 30}
        with (patch.object(p, "physical", return_value=3),
              patch.object(p, "all_properties", return_value=state),
              patch.object(p, "prop", return_value=0x60) as prop,
              patch.object(p, "wifi_device_activating", return_value=False),
              patch.object(p, "isolated", return_value=True) as isolated,
              patch.object(p, "dhcp_socket", side_effect=PermissionError) as dhcp):
            args = ("bus", "owner", "/device", time.monotonic() + 3)
            self.assertEqual(p.candidate(*args), (None, "dhcp"))
            dhcp.assert_called_once_with("test")
            isolated.return_value = False
            self.assertEqual(p.candidate(*args), (None, "upstream"))
            prop.return_value = 0x20
            self.assertEqual(p.candidate(*args), (None, "unsupported"))
            dhcp.assert_called_once()

    def test_limited_dhcp_no_gateway_no_dns_no_relay(self):
        leases = p.Leases("10.1.2.1")
        request = bytearray(236)
        request[:4] = bytes([1, 1, 6, 0])
        request[28] = 2
        request += p.COOKIE + bytes([53, 1, 1, 255])
        offer = leases.reply(request, 1)
        self.assertEqual(offer[16:20], socket.inet_aton("10.1.2.2"))
        self.assertEqual(offer[240:249], bytes([53, 1, 2, 54, 4, 10, 1, 2, 1]))
        self.assertEqual(offer[255:262], bytes([1, 4, 255, 255, 255, 0, 255]))
        request[242] = 3
        request[12:16] = offer[16:20]
        self.assertEqual(leases.reply(request, 2)[242], 5)
        self.assertIsNone(leases.reply(request, 603))
        request[242] = 1
        request[24] = 1
        self.assertIsNone(leases.reply(request, 604))
        request[24] = 0
        for i in range(65):
            request[33] = i
            self.assertEqual(leases.reply(request, 605) is not None, i < 64)
        self.assertEqual(len(leases.entries), 64)
        self.assertIsNone(leases.reply(request[:-1], 606))

    def test_kernel_evidence_and_no_upstream(self):
        data = struct.pack("=BBBBIHH4s", socket.AF_INET, 24, 0, 0, 9, 8, 2, socket.inet_aton("10.0.0.2"))
        self.assertEqual(p.kernel_address(data), (9, "10.0.0.2", 24, 0))
        route = struct.pack("=BBBBBBBBI", socket.AF_INET, 0, 0, 0, 254, 2, 0, 1, 0)
        self.assertTrue(p.upstream_route(route))
        link = struct.pack("=BxHiII", 0, 1, 5, p.IFF_UP | p.IFF_LOWER_UP, 0)
        with patch.object(p, "forwarding_off", return_value=False):
            self.assertFalse(p.isolated("test", 5, 1))
        with patch.object(p, "forwarding_off", return_value=True):
            with patch.object(p, "dump", side_effect=[[link], [route]]):
                self.assertFalse(p.isolated("test", 5, 1))
            with patch.object(p, "dump", return_value=[link]):
                self.assertFalse(p.isolated("test", 6, 1))


if __name__ == "__main__":
    if sys.argv[1:] == ["client"]:
        client()
    else:
        unittest.main()
