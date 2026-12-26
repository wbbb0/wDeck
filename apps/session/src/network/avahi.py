"""One bounded, user-initiated DNS-SD browse. Never contact an SMB server."""
import ipaddress
import json
import socket

import dbus
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

AVAHI = "org.freedesktop.Avahi"
BROWSER = AVAHI + ".ServiceBrowser"
SERVICE = "_smb._tcp"
IPV4 = 0
LIMIT = 48


def discover():
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    service = dbus.Interface(bus.get_object(AVAHI, "/", introspect=False), AVAHI + ".Server")
    loop = GLib.MainLoop()
    active = {}
    resolved = {}
    browser = None
    failed = False
    requests = 0

    def receive(index, proto, name, kind, domain, flags, path, member):
        nonlocal requests
        if (path != browser or proto != IPV4 or kind != SERVICE or index <= 0
                or domain.rstrip(".") != "local"):
            return
        key = (index, proto, name, kind, domain)
        if member == "ItemRemove":
            active.pop(key, None)
            resolved.pop(key, None)
            return
        if member != "ItemNew" or key in active or requests >= LIMIT:
            return
        requests += 1
        token = active[key] = object()

        def found(iface, protocol, instance, service_type, scope, host, family,
                  address, port, txt, attrs):
            if (active.get(key) is not token or iface != index or family != IPV4
                    or protocol != proto or (instance, service_type, scope) != key[2:]):
                return
            try:
                ip = ipaddress.IPv4Address(str(address))
                device = socket.if_indextoname(iface)
            except (ValueError, OSError):
                return
            if not (ip.is_unspecified or ip.is_multicast or ip.is_loopback or ip.is_reserved):
                resolved[key] = (str(ip), int(port), device)

        service.ResolveService(
            *key, dbus.Int32(IPV4), dbus.UInt32(0), signature="iisssiu",
            reply_handler=found, error_handler=lambda err: None, timeout=2.0)

    def failure(*args, path):
        nonlocal failed
        if path == browser:
            failed = True
            loop.quit()

    # Subscribe before creating the browser so cached replies cannot be missed.
    for event in ("ItemNew", "ItemRemove"):
        bus.add_signal_receiver(receive, event, BROWSER, AVAHI,
                                path_keyword="path", member_keyword="member")
    bus.add_signal_receiver(failure, "Failure", BROWSER, AVAHI, path_keyword="path")
    browser = service.ServiceBrowserNew(-1, IPV4, SERVICE, "local", 0,
                                        signature="iissu", timeout=0.75)
    GLib.timeout_add(4350, loop.quit)
    loop.run()
    # The transient bus connection owns and releases the browser on exit.
    if failed:
        raise SystemExit(1)
    return sorted(set(resolved.values()))


if __name__ == "__main__":
    print(json.dumps(discover(), separators=(",", ":")))
