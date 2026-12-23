#!/usr/bin/env python3
"""Desktop notification service for a wDeck session and its private JSONL pipes."""
from collections import deque
from dataclasses import dataclass
from html.parser import HTMLParser
import json
import os
import signal
import sys
import unicodedata
import uuid

import dbus
import dbus.service
from dbus.lowlevel import SignalMessage
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib


NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"
BUS_DAEMON = "org.freedesktop.DBus"
BUS_DAEMON_PATH = "/org/freedesktop/DBus"
MAX_NOTIFICATIONS = 128
MAX_PER_SENDER = 32
MAX_ACTIONS = 12
MAX_INBOUND_LINE = 4_096
MAX_PENDING_OUTPUT = 512 * 1024
DEFAULT_TIMEOUT_MS = 5_000
MAX_TIMEOUT_MS = 60_000


class PlainText(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts = []
        self.hidden = []

    def handle_starttag(self, tag, _attributes):
        if tag in {"script", "style"}:
            self.hidden.append(tag)
        elif tag in {"br", "p", "div", "li"} and not self.hidden:
            self.parts.append("\n")

    def handle_endtag(self, tag):
        if self.hidden and tag == self.hidden[-1]:
            self.hidden.pop()
        elif not self.hidden and tag in {"p", "div", "li"}:
            self.parts.append("\n")

    def handle_data(self, data):
        if not self.hidden:
            self.parts.append(data)


def bounded_text(value, limit, *, multiline=False):
    limited = str(value)[:limit].encode("utf-8")[:limit].decode("utf-8", "ignore")
    parser = PlainText()
    try:
        parser.feed(limited)
        parser.close()
    except (AssertionError, ValueError):
        # HTMLParser rejects some malformed declarations. Keep only parsed text.
        pass
    text = "".join(parser.parts)
    text = "".join(character for character in text if character in "\n\t" or
                   unicodedata.category(character) not in {"Cc", "Cf"})
    return text.strip() if multiline else " ".join(text.split())


def read_actions(values):
    actions = {}
    for key, label in zip(values[:MAX_ACTIONS * 2:2], values[1:MAX_ACTIONS * 2:2]):
        if not key or len(key) > 128 or not str(key).isprintable() or len(key.encode("utf-8")) > 128:
            continue
        label = bounded_text(label, 160)
        if label:
            actions.setdefault(str(key), label)
    return actions


@dataclass
class Entry:
    id: int
    generation: int
    sender: str
    actions: dict
    resident: bool
    deadline_us: int | None = None
    timer: int = 0


class Bridge:
    """Keep D-Bus and the pipe reader responsive even if the session stops reading."""

    def __init__(self, loop, on_command):
        self.loop = loop
        self.on_command = on_command
        self.input = sys.stdin.fileno()
        self.output = sys.stdout.fileno()
        os.set_blocking(self.input, False)
        os.set_blocking(self.output, False)
        self.incoming = bytearray()
        self.outgoing = deque()
        self.pending = 0
        self.writer = 0
        self.stopping = False
        self.failed = False
        GLib.io_add_watch(self.input, GLib.PRIORITY_DEFAULT,
                          GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, self.read)

    def send(self, **event):
        if self.failed:
            return
        message = json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
        if self.pending + len(message) > MAX_PENDING_OUTPUT:
            self.abort("session stopped consuming notification events")
            return
        self.pending += len(message)
        self.outgoing.append(memoryview(message))
        if not self.writer:
            self.writer = GLib.io_add_watch(self.output, GLib.PRIORITY_DEFAULT,
                                            GLib.IO_OUT | GLib.IO_HUP | GLib.IO_ERR, self.write)

    def read(self, _source, condition):
        if self.stopping:
            return False
        if condition & GLib.IO_ERR:
            self.abort("notification command pipe failed")
            return False
        try:
            chunk = os.read(self.input, MAX_INBOUND_LINE)
        except BlockingIOError:
            return True
        except OSError:
            self.abort("notification command pipe failed")
            return False
        if not chunk:
            self.finish()
            return False
        self.incoming.extend(chunk)
        while (newline := self.incoming.find(b"\n")) >= 0:
            line = self.incoming[:newline]
            del self.incoming[:newline + 1]
            if len(line) > MAX_INBOUND_LINE:
                self.abort("oversized notification command")
                return False
            try:
                command = json.loads(line)
            except (UnicodeError, ValueError, RecursionError):
                self.send(event="result", request=None, ok=False, reason="invalid_json")
                continue
            if isinstance(command, dict) and command.get("command") == "shutdown":
                self.finish()
                return False
            self.on_command(command)
        if len(self.incoming) > MAX_INBOUND_LINE:
            self.abort("oversized notification command")
            return False
        return True

    def write(self, _source, condition):
        if condition & (GLib.IO_HUP | GLib.IO_ERR):
            self.abort("notification event pipe closed")
            return False
        try:
            while self.outgoing:
                data = self.outgoing[0]
                written = os.write(self.output, data)
                self.pending -= written
                if written == len(data):
                    self.outgoing.popleft()
                else:
                    self.outgoing[0] = data[written:]
                    return True
        except BlockingIOError:
            return True
        except OSError:
            self.abort("notification event pipe closed")
            return False
        self.writer = 0
        if self.stopping:
            self.loop.quit()
        return False

    def finish(self, *, announce=True):
        if self.stopping:
            return False
        self.stopping = True
        if announce:
            self.send(event="stopped")
        if not self.outgoing:
            self.loop.quit()
        else:
            GLib.timeout_add(1_000, self.stop_timeout)
        return False

    def stop_timeout(self):
        self.loop.quit()
        return False

    def abort(self, message):
        self.failed = True
        print(message, file=sys.stderr)
        self.loop.quit()


class ResourceLimit(dbus.DBusException):
    _dbus_error_name = "org.freedesktop.Notifications.Error.ExceededLimits"


class NotificationServer(dbus.service.Object):
    def __init__(self, bus, name, loop, instance):
        super().__init__(name, PATH)
        self.bus = bus
        self.instance = instance
        self.entries = {}
        self.id = 0
        self.generation = 0
        self.bridge = Bridge(loop, self.command)
        self.bus.add_signal_receiver(self.owner_changed, "NameOwnerChanged", BUS_DAEMON,
                                     BUS_DAEMON, BUS_DAEMON_PATH)
        self.bus.call_on_disconnection(lambda *_args: self.bridge.finish())

    @dbus.service.method(NAME, in_signature="", out_signature="as")
    def GetCapabilities(self):
        return ["actions", "body"]

    @dbus.service.method(NAME, in_signature="", out_signature="ssss")
    def GetServerInformation(self):
        return "wDeck Notifications", "wDeck", "0.1", "1.2"

    @dbus.service.method(NAME, in_signature="susssasa{sv}i", out_signature="u", sender_keyword="sender")
    def Notify(self, app, replaces, _icon, summary, body, actions, hints, expire_timeout, sender):
        if self.bridge.stopping or self.bridge.failed:
            raise ResourceLimit("Notification service stopping")
        sender = str(sender)
        old = self.live_entry(int(replaces))
        app_name = bounded_text(app, 128)
        summary = bounded_text(summary, 384)
        body = bounded_text(body, 4096, multiline=True)
        actions = read_actions(actions)
        if old is not None and old.sender == sender:
            identifier = old.id
            if old.timer:
                GLib.source_remove(old.timer)
        else:
            if len(self.entries) >= MAX_NOTIFICATIONS or sum(entry.sender == sender for entry in self.entries.values()) >= MAX_PER_SENDER:
                raise ResourceLimit("Too many active notifications")
            identifier = self.allocate_id()
        timeout = int(expire_timeout)
        timeout = None if timeout == 0 else DEFAULT_TIMEOUT_MS if timeout < 0 else min(timeout, MAX_TIMEOUT_MS)
        urgency = hints.get("urgency")
        urgency = int(urgency) if isinstance(urgency, dbus.Byte) and urgency <= 2 else 1
        resident = hints.get("resident")
        self.generation += 1
        deadline_us = None if timeout is None else GLib.get_monotonic_time() + timeout * 1_000
        entry = Entry(identifier, self.generation, sender, actions,
                      isinstance(resident, dbus.Boolean) and bool(resident), deadline_us)
        self.entries[identifier] = entry
        if timeout is not None:
            entry.timer = GLib.timeout_add(timeout, self.expire, identifier, entry.generation)
        self.bridge.send(event="notify", instance=self.instance, id=identifier, generation=entry.generation,
                         app_name=app_name, summary=summary, body=body, timeout_ms=timeout, urgency=urgency,
                         actions=[{"key": key, "label": label} for key, label in entry.actions.items()])
        return dbus.UInt32(identifier)

    def allocate_id(self):
        for _ in range(MAX_NOTIFICATIONS + 1):
            self.id = self.id % (2**32 - 1) + 1
            if self.id not in self.entries:
                return self.id
        raise ResourceLimit("No available notification IDs")

    @dbus.service.method(NAME, in_signature="u", out_signature="", sender_keyword="sender")
    def CloseNotification(self, identifier, sender):
        entry = self.live_entry(int(identifier))
        if entry is not None and entry.sender == str(sender):
            self.close(entry, 3)

    @dbus.service.signal(NAME, signature="us")
    def ActionInvoked(self, _identifier, _key):
        """Advertised by introspection. Signals are sent directly to their owner."""

    @dbus.service.signal(NAME, signature="uu")
    def NotificationClosed(self, _identifier, _reason):
        """Advertised by introspection. Signals are sent directly to their owner."""

    def unicast(self, entry, member, signature, *args):
        message = SignalMessage(PATH, NAME, member)
        message.set_destination(entry.sender)
        message.append(dbus.UInt32(entry.id), *args, signature=signature)
        self.bus.send_message(message)

    def expire(self, identifier, generation):
        entry = self.entries.get(identifier)
        if entry is not None and entry.generation == generation:
            entry.timer = 0
            self.close(entry, 1)
        return False

    def live_entry(self, identifier):
        entry = self.entries.get(identifier)
        if entry is not None and entry.deadline_us is not None and entry.deadline_us <= GLib.get_monotonic_time():
            self.close(entry, 1)
            return None
        return entry

    def close(self, entry, reason, *, owner_present=True):
        del self.entries[entry.id]
        if entry.timer:
            GLib.source_remove(entry.timer)
        if owner_present:
            self.unicast(entry, "NotificationClosed", "uu", dbus.UInt32(reason))
        self.bridge.send(event="closed", instance=self.instance, id=entry.id,
                         generation=entry.generation, reason=reason)

    def owner_changed(self, name, old, new):
        if name == NAME and old == self.bus.get_unique_name() and old != new:
            self.bridge.finish()
        elif name.startswith(":") and old == name and not new:
            for entry in list(self.entries.values()):
                if entry.sender == name:
                    self.close(entry, 4, owner_present=False)

    def command(self, command):
        if not isinstance(command, dict):
            self.bridge.send(event="result", request=None, ok=False, reason="invalid_command")
            return
        request = command.get("request")
        if type(request) not in {int, str} or len(str(request)) > 64:
            request = None
        identifier = command.get("id")
        generation = command.get("generation")
        entry = self.live_entry(identifier) if type(identifier) is int else None
        if (entry is None or command.get("instance") != self.instance or
                type(generation) is not int or generation != entry.generation):
            self.bridge.send(event="result", request=request, ok=False, reason="stale_notification")
            return
        if command.get("command") == "close":
            self.close(entry, 2)
        elif command.get("command") == "invoke":
            key = command.get("key")
            if type(key) is not str or key not in entry.actions:
                self.bridge.send(event="result", request=request, ok=False, reason="invalid_action")
                return
            if not self.bus.name_has_owner(entry.sender):
                self.close(entry, 4, owner_present=False)
                self.bridge.send(event="result", request=request, ok=False, reason="source_disconnected")
                return
            self.unicast(entry, "ActionInvoked", "us", dbus.String(key))
            if not entry.resident:
                self.close(entry, 2)
        else:
            self.bridge.send(event="result", request=request, ok=False, reason="invalid_command")
            return
        self.bridge.send(event="result", request=request, ok=True)

    def cleanup(self):
        for entry in self.entries.values():
            if entry.timer:
                GLib.source_remove(entry.timer)
            if self.bus.get_is_connected():
                self.unicast(entry, "NotificationClosed", "uu", dbus.UInt32(4))
        self.entries.clear()
        self.remove_from_connection()
        if self.bus.get_is_connected():
            try:
                self.bus.release_name(NAME)
            except dbus.DBusException:
                pass
        self.bus.close()


def main():
    instance = str(uuid.uuid4())
    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        print(json.dumps({"event": "ready", "instance": instance, "owned": False, "reason": "session_bus_missing"}), flush=True)
        return 2
    DBusGMainLoop(set_as_default=True)
    try:
        bus = dbus.SessionBus(private=True)
        bus.set_exit_on_disconnect(False)
        name = dbus.service.BusName(NAME, bus=bus, allow_replacement=False,
                                    replace_existing=False, do_not_queue=True)
    except dbus.exceptions.NameExistsException:
        print(json.dumps({"event": "ready", "instance": instance, "owned": False, "reason": "already_owned"}), flush=True)
        return 3
    except dbus.DBusException:
        print(json.dumps({"event": "ready", "instance": instance, "owned": False, "reason": "session_bus_unavailable"}), flush=True)
        return 2
    loop = GLib.MainLoop()
    service = NotificationServer(bus, name, loop, instance)
    service.bridge.send(event="ready", instance=instance, owned=True)
    for sig in (signal.SIGINT, signal.SIGTERM):
        GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, sig, service.bridge.finish)
    try:
        loop.run()
    finally:
        service.cleanup()
    return int(service.bridge.failed)


if __name__ == "__main__":
    raise SystemExit(main())
