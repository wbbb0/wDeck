"""Runs the production daemon on a fresh D-Bus session bus."""
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import time
import unittest

import dbus
from dbus.lowlevel import SignalMessage
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


ROOT = Path(__file__).resolve().parents[2]
DAEMON = ROOT / "platform/armada/notifications.py"
NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"


class Process:
    def __init__(self):
        self.process = subprocess.Popen([sys.executable, "-I", "-u", str(DAEMON)], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.inbox = []
        self.buffer = bytearray()
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)
        self.ready = self.event("ready")

    def event(self, kind, predicate=lambda _event: True, timeout=2):
        deadline = time.monotonic() + timeout
        while True:
            for index, event in enumerate(self.inbox):
                if event["event"] == kind and predicate(event):
                    return self.inbox.pop(index)
            if not self.selector.select(max(0, deadline - time.monotonic())):
                raise AssertionError(f"Notification event {kind} missing, pending events: {self.inbox}")
            data = os.read(self.process.stdout.fileno(), 8192)
            if not data:
                error = self.process.stderr.read().decode("utf-8", "replace")
                raise AssertionError(f"Notification daemon exited while waiting for {kind}: {error}")
            self.buffer.extend(data)
            while (newline := self.buffer.find(b"\n")) >= 0:
                self.inbox.append(json.loads(self.buffer[:newline]))
                del self.buffer[:newline + 1]

    def command(self, command):
        self.process.stdin.write(json.dumps(command).encode("utf-8") + b"\n")
        self.process.stdin.flush()

    def invoke(self, entry, request="test", key="open"):
        self.command({"command": "invoke", "instance": entry["instance"], "id": entry["id"],
                      "generation": entry["generation"], "key": key, "request": request})
        return self.event("result", lambda event: event["request"] == request)

    def close(self):
        try:
            if self.process.poll() is None:
                self.command({"command": "shutdown"})
                self.process.wait(timeout=2)
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait(timeout=2)
            self.selector.close()
            for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
                stream.close()


def api(bus):
    return dbus.Interface(bus.get_object(NAME, PATH, introspect=False), NAME)


def notify(bus, *, identifier=0, title="message", body="body", actions=("open", "Open"), timeout=0, hints=None):
    return int(api(bus).Notify("fixture", dbus.UInt32(identifier), "", title, body,
                               dbus.Array(actions, signature="s"), dbus.Dictionary(hints or {}, signature="sv"),
                               dbus.Int32(timeout), timeout=2))


def pump(predicate, timeout=2):
    context = GLib.MainContext.default()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        if predicate():
            return
        time.sleep(0.005)
    raise AssertionError("Expected D-Bus signal was not received")


class Notifications(unittest.TestCase):
    def setUp(self):
        self.bus = dbus.SessionBus(private=True)
        self.addCleanup(self.bus.close)
        self.other = dbus.SessionBus(private=True)
        self.addCleanup(self.other.close)
        self.assertFalse(self.bus.name_has_owner(NAME))

    def start(self):
        process = Process()
        self.addCleanup(process.close)
        self.assertTrue(process.ready["owned"])
        return process

    def test_does_not_replace_or_queue_for_existing_owner(self):
        self.bus.request_name(NAME, dbus.bus.NAME_FLAG_ALLOW_REPLACEMENT)
        first_owner = self.bus.get_name_owner(NAME)
        process = Process()
        self.addCleanup(process.close)
        self.assertFalse(process.ready["owned"])
        self.assertEqual(process.ready["reason"], "already_owned")
        self.assertEqual(process.process.wait(timeout=2), 3)
        self.assertEqual(self.bus.get_name_owner(NAME), first_owner)
        self.bus.release_name(NAME)
        self.assertFalse(self.bus.name_has_owner(NAME))

    def test_replacement_is_scoped_and_actions_are_unicast(self):
        process = self.start()
        target = self.bus.get_name_owner(NAME)
        first_signals = []
        foreign_signals = []
        for connection, sink in ((self.bus, first_signals), (self.other, foreign_signals)):
            connection.add_signal_receiver(lambda identifier, key, sink=sink: sink.append((int(identifier), str(key))),
                                           "ActionInvoked", NAME, target, PATH)
        first_id = notify(self.bus)
        original = process.event("notify")
        self.assertEqual(notify(self.bus, identifier=first_id, title="replacement"), first_id)
        replacement = process.event("notify")
        self.assertGreater(replacement["generation"], original["generation"])
        self.assertNotEqual(notify(self.other, identifier=first_id, title="foreign"), first_id)
        foreign = process.event("notify")
        api(self.other).CloseNotification(dbus.UInt32(first_id))
        self.assertFalse(process.invoke(original)["ok"])
        self.assertFalse(process.invoke(replacement, key="arbitrary-command")["ok"])
        self.assertTrue(process.invoke(replacement)["ok"])
        self.assertEqual(process.event("closed")["reason"], 2)
        self.assertFalse(process.invoke(replacement)["ok"])
        pump(lambda: bool(first_signals))
        self.assertEqual(first_signals, [(first_id, "open")])
        self.assertEqual(foreign_signals, [])
        api(self.other).CloseNotification(dbus.UInt32(foreign["id"]))
        self.assertEqual(process.event("closed")["reason"], 3)

    def test_expiration_owner_loss_and_forged_bus_signal(self):
        process = self.start()
        notify(self.bus, timeout=35)
        expiring = process.event("notify")
        self.assertEqual(process.event("closed")["reason"], 1)
        self.assertFalse(process.invoke(expiring)["ok"])

        notify(self.bus, timeout=35)
        pending = process.event("notify")
        notify(self.bus, identifier=pending["id"], timeout=0)
        replacement = process.event("notify")
        time.sleep(0.060)
        self.assertTrue(process.invoke(replacement)["ok"])
        self.assertEqual(process.event("closed")["reason"], 2)

        notify(self.other)
        pending = process.event("notify")
        forged = SignalMessage("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged")
        forged.set_destination(self.bus.get_name_owner(NAME))
        name = self.other.get_unique_name()
        forged.append(name, name, "", signature="sss")
        self.bus.send_message(forged)
        self.bus.flush()
        api(self.bus).GetCapabilities(timeout=2)
        self.assertEqual(process.invoke(pending, key="unbound")["reason"], "invalid_action")
        self.other.close()
        closed = process.event("closed")
        self.assertEqual((closed["id"], closed["reason"]), (pending["id"], 4))
        self.assertFalse(process.invoke(pending)["ok"])

    def test_plain_text_limits_and_resident_action(self):
        process = self.start()
        self.assertEqual(list(api(self.bus).GetCapabilities()), ["actions", "body"])
        self.assertEqual(str(api(self.bus).GetServerInformation()[-1]), "1.2")
        body = "<b>visible &amp; text</b><script>secret</script><br>" + "界" * 5000
        notify(self.bus, title="<i>title\u202e</i>", body=body, actions=["open", "<b>Open</b>", "open", "again", "x" * 129, "No"],
               hints={"resident": dbus.Boolean(True), "urgency": dbus.Byte(2), "image-path": "/do-not-open"})
        entry = process.event("notify")
        self.assertEqual(entry["summary"], "title")
        self.assertTrue(entry["body"].startswith("visible & text\n"))
        self.assertNotIn("secret", entry["body"])
        self.assertLessEqual(len(entry["body"].encode("utf-8")), 4096)
        self.assertEqual(entry["urgency"], 2)
        self.assertIsNone(entry["timeout_ms"])
        self.assertEqual(entry["actions"], [{"key": "open", "label": "Open"}])
        self.assertTrue(process.invoke(entry)["ok"])
        self.assertTrue(process.invoke(entry)["ok"])
        process.command({"command": "close", "instance": entry["instance"], "id": entry["id"],
                         "generation": entry["generation"], "request": 9})
        self.assertEqual(process.event("closed")["reason"], 2)
        self.assertTrue(process.event("result", lambda event: event["request"] == 9)["ok"])

    def test_restart_fences_numeric_id_reuse_and_shutdown_releases_name(self):
        first = self.start()
        notify(self.bus)
        stale = first.event("notify")
        first.command({"command": "shutdown"})
        first.event("stopped")
        self.assertEqual(first.process.wait(timeout=2), 0)
        self.assertFalse(self.bus.name_has_owner(NAME))
        second = self.start()
        notify(self.bus)
        current = second.event("notify")
        self.assertEqual(stale["id"], current["id"])
        self.assertEqual(stale["generation"], current["generation"])
        self.assertNotEqual(stale["instance"], current["instance"])
        self.assertFalse(second.invoke(stale)["ok"])
        self.assertTrue(second.invoke(current)["ok"])

    def test_pipe_limits_bound_work_and_release_bus_on_disconnect(self):
        process = self.start()
        process.process.stdin.write(b"not json\n")
        process.process.stdin.flush()
        self.assertEqual(process.event("result")["reason"], "invalid_json")
        for _ in range(32):
            notify(self.bus, actions=())
            process.event("notify")
        with self.assertRaisesRegex(dbus.DBusException, "ExceededLimits"):
            notify(self.bus, actions=())
        notify(self.other, actions=())
        process.event("notify")
        process.process.stdin.write(b"!" * 4097)
        process.process.stdin.flush()
        self.assertEqual(process.process.wait(timeout=2), 1)
        self.assertFalse(self.bus.name_has_owner(NAME))


if __name__ == "__main__":
    if len(sys.argv) < 2 or sys.argv[1] != "--inside-private-bus":
        os.execvp("dbus-run-session", ["dbus-run-session", "--", sys.executable, "-I", "-B", __file__, "--inside-private-bus", *sys.argv[1:]])
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").startswith("unix:path=/tmp/"):
        raise SystemExit("A private temporary D-Bus socket is required")
    DBusGMainLoop(set_as_default=True)
    del sys.argv[1]
    unittest.main(verbosity=2)
