"""dbus-run-session -- /usr/bin/python3 -I -B crates/proxy/tests/network.py"""
import importlib.util
import ipaddress
import os
from pathlib import Path
import socket
import struct
import sys
import unittest
from unittest.mock import patch

here = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("links", here.parents[1] / "device/src/links/tests.py")
links = importlib.util.module_from_spec(spec)
spec.loader.exec_module(links)
p = links.p
source = here.parent / "src/network/local.py"
exec(compile(source.read_bytes(), str(source), "exec"), vars(p))
links.CLIENT = [sys.executable, "-I", "-B", __file__, "client"]
MAC = bytes.fromhex("02000000aa11")
LOCAL = bytes.fromhex("02000000ff11")


def row(ip, mac=MAC, state=2, index=3):
    data = struct.pack("=BxxxiHBBHH4s", socket.AF_INET, index, state, 0, 1, 8, 1, socket.inet_aton(ip))
    if mac:
        data += struct.pack("=HH6sxx", 10, 2, mac)
    return data


def fixture_dump(kind, _end):
    if kind == p.RTM_GETNEIGH:
        return [row("192.168.8.1"), row("192.168.8.2"), row("192.168.8.3", LOCAL),
                row("192.168.8.4", index=4), row("192.168.9.1"), row("192.168.8.5", None),
                row("192.168.8.6", state=4)]
    if kind == p.RTM_GETLINK:
        return [bytes(16) + struct.pack("=HH6sxx", 10, 1, LOCAL)]
    raise AssertionError("unexpected table")


def client():
    p.physical = {"wifi0": 3, "eth0": 7}.get
    p.addresses = lambda _: {(3, "192.168.8.2", 24)}
    p.host_names = lambda: {"192.168.8.1": "Studio"}
    p.dump = fixture_dump
    # GLib creates a local signal socketpair for its main loop.
    class LocalSocket(socket.socket):
        def __init__(self, family=-1, *args, **kwargs):
            if family != socket.AF_UNIX:
                raise AssertionError("unexpected network socket")
            super().__init__(family, *args, **kwargs)

    with patch.object(p.socket, "socket", LocalSocket):
        p.main()


class Network(links.Network):
    gateway = "192.168.8.1"
    race = False

    @p.dbus.service.method(p.PROPERTIES, in_signature="s", out_signature="a{sv}", path_keyword="path")
    def GetAll(self, interface, path=None):
        result = super().GetAll(interface, path)
        if interface == p.NM_IP4:
            result["Gateway"] = self.gateway
            if self.race:
                self.gateway = "192.168.8.254"
        return result


class Tests(unittest.TestCase):
    open = links.BusTests.open
    read = links.BusTests.read

    def setUp(self):
        self.network = Network()
        self.addCleanup(self.network.remove_from_connection)

    def snapshot(self):
        return self.read(self.open(op="network.read"))["ok"]["primary"]["network"]

    def test_only_primary_interface_and_existing_nonlocal_records(self):
        network = self.snapshot()
        local = network["local"]
        self.assertEqual(local["gateway"], "192.168.8.1")
        self.assertEqual(local["addresses"], ["192.168.8.2"])
        self.assertEqual((local["interface"], local["index"]), ("wifi0", 3))
        self.assertEqual(local["neighbors"], [
            {"ip": "192.168.8.1", "name": "Studio", "mac": "02:00:00:00:AA:11", "valid": True},
            {"ip": "192.168.8.5", "name": "", "mac": None, "valid": True},
            {"ip": "192.168.8.6", "name": "", "mac": "02:00:00:00:AA:11", "valid": False},
        ])
        self.network.gateway = ""
        self.assertIsNone(self.snapshot()["local"]["gateway"])
        self.network.race = True
        self.assertIsNone(self.snapshot()["local"])

    def test_address_and_gateway_events_without_an_activation_change(self):
        child = self.open(op="network.watch")
        self.assertEqual(self.read(child), {"event": "network_changed"})
        self.network.changed(links.IP4, p.NM_IP4, Gateway="192.168.8.254")
        self.assertEqual(self.read(child), {"event": "network_changed"})
        self.network.changed(links.IP4, p.NM_IP4, AddressData=p.dbus.Array([], signature="a{sv}"))
        self.assertEqual(self.read(child), {"event": "network_changed"})
        child.stdin.close()
        self.assertEqual(child.wait(timeout=3), 0)

    def test_truncating_a_table_cannot_create_a_unique_match(self):
        def many(kind, end):
            if kind == p.RTM_GETNEIGH:
                return [row(f"192.168.{n//250}.{n%250+1}") for n in range(257)]
            return fixture_dump(kind, end)

        with (patch.object(p, "host_names", return_value={}),
              patch.object(p, "addresses", return_value={(3, "192.168.7.1", 16)}),
              patch.object(p, "dump", side_effect=many)):
            self.assertIsNone(p.cache(3, [ipaddress.ip_interface("192.168.7.1/16")], None, 1))

    def test_neighbor_subscription_is_scoped_and_silent_when_idle(self):
        class Socket:
            def __init__(self, *_):
                self.read, self.write = os.pipe()

            def fileno(self):
                return self.read

            def close(self):
                os.close(self.read)
                os.close(self.write)

            def bind(self, _):
                pass

            def setblocking(self, _):
                pass

        events = []
        with (patch.object(p.socket, "socket", Socket),
              patch.object(p, "dump", return_value=[row("192.168.8.1")]),
              patch.object(p.GLib, "io_add_watch", return_value=42) as subscribe,
              patch.object(p.GLib, "source_remove") as remove):
            control = p.watch_neighbors(None, lambda: events.append(1), None)
            subscribe.assert_not_called()
            request = b'["02:00:00:00:AA:11",3,"192.168.8.1"]\n'
            with patch.object(p.os, "read", return_value=request):
                control(0, p.GLib.IO_IN)
                control(0, p.GLib.IO_IN)
            self.assertEqual(len(events), 0)
            notify = subscribe.call_args.args[-1]
            for data, count in [(row("192.168.8.1"), 1), (row("192.168.8.7", index=4), 1),
                                (row("192.168.8.1", state=4), 2), (row("192.168.8.7"), 3),
                                (row("192.168.8.1", LOCAL), 4)]:
                with patch.object(p, "netlink_messages", return_value=[(p.RTM_NEWNEIGH, data)]):
                    self.assertTrue(notify(0, p.GLib.IO_IN))
                    self.assertEqual(len(events), count - 1)
            with patch.object(p.os, "read", return_value=b"null\n"):
                control(0, p.GLib.IO_IN)
            remove.assert_called_once_with(42)


if __name__ == "__main__":
    if sys.argv[1:] == ["client"]:
        client()
    else:
        unittest.main()
