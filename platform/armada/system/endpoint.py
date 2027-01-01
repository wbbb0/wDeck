"""System1 wire contract. No caller-supplied identity, commands, or paths."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import os
from pathlib import Path
import pwd
import re
import threading
import time

from gi.repository import Gio, GLib

from components import ACCEPTED, CANCELLED, DENIED, DESKTOP, Peer
from material import check

NAME = "org.wdeck.System1"
OBJECT = "/org/wdeck/System1"
ACTION = "org.wdeck.system.apply"
DBUS = "org.freedesktop.DBus"
LOGIN = "org.freedesktop.login1"
POLKIT = "org.freedesktop.PolicyKit1"
ROUTE = (POLKIT, "/org/freedesktop/PolicyKit1/Authority", POLKIT + ".Authority")
QUERY_MS = 1500
METHODS = {
    "Reserve": (["s", "as", "ah"], ["ay", "ay"]),
    "Inventory": ([], ["ay"]),
    **{method: (["ay", "ay"], ["ay", "ay", "y"]) for method in ("Apply", "Status", "Cancel")},
    **{method: (["u", "t"], ["y"]) for method in ("Acquire", "Release")},
}


def interface():
    xml = f'<node><interface name="{NAME}">'
    for method, (arguments, results) in METHODS.items():
        xml += f'<method name="{method}">'
        for direction, types in (("in", arguments), ("out", results)):
            xml += "".join(f'<arg direction="{direction}" type="{kind}"/>' for kind in types)
        xml += "</method>"
    return Gio.DBusNodeInfo.new_for_xml(xml + "</interface></node>")


class Challenge:
    def __init__(self, bus, sender, operation, target):
        self.bus = bus
        self.sender = sender
        self.operation = operation
        self.target = target
        self.cancelled = Gio.Cancellable.new()

    def cancel(self):
        self.cancelled.cancel()
        self.bus.call(*ROUTE, "CancelCheckAuthorization", GLib.Variant("(s)", (self.operation,)),
                      None, Gio.DBusCallFlags.NO_AUTO_START, QUERY_MS, None, None, None)

    def check(self):
        subject = ("system-bus-name", {"name": GLib.Variant("s", self.sender)})
        details = {"wdeck.operation": self.operation, "wdeck.target": self.target}
        args = GLib.Variant("((sa{sv})sa{ss}us)", (subject, ACTION, details, 1, self.operation))
        try:
            reply = self.bus.call_sync(*ROUTE, "CheckAuthorization", args,
                                       GLib.VariantType.new("((bba{ss}))"), Gio.DBusCallFlags.NONE,
                                       180000, self.cancelled)
            (allowed, challenge, result), = reply.unpack()
        except GLib.Error:
            self.cancel()
            return CANCELLED
        if "polkit.dismissed" in result:
            return CANCELLED
        if allowed and not challenge and "polkit.temporary_authorization_id" not in result:
            return ACCEPTED
        return DESKTOP if challenge else DENIED


class Authority:
    def __init__(self, bus):
        self.bus = bus

    def challenge(self, sender, operation, target):
        return Challenge(self.bus, sender, operation, target)

    def _call(self, destination, path, interface, method, arguments, result):
        return self.bus.call_sync(destination, path, interface, method, arguments,
                                  GLib.VariantType.new(result), Gio.DBusCallFlags.NO_AUTO_START,
                                  QUERY_MS, None).unpack()[0]

    def _credentials(self, sender):
        credentials = self._call(DBUS, "/org/freedesktop/DBus", DBUS, "GetConnectionCredentials",
                                 GLib.Variant("(s)", (sender,)), "(a{sv})")
        uid, pid = credentials["UnixUserID"], credentials["ProcessID"]
        check(uid != 0 and pid > 1 and uid == pwd.getpwnam("armada").pw_uid)
        process = Path("/proc") / str(pid)
        check(process.stat().st_uid == uid)
        fields = (process / "stat").read_bytes().rsplit(b") ", 1)[1].split()
        check(fields[0] not in (b"X", b"Z") and int(fields[19]) > 0)
        return uid, pid, int(fields[19])

    def _login(self, uid, pid):
        seat = self._call(LOGIN, "/org/freedesktop/login1/seat/seat0", DBUS + ".Properties",
                          "Get", GLib.Variant("(ss)", (LOGIN + ".Seat", "ActiveSession")), "(v)")
        session, path = seat
        check(session and path != "/")
        fields = self._call(LOGIN, path, DBUS + ".Properties", "GetAll",
                            GLib.Variant("(s)", (LOGIN + ".Session",)), "(a{sv})")
        check(fields["User"][0] == uid and fields["Seat"][0] == "seat0"
              and fields["Active"] and not fields["Remote"] and not fields["LockedHint"])
        cgroup = Path(f"/proc/{pid}/cgroup").read_text().strip()
        # Gamescope and the core live under the user manager outside session-N.scope.
        # Only the known service or its per-core scope can use this fallback.
        prefix = f"0::/user.slice/user-{uid}.slice/user@{uid}.service/"
        if fields["Desktop"] == "gamescope" and cgroup.startswith(prefix):
            check(re.fullmatch(r"(?:[^/\n]+\.slice/)*(?:gamescope-session-plus@steam\.service"
                               r"|wdeck-core-[1-9][0-9]*\.scope)", cgroup[len(prefix):]))
        else:
            own = self._call(LOGIN, "/org/freedesktop/login1", LOGIN + ".Manager", "GetSessionByPID",
                             GLib.Variant("(u)", (pid,)), "(o)")
            check(own == path)
        return session

    def peer(self, sender, release=False):
        check(Gio.dbus_is_unique_name(sender))
        uid, pid, birth = self._credentials(sender)
        login = "" if release else self._login(uid, pid)
        check((uid, pid, birth) == self._credentials(sender))
        return Peer(sender, uid, pid, birth, login)


class Endpoint:
    def __init__(self, service):
        self.service = service
        self.pool = ThreadPoolExecutor(max_workers=4)
        self.slots = threading.BoundedSemaphore(4)
        self.active = 0
        self.idle = time.monotonic()

    def dispatch(self, sender, method, args, message):
        service = self.service
        peer = service.authority.peer(sender, release=method == "Release")
        if method == "Inventory":
            return (service.api["encode"](service.inventory()),)
        if method == "Reserve":
            action, groups, indices = args
            files = message.get_unix_fd_list()
            check(indices in ([], [0, 1, 2]) and len(indices) == (files.get_length() if files else 0))
            with ExitStack() as stack:
                fds = []
                for index in indices:
                    fd = files.get(index)
                    stack.callback(os.close, fd)
                    fds.append(fd)
                binding = service.reserve(peer, action, groups, fds)
            return tuple(bytes.fromhex(value) for value in binding)
        if method in ("Acquire", "Release"):
            return (service.lease(peer, method.lower(), *args),)
        operation, target = map(bytes, args)
        check(len(operation) == 16 and len(target) == 32)
        handler = {"Apply": service.apply, "Status": service.status, "Cancel": service.cancel}[method]
        return operation, target, handler(peer, operation.hex(), target.hex())

    def call(self, bus, sender, path, interface, method, args, invocation):
        if args.get_size() > 1024 or not self.slots.acquire(False):
            invocation.return_dbus_error(NAME + ".Busy", "busy")
            return
        self.active += 1
        message = invocation.get_message()

        def run():
            try:
                result = self.dispatch(sender, method, args.unpack(), message)
                signature = "(" + "".join(METHODS[method][1]) + ")"
                invocation.return_value(GLib.Variant(signature, result))
            except (Exception, SystemExit):
                invocation.return_dbus_error(NAME + ".Rejected", "unavailable")
            finally:
                GLib.idle_add(self.done)

        self.pool.submit(run)

    def done(self):
        self.active -= 1
        self.slots.release()
        self.idle = time.monotonic()
        return False

    def serve(self, bus):
        loop = GLib.MainLoop()
        node = interface()
        registration = bus.register_object(OBJECT, node.interfaces[0], self.call, None, None)
        check(registration != 0)

        def lost(_bus, _sender, _path, _interface, _signal, args):
            name, old, new = args.unpack()
            if name == old and not new:
                self.service.expire(name)

        def sleep(_bus, _sender, _path, _interface, _signal, args):
            if args.unpack()[0] and (slot := self.service.reservation):
                self.service.expire(slot.owner.sender)

        def tick():
            self.service.expire()
            if not self.active and not self.service.reservation and time.monotonic() - self.idle >= 30:
                loop.quit()
                return False
            return True

        bus.signal_subscribe(DBUS, DBUS, "NameOwnerChanged", "/org/freedesktop/DBus", None,
                             Gio.DBusSignalFlags.NONE, lost)
        bus.signal_subscribe(LOGIN, LOGIN + ".Manager", "PrepareForSleep", "/org/freedesktop/login1",
                             None, Gio.DBusSignalFlags.NONE, sleep)
        result = bus.call_sync(DBUS, "/org/freedesktop/DBus", DBUS, "RequestName",
                               GLib.Variant("(su)", (NAME, 4)), GLib.VariantType.new("(u)"),
                               Gio.DBusCallFlags.NONE, QUERY_MS, None)
        check(result.unpack() == (1,))
        GLib.timeout_add_seconds(1, tick)
        loop.run()
        self.pool.shutdown(wait=True)
