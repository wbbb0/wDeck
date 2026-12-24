import json
import os
import sys
import time

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop

DBusGMainLoop(set_as_default=True)
BUS = dbus.SystemBus()
NM = "org.freedesktop.NetworkManager"
NM_ROOT = "/org/freedesktop/NetworkManager"
NM_SETTINGS = NM + ".Settings"
NM_WIRELESS = NM + ".Device.Wireless"
BLUEZ = "org.bluez"
AGENT = BLUEZ + ".Agent1"
LOGIN = "org.freedesktop.login1"
LOGIN_ROOT = "/org/freedesktop/login1"
PROPERTIES = "org.freedesktop.DBus.Properties"
DBUS_TIMEOUT = 3


class DeviceError(Exception):
    pass


def emit(data):
    sys.stdout.write(json.dumps(data, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def fail(code):
    raise DeviceError(code)


def read_request():
    line = sys.stdin.buffer.readline(16385)
    if not line or len(line) > 16384:
        fail("invalid")
    value = json.loads(line)
    if not isinstance(value, dict):
        fail("invalid")
    return value


def interface(service, path, name):
    return dbus.Interface(BUS.get_object(service, path, introspect=False), name)


def all_properties(service, path, name):
    return interface(service, path, PROPERTIES).GetAll(name, timeout=DBUS_TIMEOUT)


def prop(service, path, name, key):
    return interface(service, path, PROPERTIES).Get(name, key, timeout=DBUS_TIMEOUT)


def set_prop(service, path, name, key, value):
    interface(service, path, PROPERTIES).Set(name, key, value, timeout=DBUS_TIMEOUT)


def session_path(session):
    return interface(LOGIN, LOGIN_ROOT, LOGIN + ".Manager").GetSession(session, timeout=DBUS_TIMEOUT)


def verify_session(session):
    valid = isinstance(session, str) and 0 < len(session) <= 32 and session.isascii() and session.isalnum()
    if not valid:
        fail("inactive")
    path = session_path(session)
    info = all_properties(LOGIN, path, LOGIN + ".Session")
    if (str(info.get("Id", "")) != session or not info.get("Active") or info.get("Remote")
            or info.get("LockedHint") or int(info.get("User", (-1,))[0]) != os.geteuid()
            or str(info.get("Type", "")) not in ("x11", "wayland")
            or not str(info.get("Seat", ("",))[0])):
        fail("inactive")
    return path, str(info.get("Seat", ("",))[0])


def clean(text, length=100):
    return "".join(char for char in str(text) if char.isprintable()
                   and not 0x202a <= ord(char) <= 0x202e and not 0x2066 <= ord(char) <= 0x2069)[:length]


def ssid_text(ssid):
    return clean(bytes(ssid).decode("utf-8", "replace"), 64)


def nm():
    return interface(NM, NM_ROOT, NM)


def wifi_devices():
    result = []
    for device in nm().GetDevices(timeout=DBUS_TIMEOUT)[:16]:
        settings = all_properties(NM, device, NM + ".Device")
        if int(settings.get("DeviceType", 0)) == 2 and settings.get("Managed", False):
            result.append((device, settings))
    return result[:4]


def saved_wifi():
    result = []
    settings = interface(NM, NM_ROOT + "/Settings", NM_SETTINGS)
    for path in settings.ListConnections(timeout=DBUS_TIMEOUT)[:64]:
        info = interface(NM, path, NM_SETTINGS + ".Connection").GetSettings(timeout=DBUS_TIMEOUT)
        connection = info.get("connection", {})
        wifi = info.get("802-11-wireless", {})
        if str(connection.get("type", "")) == "802-11-wireless" and wifi.get("ssid"):
            result.append({
                "id": str(connection.get("uuid", "")),
                "name": clean(connection.get("id", "")),
                "ssid": ssid_text(wifi["ssid"]),
                "path": str(path),
                "raw_ssid": bytes(wifi["ssid"]),
                "mode": str(wifi.get("mode", "infrastructure")),
                "security": str(info.get("802-11-wireless-security", {}).get("key-mgmt", "open")),
                "bssid": bytes(wifi.get("bssid", [])).hex(),
            })
    return result


def wifi_security(ap):
    if not int(ap.get("Flags", 0)) & 1:
        if int(ap.get("RsnFlags", 0)) & 0x800:
            return "owe"
        return "open"
    flags = int(ap.get("WpaFlags", 0)) | int(ap.get("RsnFlags", 0))
    if flags & 0x100:
        return "wpa-psk"
    if flags & 0x400:
        return "sae"
    if flags & 0x800 or flags & 0x1000:
        return "owe"
    return "other"


def wifi_points(only_active=False):
    result = []
    for device, _ in wifi_devices():
        wireless = all_properties(NM, device, NM_WIRELESS)
        active = str(wireless.get("ActiveAccessPoint", "/"))
        points = ([active] if active != "/" else []) if only_active else (
            interface(NM, device, NM_WIRELESS).GetAccessPoints(timeout=DBUS_TIMEOUT)[:128])
        for point in points:
            props = all_properties(NM, point, NM + ".AccessPoint")
            ssid = bytes(props.get("Ssid", []))
            if not ssid:
                continue
            result.append({
                "id": str(point),
                "name": ssid_text(ssid),
                "bssid": str(props.get("HwAddress", "")),
                "strength": min(100, int(props.get("Strength", 0))),
                "security": wifi_security(props),
                "sae": bool(int(props.get("RsnFlags", 0)) & 0x400),
                "connected": str(point) == active,
                "device": device,
                "raw_ssid": ssid,
            })
    return sorted(result, key=lambda point: (not point["connected"], -point["strength"], point["name"]))[:64]


def matches_profile(point, profile):
    return (profile["mode"] == "infrastructure" and profile["raw_ssid"] == point["raw_ssid"]
            and (not profile["bssid"] or profile["bssid"] == point["bssid"].replace(":", "").lower())
            and (profile["security"] == point["security"]
                 or point["security"] == "other" and profile["security"] not in ("open", "owe", "sae", "wpa-psk")
                 or point["security"] == "wpa-psk" and point.get("sae") and profile["security"] == "sae"))


def network_key(point):
    # Never merge different SSID byte sequences, security modes or wireless adapters.
    return f'{point["device"]}:{point["raw_ssid"].hex()}:{point["security"]}'


def network_rows(points, profiles):
    # wifi_points orders active access points first, then strongest signal.
    seen = set()
    for point in points:
        key = network_key(point)
        if key in seen:
            continue
        seen.add(key)
        yield {k: point[k] for k in ("id", "name", "bssid", "strength", "security", "connected")} | {
            "network": key, "profiles": [p["id"] for p in profiles if matches_profile(point, p)]}


def wifi_snapshot(quick=False):
    enabled = bool(prop(NM, NM_ROOT, NM, "WirelessEnabled"))
    hardware = bool(prop(NM, NM_ROOT, NM, "WirelessHardwareEnabled"))
    points = wifi_points(quick) if enabled and hardware else []
    profiles = [] if quick else saved_wifi()
    return {
        "enabled": enabled,
        "hardware": hardware,
        "points": list(network_rows(points, profiles)),
        "profiles": [{key: profile[key] for key in ("id", "name", "ssid")} for profile in profiles],
    }


def wifi_scan():
    scanning = []
    for device, _ in wifi_devices():
        previous = prop(NM, device, NM_WIRELESS, "LastScan")
        interface(NM, device, NM_WIRELESS).RequestScan(dbus.Dictionary({}, signature="sv"), timeout=DBUS_TIMEOUT)
        scanning.append((device, previous))
    if not scanning:
        fail("unavailable")
    end = time.monotonic() + 5
    while time.monotonic() < end:
        if all(prop(NM, path, NM_WIRELESS, "LastScan") != previous for path, previous in scanning):
            return
        time.sleep(0.25)


def wifi_connect(target, secret, network, profile_id):
    point = next((point for point in wifi_points() if point["id"] == target), None)
    if point is None or point["connected"] or network_key(point) != network:
        fail("changed")
    if profile_id:
        profile = next((p for p in saved_wifi() if p["id"] == profile_id and matches_profile(point, p)), None)
        if profile is None or secret:
            fail("changed")
        active = nm().ActivateConnection(dbus.ObjectPath(profile["path"]), point["device"],
                                         dbus.ObjectPath(target), timeout=DBUS_TIMEOUT)
    else:
        security = point["security"]
        if security == "other":
            fail("unsupported")
        wifi = dbus.Dictionary({
            "ssid": dbus.ByteArray(point["raw_ssid"]),
            "mode": dbus.String("infrastructure"),
        }, signature="sv")
        connection = {
            "connection": dbus.Dictionary({"type": "802-11-wireless", "autoconnect": dbus.Boolean(False)}, signature="sv"),
            "802-11-wireless": wifi,
        }
        if security != "open":
            fields = {"key-mgmt": dbus.String(security)}
            if security in ("wpa-psk", "sae"):
                if not isinstance(secret, str):
                    fail("invalid")
                length = len(secret.encode("utf-8"))
                raw_psk = security == "wpa-psk" and length == 64 and all(char in "0123456789abcdefABCDEF" for char in secret)
                if not (raw_psk or 8 <= length <= 63) or any(not char.isprintable() for char in secret):
                    fail("invalid")
                fields["psk"] = dbus.String(secret)
                fields["psk-flags"] = dbus.UInt32(2)
            connection["802-11-wireless-security"] = dbus.Dictionary(fields, signature="sv")
        _, active, _ = nm().AddAndActivateConnection2(
            dbus.Dictionary(connection, signature="sa{sv}"), point["device"], dbus.ObjectPath(target),
            dbus.Dictionary({"persist": "volatile"}, signature="sv"), timeout=DBUS_TIMEOUT)
    end = time.monotonic() + 14
    while time.monotonic() < end:
        state = int(prop(NM, active, NM + ".Connection.Active", "State"))
        if state == 2:
            return
        if state >= 3:
            fail("connect_failed")
        time.sleep(0.35)
    fail("connect_pending")


def bt_objects():
    return interface(BLUEZ, "/", "org.freedesktop.DBus.ObjectManager").GetManagedObjects(timeout=DBUS_TIMEOUT)


def bt_kind(props):
    icon = str(props.get("Icon", ""))
    uuids = {str(uuid)[:8].lower() for uuid in props.get("UUIDs", [])}
    cls = int(props.get("Class", 0))
    if icon == "input-gaming" or (cls >> 8 & 31) == 5 and (cls >> 2 & 15) in (1, 2):
        return "controller"
    if icon.startswith("audio-") or uuids.intersection({"00001108", "0000110b", "0000111e", "0000184e"}):
        return "audio"
    return "other"


def bt_snapshot(quick=False):
    objects = bt_objects()
    adapters = [{"id": str(path), "name": clean(props.get("Alias", "")),
                 "powered": bool(props.get("Powered")), "discovering": bool(props.get("Discovering"))}
                for path, interfaces in objects.items() if (props := interfaces.get(BLUEZ + ".Adapter1")) is not None]
    if quick:
        return {"adapters": adapters[:8], "devices": []}
    devices = [{"id": str(path), "adapter": str(props["Adapter"]), "address": str(props.get("Address", "")),
                "name": clean(props.get("Alias", props.get("Address", ""))), "kind": bt_kind(props),
                "paired": bool(props.get("Paired")), "connected": bool(props.get("Connected"))}
               for path, interfaces in objects.items() if (props := interfaces.get(BLUEZ + ".Device1")) is not None]
    devices.sort(key=lambda item: (not item["connected"], not item["paired"], item["kind"] == "other", item["name"]))
    return {"adapters": adapters[:8], "devices": devices[:64]}


def bt_target(path, kind):
    props = bt_objects().get(path, {}).get(BLUEZ + "." + kind)
    if props is None:
        fail("changed")
    return props


class Rejected(dbus.DBusException):
    _dbus_error_name = "org.bluez.Error.Rejected"


class PairAgent(dbus.service.Object):
    def __init__(self, path, target, loop, session, bluez_owner):
        super().__init__(BUS, path)
        self.target = target
        self.loop = loop
        self.session = session
        self.bluez_owner = bluez_owner
        self.pending = None
        self.done = None

    def challenge(self, device, sender, kind, code, reply, error):
        if sender != self.bluez_owner or device != self.target or self.pending is not None:
            error(Rejected())
            return
        self.pending = (kind, reply, error)
        emit({"event": kind, "code": code})

    @dbus.service.method(AGENT, in_signature="ou", sender_keyword="sender", async_callbacks=("reply", "error"))
    def RequestConfirmation(self, device, passkey, reply, error, sender=None):
        self.challenge(device, sender, "confirm", f"{int(passkey):06}", reply, error)

    @dbus.service.method(AGENT, in_signature="o", sender_keyword="sender", async_callbacks=("reply", "error"))
    def RequestAuthorization(self, device, reply, error, sender=None):
        self.challenge(device, sender, "confirm", "", reply, error)

    @dbus.service.method(AGENT, in_signature="o", out_signature="s", sender_keyword="sender",
                         async_callbacks=("reply", "error"))
    def RequestPinCode(self, device, reply, error, sender=None):
        self.challenge(device, sender, "pin", "", reply, error)

    @dbus.service.method(AGENT, in_signature="o", out_signature="u", sender_keyword="sender",
                         async_callbacks=("reply", "error"))
    def RequestPasskey(self, device, reply, error, sender=None):
        self.challenge(device, sender, "passkey", "", reply, error)

    def display(self, device, pin, sender):
        if sender != self.bluez_owner or device != self.target:
            raise Rejected()
        emit({"event": "display", "code": clean(pin, 16)})

    @dbus.service.method(AGENT, in_signature="os", sender_keyword="sender")
    def DisplayPinCode(self, device, pin, sender=None):
        self.display(device, pin, sender)

    @dbus.service.method(AGENT, in_signature="ouq", sender_keyword="sender")
    def DisplayPasskey(self, device, passkey, _entered, sender=None):
        self.display(device, f"{int(passkey):06}", sender)

    @dbus.service.method(AGENT, in_signature="os")
    def AuthorizeService(self, _device, _uuid):
        raise Rejected()

    @dbus.service.method(AGENT, sender_keyword="sender")
    def Cancel(self, sender=None):
        if sender == self.bluez_owner:
            self.finish("rejected")

    @dbus.service.method(AGENT, sender_keyword="sender")
    def Release(self, sender=None):
        if sender == self.bluez_owner:
            self.finish("rejected")

    def finish(self, result):
        if self.done is None:
            self.done = result
            self.loop.quit()
        return False

    def receive(self, _fd, _condition):
        try:
            request = read_request()
            verify_session(self.session)
            action = request.get("action", "")
            if action == "cancel":
                return self.finish("rejected")
            if self.pending is None:
                return True
            kind, reply, error = self.pending
            value = request.get("value", "")
            self.pending = None
            if kind == "confirm" and action == "confirm":
                reply()
            elif kind == "passkey" and action == "pin" and value.isascii() and value.isdecimal() and 1 <= len(value) <= 6:
                reply(dbus.UInt32(int(value)))
            elif kind == "pin" and action == "pin" and value.isascii() and value.isalnum() and 1 <= len(value) <= 16:
                reply(dbus.String(value))
            else:
                error(Rejected())
        except (DeviceError, dbus.DBusException, ValueError):
            return self.finish("rejected")
        return True


def bt_pair(path, session):
    from gi.repository import GLib

    initial = bt_target(path, "Device1")
    if initial.get("Paired"):
        fail("changed")
    loop = GLib.MainLoop()
    agent_path = "/org/wDeck/PairAgent"
    agent = PairAgent(agent_path, path, loop, session, BUS.get_name_owner(BLUEZ))
    manager = interface(BLUEZ, "/org/bluez", BLUEZ + ".AgentManager1")
    manager.RegisterAgent(dbus.ObjectPath(agent_path), "KeyboardDisplay", timeout=DBUS_TIMEOUT)
    device = interface(BLUEZ, path, BLUEZ + ".Device1")
    try:
        GLib.io_add_watch(sys.stdin.fileno(), GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP,
                          agent.receive)
        GLib.timeout_add_seconds(55, lambda: agent.finish("timeout"))
        emit({"event": "working"})
        device.Pair(reply_handler=lambda: agent.finish("ok"),
                    error_handler=lambda _error: agent.finish("rejected"), timeout=55)
        loop.run()
        if agent.done != "ok":
            try:
                device.CancelPairing(timeout=DBUS_TIMEOUT)
            except dbus.DBusException:
                pass
    finally:
        try:
            manager.UnregisterAgent(dbus.ObjectPath(agent_path), timeout=DBUS_TIMEOUT)
        except dbus.DBusException:
            pass
    emit({"event": agent.done or "rejected"})


def dispatch(request):
    command = request.get("op")
    target = request.get("id", "")
    if command == "wifi":
        return wifi_snapshot(request.get("quick", False))
    if command == "bluetooth":
        return bt_snapshot(request.get("quick", False))
    session, seat = verify_session(request.get("session"))
    if command == "session":
        return {"seat": seat}
    if command == "wifi.power":
        set_prop(NM, NM_ROOT, NM, "WirelessEnabled", dbus.Boolean(request["value"]))
    elif command == "wifi.scan":
        wifi_scan()
    elif command == "wifi.connect":
        wifi_connect(target, request.get("secret"), request.get("network"), request.get("profile"))
    elif command == "wifi.forget":
        profile = next((profile for profile in saved_wifi() if profile["id"] == target), None)
        if profile is None:
            fail("changed")
        interface(NM, profile["path"], NM_SETTINGS + ".Connection").Delete(timeout=DBUS_TIMEOUT)
    elif command == "wifi.disconnect":
        point = next((point for point in wifi_points(True) if point["id"] == target and point["connected"]), None)
        if point is None:
            fail("changed")
        interface(NM, point["device"], NM + ".Device").Disconnect(timeout=DBUS_TIMEOUT)
    elif command == "bt.power":
        bt_target(target, "Adapter1")
        set_prop(BLUEZ, target, BLUEZ + ".Adapter1", "Powered", dbus.Boolean(request["value"]))
    elif command == "bt.scan":
        bt_target(target, "Adapter1")
        adapter = interface(BLUEZ, target, BLUEZ + ".Adapter1")
        adapter.StartDiscovery(timeout=DBUS_TIMEOUT)
        try:
            time.sleep(4)
        finally:
            adapter.StopDiscovery(timeout=DBUS_TIMEOUT)
    elif command in ("bt.connect", "bt.disconnect", "bt.remove"):
        props = bt_target(target, "Device1")
        device = interface(BLUEZ, target, BLUEZ + ".Device1")
        if command == "bt.connect":
            if not props.get("Paired") or props.get("Connected"):
                fail("changed")
            device.Connect(timeout=10)
        elif command == "bt.disconnect":
            if not props.get("Connected"):
                fail("changed")
            device.Disconnect(timeout=DBUS_TIMEOUT)
        else:
            if not props.get("Paired"):
                fail("changed")
            interface(BLUEZ, props["Adapter"], BLUEZ + ".Adapter1").RemoveDevice(
                dbus.ObjectPath(target), timeout=DBUS_TIMEOUT)
    elif command == "bt.pair":
        bt_pair(target, request["session"])
        return None
    elif command == "brightness":
        if target not in ("ae94000.dsi.0", "sy7758-backlight"):
            fail("invalid")
        interface(LOGIN, session, LOGIN + ".Session").SetBrightness(
            "backlight", target, dbus.UInt32(request["value"]), timeout=DBUS_TIMEOUT)
    else:
        fail("invalid")
    return {}


def main():
    try:
        result = dispatch(read_request())
        if result is not None:
            emit({"ok": result})
    except DeviceError as error:
        emit({"error": str(error)})
    except dbus.DBusException as error:
        name = (error.get_dbus_name() or "").rsplit(".", 1)[-1]
        emit({"error": "denied" if name in ("AccessDenied", "NotAuthorized", "PermissionDenied")
              else "timeout" if name in ("NoReply", "TimedOut") else "unavailable"
              if name in ("ServiceUnknown", "UnknownMethod", "UnknownInterface") else "failed"})
    except (KeyError, ValueError, TypeError, IndexError):
        emit({"error": "invalid"})


if __name__ == "__main__":
    main()
