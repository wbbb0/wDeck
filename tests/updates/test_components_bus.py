"""Exercise real GIO messages using only a disposable non-system bus and a fake checker."""
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_components as fixtures
sys.path.pop(0)

try:
    from gi.repository import Gio, GLib
except ImportError:
    raise unittest.SkipTest("PyGObject unavailable") from None
sys.path.insert(0, str(fixtures.SYSTEM))
import endpoint
sys.path.pop(0)


class Wire(fixtures.Fixture):
    def setUp(self):
        super().setUp()
        config = self.root / "isolated.conf"
        config.write_text(f"""<busconfig>
          <type>session</type><listen>unix:tmpdir={self.root}</listen>
          <policy context="default">
            <allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/>
          </policy></busconfig>""")
        daemon = subprocess.Popen(["dbus-daemon", "--nofork", "--print-address=1", "--config-file=" + str(config)],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        self.addCleanup(daemon.stdout.close)
        self.addCleanup(daemon.wait, timeout=3)
        self.addCleanup(daemon.terminate)
        address = daemon.stdout.readline().strip()
        self.assertTrue(address.startswith("unix:"))
        def connect():
            flags = Gio.DBusConnectionFlags
            bus = Gio.DBusConnection.new_for_address_sync(
                address, flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
            bus.set_exit_on_close(False)
            self.addCleanup(bus.close_sync, None)
            return bus
        self.bus, self.client = connect(), connect()
        self.endpoint = endpoint.Endpoint(self.service)
        self.addCleanup(self.endpoint.pool.shutdown)
        self.node = endpoint.interface()
        self.bus.register_object(endpoint.OBJECT, self.node.interfaces[0], self.endpoint.call, None, None)
        self.loop = GLib.MainLoop()
        thread = threading.Thread(target=self.loop.run)
        thread.start()
        self.addCleanup(thread.join, 3)
        self.addCleanup(self.loop.quit)
        self.authority.peer.side_effect = lambda sender, **kw: fixtures.c.Peer(sender, 1000, 121, 52, "s3")
        self.request.sender = self.client.get_unique_name()

    def call(self, method, args=(), fds=()):
        request, result = endpoint.METHODS[method]
        descriptors = Gio.UnixFDList.new()
        for fd in fds:
            descriptors.append(fd)
        response, _ = self.client.call_with_unix_fd_list_sync(
            self.bus.get_unique_name(), endpoint.OBJECT, endpoint.NAME, method,
            GLib.Variant("(" + "".join(request) + ")", args),
            GLib.VariantType.new("(" + "".join(result) + ")"), Gio.DBusCallFlags.NO_AUTO_START,
            4000, descriptors if fds else None, None)
        return response.unpack()

    def test_private_bus_unix_fds_inventory_binding_and_control(self):
        self.assertEqual(json.loads(bytes(self.call("Inventory")[0]))["version"], 1)
        with self.descriptors("A") as fds:
            binding = self.call("Reserve", ("install", [fixtures.NAME], [0, 1, 2]), fds)
        self.assertEqual(list(map(len, binding)), [16, 32])
        self.assertEqual(self.call("Status", binding), (*binding, fixtures.c.VERIFYING))
        self.assertEqual(self.call("Apply", binding), (*binding, fixtures.c.COMPLETE))
        self.assertEqual(self.call("Cancel", binding), (*binding, fixtures.c.COMPLETE))
        self.assertEqual(self.call("Status", binding), (*binding, fixtures.c.COMPLETE))
        inventory = json.loads(bytes(self.call("Inventory")[0]))
        self.assertEqual(inventory["components"][fixtures.NAME]["status"], "enabled")
        with self.descriptors("A") as fds, self.assertRaises(GLib.Error):
            self.call("Reserve", ("update", [fixtures.NAME], [0, 0, 2]), fds)
        with self.assertRaises(GLib.Error):
            self.call("Apply", (binding[0], [1]))
        self.assertEqual(self.call("Acquire", (123, 456)), (2,))
        self.assertEqual(self.call("Release", (123, 456)), (2,))

    def test_private_connection_credentials_and_session_checks(self):
        authority = endpoint.Authority(self.bus)
        sender = self.client.get_unique_name()
        # Resolve credentials from this private connection only. No logind is present.
        with patch.object(endpoint.pwd, "getpwnam", return_value=Mock(pw_uid=os.getuid())):
            if os.getuid():
                self.assertEqual(authority._credentials(sender)[:2], (os.getuid(), os.getpid()))
            with self.assertRaises((GLib.Error, RuntimeError)):
                authority.peer(sender)
        props = dict(User=(1000, "/a"), Seat=("seat0", "/b"), Active=True,
                     LockedHint=False, Remote=False, Desktop="gamescope")
        path = "/session/s"
        group = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/wdeck-core-321.scope"
        with patch.object(Path, "read_text", return_value=group):
            with patch.object(authority, "_call", side_effect=[("s", path), props]):
                self.assertEqual(authority._login(1000, 123), "s")
            for diff in ({"Active": False}, {"Remote": True}, {"LockedHint": True}, {"User": (1, "/b")}):
                with patch.object(authority, "_call", side_effect=[("s", path), props | diff]), \
                        self.assertRaises(RuntimeError):
                    authority._login(1000, 123)
            with patch.object(Path, "read_text", return_value=group + "/another"), \
                    patch.object(authority, "_call", side_effect=[("s", path), props]), \
                    self.assertRaises(RuntimeError):
                authority._login(1000, 123)

    def test_fixed_authorization_request_binding_and_non_cached_verdict(self):
        fake = Mock()
        check = endpoint.Challenge(fake, self.client.get_unique_name(), "b" * 32, "c" * 64)
        for allowed, challenge, info, expected in [
            (True, False, {}, fixtures.c.ACCEPTED), (False, True, {}, fixtures.c.DESKTOP),
            (False, False, {}, fixtures.c.DENIED), (False, False, {"polkit.dismissed": "true"}, fixtures.c.CANCELLED),
            (True, False, {"polkit.temporary_authorization_id": "1"}, fixtures.c.DENIED)
        ]:
            fake.call_sync.return_value = GLib.Variant("((bba{ss}))", ((allowed, challenge, info),))
            self.assertEqual(check.check(), expected)
        arguments = fake.call_sync.call_args.args
        self.assertEqual(arguments[:4], (*endpoint.ROUTE, "CheckAuthorization"))
        subject, action, details, flags, token = arguments[4].unpack()
        self.assertEqual(subject, ("system-bus-name", {"name": self.client.get_unique_name()}))
        self.assertEqual((action, flags, token), ("org.wdeck.system.apply", 1, "b" * 32))
        self.assertEqual(details, {"wdeck.operation": "b" * 32, "wdeck.target": "c" * 64})
        check.cancel()
        self.assertTrue(check.cancelled.is_cancelled())
        self.assertEqual(fake.call.call_args.args[3], "CancelCheckAuthorization")


if __name__ == "__main__":
    unittest.main()
