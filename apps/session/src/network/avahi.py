"""One bounded, user-initiated DNS-SD browse. Never contact an SMB server."""
import ipaddress
import json
import unicodedata

AVAHI = "org.freedesktop.Avahi"
BROWSER = AVAHI + ".ServiceBrowser"
SERVICE = "_smb._tcp"
DEVICE_INFO = "_device-info._tcp"
IPV4 = 0
LIMIT = 48


def display_text(value):
    # Treat all advertised labels as untrusted, including bidi overrides.
    clean = "".join(c for c in str(value) if not unicodedata.category(c).startswith("C"))
    return " ".join(clean.split())[:64]


def describe(host, instance, txt):
    host = display_text(str(host).rstrip("."))
    if host.lower().endswith(".local"):
        host = host[:-6]
    instance = display_text(instance)
    name = host or instance
    # Restrict the fields we surface. TXT can also contain unrelated metadata.
    fields = {}
    for raw in txt[:24]:
        key, sep, value = bytes(raw).partition(b"=")
        if sep and key.lower() in (b"os", b"system", b"model", b"product"):
            fields[key.lower()] = display_text(value.decode("utf-8", errors="ignore"))
    extra = []
    seen = {name.casefold(), ""}
    for value in (fields.get(b"os") or fields.get(b"system", ""),
                  fields.get(b"model") or fields.get(b"product", ""), instance):
        if value.casefold() not in seen:
            extra.append(value)
            seen.add(value.casefold())
    return name, " · ".join(extra)[:96]


def device_metadata(key, host, address, reply):
    iface, proto, name, kind, scope, target, family, ip, _, txt, _ = reply
    # A display-only supplement. It cannot create endpoints or change routing.
    if ((iface, proto, name, scope) == (key[0], key[1], key[2], key[4])
            and kind == DEVICE_INFO and target == host and family == IPV4 and ip == address):
        return txt
    return []


def discover():
    import dbus
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib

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
            except (ValueError, OSError):
                return
            if not (ip.is_unspecified or ip.is_multicast or ip.is_loopback or ip.is_reserved):
                def record(metadata):
                    resolved[key] = (str(ip), int(port), *describe(host, instance, metadata))

                def supplement(*reply):
                    if active.get(key) is token:
                        extra = device_metadata(key, host, address, reply)
                        if extra:
                            record(list(extra[:12]) + list(txt[:12]))

                record(txt)
                # Some SMB servers publish their model on a sibling service.
                # Reuse the same discovery deadline even if that service is absent.
                service.ResolveService(
                    index, proto, instance, DEVICE_INFO, scope, IPV4, 0, signature="iisssiu",
                    reply_handler=supplement, error_handler=lambda err: None, timeout=2.0)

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
    print(json.dumps(discover(), ensure_ascii=False, separators=(",", ":")))
