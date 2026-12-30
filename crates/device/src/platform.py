import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pwd
import re
import select
import stat
import sys
import time
import uuid

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop

DBusGMainLoop(set_as_default=True)
BUS = dbus.SystemBus()
NM = "org.freedesktop.NetworkManager"
NM_ROOT = "/org/freedesktop/NetworkManager"
NM_SETTINGS = NM + ".Settings"
NM_PROFILE = NM_SETTINGS + ".Connection"
NM_SETTINGS_PATH = NM_ROOT + "/Settings"
NM_DEVICE = NM + ".Device"
NM_WIRELESS = NM + ".Device.Wireless"
NM_AP = NM + ".AccessPoint"
NM_ACTIVE = NM + ".Connection.Active"
WIFI_CONNECT_WAIT = 55
WIFI_OPERATION_WAIT = 78
WIFI_PROFILE_PAGE = 32
MAX_PROFILE_PATHS = 8192
NM_NO_OBJECT = {"UnknownObject", "UnknownConnection", "ConnectionNotFound"}
NM_NO_OWNER = {"NameHasNoOwner", "ServiceUnknown", "Disconnected"}
NM_DENIED = {"AccessDenied", "NotAuthorized", "PermissionDenied"}
NM_NO_REPLY = {"NoReply", "TimedOut"}
NM_PROFILE_TYPES = {"802-11-wireless": "wifi", "802-3-ethernet": "wired"}
NM_PERMISSION = "org.freedesktop.NetworkManager."
WIFI_PERSONAL = {"wpa-psk", "sae"}
WIFI_SECURITY = "802-11-wireless-security"
WIFI_SCAN_WAIT = 10
WIFI_SCAN_MAX_AGE_MS = 30_000
OWE_TRANSITION = 0x1000
KEY_MGMT = {"wpa-psk": 0x100, "wpa-eap": 0x200, "sae": 0x400,
            "owe": 0x800 | OWE_TRANSITION, "wpa-eap-suite-b-192": 0x2000}
BLUEZ = "org.bluez"
AGENT = BLUEZ + ".Agent1"
LOGIN = "org.freedesktop.login1"
LOGIN_ROOT = "/org/freedesktop/login1"
PROPERTIES = "org.freedesktop.DBus.Properties"
DBUS_TIMEOUT = 3
ALLY_WRITE_WINDOW_MS = 500
ALLY_MODE = os.getenv("WDECK_DEVICE_ALLY")
SYSFS = Path("/sys")


class DeviceError(Exception):
    pass


def dbus_error_name(error):
    return (error.get_dbus_name() or "").rsplit(".", 1)[-1]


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


def dbus_timeout(end=None):
    if end is None:
        return DBUS_TIMEOUT
    remaining = end - time.monotonic()
    if remaining <= 0:
        fail("timeout")
    return min(DBUS_TIMEOUT, remaining)


def all_properties(service, path, name, *, timeout=DBUS_TIMEOUT):
    return interface(service, path, PROPERTIES).GetAll(name, timeout=timeout)


def prop(service, path, name, key, *, timeout=DBUS_TIMEOUT):
    return interface(service, path, PROPERTIES).Get(name, key, timeout=timeout)


def set_prop(service, path, name, key, value):
    interface(service, path, PROPERTIES).Set(name, key, value, signature="ssv", timeout=DBUS_TIMEOUT)


def session_path(session):
    return interface(LOGIN, LOGIN_ROOT, LOGIN + ".Manager").GetSession(session, timeout=DBUS_TIMEOUT)


def verify_session(session):
    valid = isinstance(session, str) and 0 < len(session) <= 32 and session.isascii() and session.isalnum()
    if not valid:
        fail("inactive")
    if ALLY_MODE is not None:
        return ally_session(session)[1], "seat0"
    path = session_path(session)
    info = all_properties(LOGIN, path, LOGIN + ".Session")
    if (str(info.get("Id", "")) != session or not info.get("Active") or info.get("Remote")
            or info.get("LockedHint") or int(info.get("User", (-1,))[0]) != os.geteuid()
            or str(info.get("Type", "")) not in ("x11", "wayland")
            or not str(info.get("Seat", ("",))[0])):
        fail("inactive")
    return path, str(info.get("Seat", ("",))[0])


def ally_session(session):
    helper_path = os.getenv("WDECK_DEVICE_ALLY_HELPER")
    if (ALLY_MODE != "managed" or not helper_path or not session
            or session != os.getenv("WDECK_SESSION_ID")):
        fail("inactive")
    try:
        owner = BUS.get_name_owner(LOGIN)
        path = interface(owner, LOGIN_ROOT, LOGIN + ".Manager").GetSession(session, timeout=DBUS_TIMEOUT)
        spec = importlib.util.spec_from_file_location("wdeck_ally", helper_path)
        if spec is None or spec.loader is None:
            fail("inactive")
        helper = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = helper
        spec.loader.exec_module(helper)
        helper.check_session(detached=True)
        if BUS.get_name_owner(LOGIN) != owner:
            fail("inactive")
    except (OSError, ImportError, RuntimeError, dbus.DBusException):
        fail("inactive")
    return owner, path


def boottime_ms():
    return time.clock_gettime_ns(time.CLOCK_BOOTTIME) // 1_000_000


def write_deadline():
    return boottime_ms() + ALLY_WRITE_WINDOW_MS if ALLY_MODE is not None else None


def check_write_deadline(deadline):
    if deadline is not None and boottime_ms() >= deadline:
        fail("timeout")


def ally_claim(session):
    deadline = write_deadline()
    if ALLY_MODE is not None:
        verify_session(session)
    return deadline


def radio_target(service, session):
    if ALLY_MODE is None:
        return service, None
    owner = BUS.get_name_owner(service)
    deadline = ally_claim(session)
    verify_radio_owner(service, owner, deadline)
    return owner, deadline


def verify_radio_owner(service, owner, deadline=None, *, end=None):
    if owner != service:
        if end is None:
            current = BUS.get_name_owner(service)
        else:
            current = BUS.call_blocking(dbus.BUS_DAEMON_NAME, dbus.BUS_DAEMON_PATH,
                                        dbus.BUS_DAEMON_IFACE, "GetNameOwner", "s", (service,),
                                        timeout=dbus_timeout(end))
        if current != owner:
            fail("changed")
    check_write_deadline(deadline)


def backlight_identity(path):
    info = path.stat()
    return path, info.st_dev, info.st_ino


def backlight_value(path):
    return path.read_text(encoding="ascii").strip()


def ally_backlight():
    """Find one connected AMD eDP and one native backlight bound to it."""
    if ALLY_MODE != "managed":
        return None
    try:
        devices = (SYSFS / "devices").resolve(strict=True)
        driver = (SYSFS / "bus/pci/drivers/amdgpu").resolve(strict=True)
        panels = []
        internal = {}
        drm = SYSFS / "class/drm"
        for entry in drm.iterdir():
            match = re.fullmatch(r"(card[0-9]+)-(eDP|LVDS)-[0-9]+", entry.name)
            if match is None:
                continue
            card = (drm / match[1]).resolve(strict=True)
            gpu = (card / "device").resolve(strict=True)
            if not gpu.is_relative_to(devices) or backlight_value(gpu / "vendor") != "0x1002":
                continue
            if (gpu / "driver").resolve(strict=True) != driver:
                continue
            panel = entry.resolve(strict=True)
            if panel.parent != card or card.parent != gpu / "drm" or panel.name != entry.name:
                return None
            internal[gpu] = internal.get(gpu, 0) + 1
            if match[2] == "eDP":
                status = backlight_value(panel / "status")
                if status == "connected":
                    panels.append((gpu, panel))
                elif status != "disconnected":
                    return None
        if len(panels) != 1:
            return None
        gpu, panel = panels[0]
        candidates = []
        for entry in (SYSFS / "class/backlight").iterdir():
            node = entry.resolve(strict=True)
            # AMDGPU kernels have registered this device under both the
            # connector and the GPU. Only one eDP is accepted in either case.
            if node.parent not in (panel / "backlight", gpu / "backlight"):
                continue
            if node.name != entry.name or not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}", entry.name):
                return None
            if backlight_value(node / "type") == "raw":
                if node.parent == gpu / "backlight" and internal[gpu] != 1:
                    return None
                candidates.append(node)
        if len(candidates) != 1:
            return None
        node = candidates[0]
        if not (node / "brightness").stat().st_mode & stat.S_IWUSR:
            return None
        maximum, requested, actual = (int(backlight_value(node / attr)) for attr in
                                      ("max_brightness", "brightness", "actual_brightness"))
        if not 0 < maximum <= 0xffffffff or not 0 <= requested <= maximum or not 0 <= actual <= maximum:
            return None
        proof = tuple(backlight_identity(path) for path in (gpu, panel, node))
        return proof, {"max": maximum, "requested": requested, "actual": actual,
                       "percent": max(int(actual != 0), actual * 100 // maximum), "write_blocked": False}
    except (OSError, RuntimeError, ValueError):
        return None


def backlight_proof(identity):
    return ":".join(str(part) for path, device, inode in identity for part in (path.name, device, inode))


def set_ally_backlight(request):
    if ALLY_MODE != "managed":
        fail("inactive")
    expected, percent = request["expected"], request["percent"]
    if (type(expected) is not int or not 0 <= expected <= 0xffffffff
            or type(percent) is not int or not 1 <= percent <= 100):
        fail("invalid")
    before = ally_backlight()
    if before is None:
        fail("unavailable")
    proof, reading = before
    maximum = reading["max"]
    reviewed = request.get("reviewed")
    if (expected != reading["requested"]
            or reviewed is not None and reviewed != [maximum, backlight_proof(proof)]):
        fail("changed")
    deadline = write_deadline()
    owner, path = ally_session(request.get("session"))
    current = ally_backlight()
    if (current is None or current[0] != proof or current[1]["max"] != maximum
            or current[1]["requested"] != expected):
        fail("changed")
    level = (percent * maximum + 99) // 100
    check_write_deadline(deadline)
    interface(owner, path, LOGIN + ".Session").SetBrightness(
        "backlight", proof[-1][0].name, dbus.UInt32(level), timeout=DBUS_TIMEOUT)
    stable = False
    for _ in range(6):
        after = ally_backlight()
        if after is None or after[0] != proof or after[1]["max"] != maximum:
            fail("changed")
        reading = after[1]
        matched = reading["requested"] == level and reading["actual"] == level
        if matched and stable:
            return reading
        stable = matched
        time.sleep(0.035)
    fail("changed")


def clean(text, length=100):
    return "".join(char for char in str(text) if char.isprintable()
                   and not 0x202a <= ord(char) <= 0x202e and not 0x2066 <= ord(char) <= 0x2069)[:length]


def ssid_text(ssid):
    return clean(bytes(ssid).decode("utf-8", "replace"), 64)


def nm(service=NM):
    return interface(service, NM_ROOT, NM)


def bus_call(method, signature="", args=(), *, end=None):
    return BUS.call_blocking(dbus.BUS_DAEMON_NAME, dbus.BUS_DAEMON_PATH,
                             dbus.BUS_DAEMON_IFACE, method, signature, args,
                             timeout=dbus_timeout(end))


def nm_owner(end=None):
    return str(bus_call("GetNameOwner", "s", (NM,), end=end))


def bus_id(end=None):
    return str(bus_call("GetId", end=end))


def valid_uuid(value):
    return isinstance(value, str) and bool(re.fullmatch(
        r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", value))


def managed_wifi(settings):
    return int(settings.get("DeviceType", 0)) == 2 and settings.get("Managed", False)


def wifi_devices(service=NM, *, end=None):
    result = []
    for device in nm(service).GetDevices(timeout=dbus_timeout(end))[:16]:
        settings = all_properties(service, device, NM_DEVICE, timeout=dbus_timeout(end))
        if managed_wifi(settings):
            result.append((device, settings))
    return result[:4]


def profile_kind(props):
    flags = props.get("Flags")
    filename = str(props.get("Filename", ""))
    if flags is None or "Filename" not in props or int(flags) & ~0xf:
        return None
    if int(flags) & 0xe:
        return "temporary"
    if filename.startswith(("/run/", "/var/run/")):
        # A runtime file can shadow a persistent profile.
        return None
    if filename.startswith("/"):
        return "saved"
    return "temporary" if not filename and int(flags) & 1 else None


def signature(value):
    def encode(value):
        if isinstance(value, (bytes, bytearray)):
            return {"bytes": value.hex()}
        raise TypeError("unexpected settings value")

    data = json.dumps(value, default=encode, ensure_ascii=True, sort_keys=True,
                      separators=(",", ":")).encode("ascii")
    if len(data) > 512 * 1024:
        fail("unavailable")
    return hashlib.sha256(data).hexdigest()


def settings_signature(info):
    stable = {name: dict(values) for name, values in info.items()}
    # NM updates these at activation and roam without a user settings edit.
    stable.get("connection", {}).pop("timestamp", None)
    stable.get("802-11-wireless", {}).pop("seen-bssids", None)
    # GetSettings can omit properties whose values equal their NM defaults.
    if stable.get("connection", {}).get("autoconnect", True):
        stable.get("connection", {}).pop("autoconnect", None)
    if not stable.get(WIFI_SECURITY, {}).get("psk-flags", 0):
        stable.get(WIFI_SECURITY, {}).pop("psk-flags", None)
    return signature(stable)


def profile_record(path, service, *, end=None, stable=False):
    if not re.fullmatch(re.escape(NM_SETTINGS_PATH) + r"/[0-9]{1,20}", str(path)):
        fail("changed")
    try:
        props = all_properties(service, path, NM_PROFILE, timeout=dbus_timeout(end))
        info = interface(service, path, NM_PROFILE).GetSettings(timeout=dbus_timeout(end))
        if stable:
            after = all_properties(service, path, NM_PROFILE, timeout=dbus_timeout(end))
            if props != after:
                fail("changed")
    except dbus.DBusException as error:
        if dbus_error_name(error) in NM_NO_OBJECT | NM_DENIED:
            return None
        raise
    connection = info.get("connection", {})
    if not valid_uuid(connection.get("uuid")):
        return None
    digest = settings_signature(info)
    version = int(props.get("VersionId", 0))
    return {"id": str(connection["uuid"]), "name": clean(connection.get("id", "")),
            "path": str(path), "kind": profile_kind(props), "props": props, "info": info,
            "digest": digest, "version": version,
            "binding": signature([digest, version, int(props.get("Flags", 0)),
                                  str(props.get("Filename", ""))])}


def profile_path(uuid_value, service, *, end=None):
    if not valid_uuid(uuid_value):
        fail("invalid")
    try:
        return str(interface(service, NM_SETTINGS_PATH, NM_SETTINGS).GetConnectionByUuid(
            uuid_value, timeout=dbus_timeout(end)))
    except dbus.DBusException as error:
        if dbus_error_name(error) in {"InvalidConnection", "ConnectionNotFound"}:
            return None
        raise


def replaceable_profile(record):
    info = record["info"]
    security = info.get(WIFI_SECURITY, {})
    return (record["kind"] == "saved" and record["version"] > 0
            and security.get("key-mgmt") in WIFI_PERSONAL and int(security.get("psk-flags", 0)) == 0
            and info.get("802-11-wireless", {}).get("mode", "infrastructure") == "infrastructure"
            and not any(key.endswith("-flags") and key != "psk-flags" for key in security)
            and not {"802-1x", "vpn", "pppoe", "gsm", "cdma", "wireguard",
                     "macsec", "adsl", "ovs-interface"}.intersection(info))


def wifi_profile(record, service, bus):
    if record is None or record["kind"] != "saved":
        return None
    info = record["info"]
    connection = info["connection"]
    wifi = info.get("802-11-wireless", {})
    if connection.get("type") != "802-11-wireless" or not wifi.get("ssid"):
        return None
    security = info.get(WIFI_SECURITY, {})
    return {key: record[key] for key in ("id", "name", "path", "binding")} | {
        "owner": service,
        "bus": bus,
        "ssid": ssid_text(wifi["ssid"]),
        "raw_ssid": bytes(wifi["ssid"]),
        "mode": str(wifi.get("mode", "infrastructure")),
        "security": str(security.get("key-mgmt", "open" if not security else "unknown")),
        "bssid": bytes(wifi.get("bssid", [])).hex(),
        "interface": str(connection.get("interface-name", "")),
        "mac": bytes(wifi.get("mac-address", [])).hex(),
        "band": str(wifi.get("band", "")),
        "channel": int(wifi.get("channel", 0)),
        "proto": sorted(map(str, security.get("proto", []))),
        "replace_secret": replaceable_profile(record),
    }


def profile_target(profile):
    return {key: profile[key] for key in ("id", "path", "binding", "owner", "bus")}


def check_profile(target, service, bus, *, end=None):
    if target.get("owner") != service or target.get("bus") != bus:
        fail("changed")
    record = profile_record(target["path"], service, end=end, stable=True)
    profile = wifi_profile(record, service, bus)
    if profile is None or profile_target(profile) != target or (
            profile_path(target["id"], service, end=end) != target["path"]):
        fail("changed")
    return profile, record


def network_identity(record, bus, owner, active=""):
    kind = record["kind"]
    link_type = NM_PROFILE_TYPES.get(record["info"]["connection"].get("type"))
    if not link_type or not (kind == "saved" or (kind == "temporary" and active)):
        return None
    return {"kind": kind, "uuid": record["id"], "name": record["name"], "type": link_type,
            "bus": bus, "owner": owner, "active": str(active),
            "path": record["path"], "binding": record["binding"]}


def active_network(path, active, record, bus, owner):
    if (record is None or active.get("State") != 2 or active.get("Vpn")
            or not active.get("Devices") or record["path"] != active.get("Connection")
            or record["id"] != active.get("Uuid")
            or record["info"]["connection"].get("type") != active.get("Type")):
        return None
    return network_identity(record, bus, owner, path)


def network_read(uuid_value=None, *, local=None):
    end = time.monotonic() + 5
    bus = bus_id(end)
    unknown = {"primary": {"state": "unknown"}, "active": [], "profile": None,
               "bus": bus, "owner": ""}
    try:
        owner = nm_owner(end)
        manager = all_properties(owner, NM_ROOT, NM, timeout=dbus_timeout(end))
        paths = manager.get("ActiveConnections")
        if paths is None or len(paths) > 256:
            return unknown
        active = []
        main = manager.get("PrimaryConnection")
        primary = {"state": "offline" if main == "/" and not manager.get("Startup")
                   and manager.get("ActivatingConnection", "/") == "/" else "unknown"}
        selected = None
        if uuid_value is not None:
            try:
                path = profile_path(uuid_value, owner, end=end)
            except dbus.DBusException as error:
                if dbus_error_name(error) not in NM_DENIED:
                    raise
                path = None
            if path:
                record = profile_record(path, owner, end=end, stable=True)
                if record and record["kind"] == "saved" and record["id"] == uuid_value:
                    selected = network_identity(record, bus, owner)
        for path in paths:
            connection = wifi_active({"ActiveConnection": path}, owner, end=end)
            if (connection.get("State") != 2 or connection.get("Type") not in NM_PROFILE_TYPES
                    or connection.get("Vpn") or not connection.get("Connection")):
                continue
            record = profile_record(connection["Connection"], owner, end=end, stable=True)
            network = active_network(path, connection, record, bus, owner)
            if network is None:
                continue
            # Check the active object after reading its profile. Paths can go away mid-read.
            reread = wifi_active({"ActiveConnection": path}, owner, end=end)
            if network != active_network(path, reread, record, bus, owner):
                continue
            active.append(network)
            if path == main:
                if local is not None:
                    network = network | {"local": local(owner, path, reread, end)}
                primary = {"state": "known", "network": network}
        final_paths = prop(owner, NM_ROOT, NM, "ActiveConnections", timeout=dbus_timeout(end))
        if (len(final_paths) > 256 or set(paths) != set(final_paths)
                or prop(owner, NM_ROOT, NM, "PrimaryConnection", timeout=dbus_timeout(end)) != main
                or bus_id(end) != bus or nm_owner(end) != owner):
            return unknown
        return {"primary": primary, "active": active, "profile": selected, "bus": bus,
                "owner": owner, "active_paths": sorted(map(str, set(paths)))}
    except DeviceError as error:
        if str(error) not in ("timeout", "changed"):
            raise
        return unknown
    except dbus.DBusException as error:
        if dbus_error_name(error) not in NM_NO_OWNER | NM_NO_OBJECT | NM_NO_REPLY | NM_DENIED:
            raise
        return unknown


def network_watch(*, subscribe=None):
    from gi.repository import GLib

    loop = GLib.MainLoop()
    scheduled = 0

    def publish():
        nonlocal scheduled
        scheduled = 0
        try:
            emit({"event": "network_changed"})
        except BrokenPipeError:
            loop.quit()
        return GLib.SOURCE_REMOVE

    def changed(*_args):
        nonlocal scheduled
        if not scheduled:
            scheduled = GLib.timeout_add(40, publish)

    def properties(name, values, invalidated):
        fields = values.keys() | set(invalidated)
        if name == NM and fields & {"PrimaryConnection", "ActiveConnections",
                                    "ActivatingConnection", "Startup"}:
            changed()
        elif name == NM_ACTIVE and fields & {"Connection", "State", "Uuid", "Type", "Vpn", "Devices", "Ip4Config"}:
            changed()
        elif name == NM + ".IP4Config" and fields & {"AddressData", "Gateway"}:
            changed()
        elif name == NM_DEVICE and fields & {"Interface", "IpInterface", "Ip4Config", "ActiveConnection"}:
            changed()
        elif name == NM_PROFILE and fields & {"Flags", "Filename", "Unsaved", "VersionId"}:
            changed()

    def resumed(sleeping):
        if not sleeping:
            changed()

    def stop(_fd, _conditions):
        loop.quit()
        return GLib.SOURCE_REMOVE

    for name in (NM, NM_ACTIVE, NM_PROFILE, NM_DEVICE, NM + ".IP4Config"):
        BUS.add_signal_receiver(properties, signal_name="PropertiesChanged", dbus_interface=PROPERTIES,
                                bus_name=NM, arg0=name)
    for iface, name in ((NM_SETTINGS, "NewConnection"), (NM_SETTINGS, "ConnectionRemoved"),
                        (NM_PROFILE, "Updated"), (NM_PROFILE, "Removed"), (NM_ACTIVE, "StateChanged")):
        BUS.add_signal_receiver(changed, signal_name=name, dbus_interface=iface, bus_name=NM)
    BUS.add_signal_receiver(changed, signal_name="NameOwnerChanged", dbus_interface=dbus.BUS_DAEMON_IFACE,
                            bus_name=dbus.BUS_DAEMON_NAME, path=dbus.BUS_DAEMON_PATH, arg0=NM)
    BUS.add_signal_receiver(resumed, signal_name="PrepareForSleep", dbus_interface=LOGIN + ".Manager",
                            bus_name=LOGIN, path=LOGIN_ROOT)
    # Ordering barrier for the match rules, then publish the initial invalidation.
    bus_id()
    BUS.call_on_disconnection(lambda _bus: loop.quit())
    fd = sys.stdin.fileno()
    if not input_closed(fd):
        try:
            emit({"event": "network_changed"})
        except BrokenPipeError:
            return
        control = subscribe(loop, changed) if subscribe else stop
        GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, control)
        loop.run()


def wifi_security(private, wpa, rsn, mode):
    if mode != 2:
        return "other"
    flags = wpa | rsn
    for method in ("wpa-psk", "sae", "owe"):
        if flags & KEY_MGMT[method]:
            if method == "owe" and not private and flags == OWE_TRANSITION:
                return "open"
            return method
    return "open" if not private and not flags else "other"


def normalize_mac(address):
    return str(address).replace(":", "").lower()


def read_point(device, settings, wireless, path, connection, service=NM, *, end=None, bus=""):
    try:
        props = all_properties(service, path, NM_AP, timeout=dbus_timeout(end))
    except dbus.DBusException as error:
        if dbus_error_name(error) == "UnknownObject":
            return None
        raise
    ssid = bytes(props.get("Ssid", []))
    bssid = str(props.get("HwAddress", ""))
    mac = normalize_mac(bssid)
    if not ssid or len(mac) != 12 or any(c not in "0123456789abcdef" for c in mac):
        return None
    private = int(props.get("Flags", 0)) & 1
    wpa = int(props.get("WpaFlags", 0))
    rsn = int(props.get("RsnFlags", 0))
    mode = int(props.get("Mode", 0))
    connected = (str(path) == str(wireless.get("ActiveAccessPoint", "/"))
                 and int(connection.get("State", 0)) == 2)
    return {
        "id": str(path),
        "name": ssid_text(ssid),
        "bssid": bssid,
        "strength": min(100, int(props.get("Strength", 0))),
        "security": wifi_security(private, wpa, rsn, mode),
        "auth": (mode, private, wpa, rsn),
        "frequency": int(props.get("Frequency", 0)),
        "connected": connected,
        "active_uuid": str(connection.get("Uuid", "")) if connected else "",
        "active": str(settings.get("ActiveConnection", "")) if connected else "",
        "device": str(device),
        "owner": service,
        "bus": bus,
        "interface": str(settings.get("Interface", "")),
        "mac": normalize_mac(wireless.get("PermHwAddress", settings.get("PermHwAddress", ""))),
        "raw_ssid": ssid,
    }


def wifi_points(devices, only_active, service, bus, *, end=None):
    result = []
    for device, settings, connection, wireless in devices:
        active = str(wireless.get("ActiveAccessPoint", "/"))
        live = [active] if active != "/" else []
        points = live if only_active else dict.fromkeys(live + list(
            interface(service, device, NM_WIRELESS).GetAccessPoints(timeout=dbus_timeout(end))[:128]))
        for path in points:
            point = read_point(device, settings, wireless, path, connection, service, end=end, bus=bus)
            if point is not None:
                result.append(point)
    return sorted(result, key=lambda point: (not point["connected"], -point["strength"], point["name"]))


def wifi_active(settings, service=NM, *, end=None):
    active = str(settings.get("ActiveConnection", "/"))
    if active == "/":
        return {}
    try:
        return all_properties(service, active, NM_ACTIVE, timeout=dbus_timeout(end))
    except dbus.DBusException as error:
        if dbus_error_name(error) in ("UnknownObject", "UnknownConnection"):
            return {}
        raise


def wifi_activating(settings, connection):
    # Device Prepare through Secondaries, or a connection activation that has just started.
    return 40 <= int(settings.get("State", 0)) <= 90 or int(connection.get("State", 0)) == 1


def pending_wifi_devices(service, known=(), *, end=None):
    # The manager can expose an activating object before the device selects it.
    active_paths = prop(service, NM_ROOT, NM, "ActiveConnections", timeout=dbus_timeout(end))
    if len(active_paths) > 128:
        fail("unavailable")
    devices = set()
    for path in active_paths:
        if path in known:
            continue
        connection = wifi_active({"ActiveConnection": path}, service, end=end)
        if int(connection.get("State", 0)) == 1:
            devices.update(connection.get("Devices", []))
    return devices


def wifi_device_activating(device, settings, service, *, end=None):
    return (wifi_activating(settings, wifi_active(settings, service, end=end))
            or device in pending_wifi_devices(service, (settings.get("ActiveConnection"),), end=end))


def ensure_wifi_idle(device, owner, *, end=None):
    settings = all_properties(owner, device, NM_DEVICE, timeout=dbus_timeout(end))
    if not managed_wifi(settings):
        fail("changed")
    if wifi_device_activating(device, settings, owner, end=end):
        fail("connect_pending")


def matches_profile(point, profile):
    mode, private, wpa, rsn = point["auth"]
    if (mode != 2 or profile["mode"] != "infrastructure" or profile["raw_ssid"] != point["raw_ssid"]
            or profile["bssid"] and profile["bssid"] != normalize_mac(point["bssid"])
            or profile["interface"] and profile["interface"] != point["interface"]
            or profile["mac"] and profile["mac"] != point["mac"]):
        return False
    freq = point["frequency"]
    if profile["band"] == "bg" and not 2400 <= freq < 2500:
        return False
    if profile["band"] == "a" and not 4900 <= freq < 5900:
        return False
    if profile["channel"]:
        if freq == 2484:
            channel = 14
        elif 2412 <= freq <= 2472:
            channel = (freq - 2407) // 5
        elif 4910 <= freq <= 4980:
            channel = (freq - 4000) // 5
        elif 5000 <= freq < 5900:
            channel = (freq - 5000) // 5
        else:
            return False
        if channel != profile["channel"]:
            return False
    method = profile["security"]
    if method == "open":
        return not private and (wpa | rsn) in (0, OWE_TRANSITION)
    if method in ("none", "ieee8021x"):
        return bool(private) and not (wpa | rsn)
    protocols = profile["proto"]
    wpa = wpa if not protocols or "wpa" in protocols else 0
    rsn = rsn if not protocols or "rsn" in protocols else 0
    # NetworkManager's wpa-psk profiles can also use WPA3-Personal on RSN.
    if method == "wpa-psk" and rsn & KEY_MGMT["sae"]:
        return True
    return bool((wpa | rsn) & KEY_MGMT.get(method, 0))


def network_key(point):
    # Never merge different SSID byte sequences, security modes or wireless adapters.
    mode, private, wpa, rsn = point["auth"]
    return f'{point["device"]}:{point["raw_ssid"].hex()}:{mode}:{private}:{wpa >> 8:x}:{rsn >> 8:x}'


def point_target(point):
    return {"id": point["id"], "bssid": point["bssid"], "network": network_key(point),
            "owner": point["owner"], "bus": point["bus"], "active": point["active"],
            "proof": signature([point["auth"], point["interface"], point["mac"]])}


def network_rows(points, profiles):
    groups = {}
    for point in points:
        key = network_key(point)
        if key in groups:
            groups[key].append(point)
        elif len(groups) < 64:
            groups[key] = [point]
    for group in groups.values():
        # The active point represents the group. Each saved profile has its own target.
        first = group[0]
        matches = []
        for profile in profiles:
            point = next((ap for ap in group if matches_profile(ap, profile)), None)
            if point is not None:
                matches.append({"profile": profile["id"], "target": point_target(point),
                                "active": first["active_uuid"] == profile["id"]})
        yield point_target(first) | {k: first[k] for k in ("name", "strength", "security", "connected")} | {
            "activating": first.get("activating", False),
            "active_uuid": first["active_uuid"],
            "identity": first.get("identity"),
            "profiles_incomplete": first.get("profiles_incomplete", False),
            "profiles": matches}


def wifi_radio(service, *, end=None):
    return (bool(prop(service, NM_ROOT, NM, "WirelessEnabled", timeout=dbus_timeout(end))),
            bool(prop(service, NM_ROOT, NM, "WirelessHardwareEnabled", timeout=dbus_timeout(end))))


def wifi_scan_time(value, now):
    # NetworkManager uses CLOCK_BOOTTIME milliseconds and -1 for never scanned.
    if isinstance(value, int) and not isinstance(value, (bool, dbus.Boolean)) and 0 <= value <= now:
        return value
    return -1


def wifi_scan_due(last_scan, now):
    return last_scan < 0 or now - last_scan >= WIFI_SCAN_MAX_AGE_MS


def wifi_profile_page(owner, bus, devices, quick, cursor, *, end, profile_uuid=None):
    if profile_uuid is not None and (quick or cursor is not None):
        fail("invalid")
    active_paths = [active.get("Connection") for _, _, active, _ in devices if active.get("Connection")]
    active = {path: profile_record(path, owner, end=end) for path in dict.fromkeys(active_paths)}
    if quick:
        return active, None, False, None
    listed = interface(owner, NM_SETTINGS_PATH, NM_SETTINGS).ListConnections(timeout=dbus_timeout(end))
    if len(listed) > MAX_PROFILE_PATHS:
        fail("unavailable")
    preferred = set()
    for _, settings, _, _ in devices:
        preferred.update(settings.get("AvailableConnections", []))
    paths = sorted((path for path in set(listed) if path not in active),
                   key=lambda path: (path not in preferred, path))
    generation = signature([bus, owner, paths])
    offset = 0
    if cursor is not None:
        if not isinstance(cursor, str) or not re.fullmatch(r"[0-9a-f]{64}:[0-9]{1,4}", cursor):
            fail("invalid")
        key, position = cursor.split(":")
        offset = int(position)
        if key != generation or offset >= len(paths):
            fail("changed")
    elif profile_uuid is not None:
        path = profile_path(profile_uuid, owner, end=end)
        if path in paths:
            offset = paths.index(path) // WIFI_PROFILE_PAGE * WIFI_PROFILE_PAGE
    next_offset = min(offset + WIFI_PROFILE_PAGE, len(paths))
    records = active | {path: profile_record(path, owner, end=end) for path in paths[offset:next_offset]}
    cursor = f"{generation}:{next_offset}" if next_offset < len(paths) else None
    current = f"{generation}:{offset}" if offset else None
    return records, cursor, any(path not in records for path in preferred), current


def wifi_snapshot(quick=False, cursor=None, profile_uuid=None):
    end = time.monotonic() + 7
    owner, bus = nm_owner(end), bus_id(end)
    enabled, hardware = wifi_radio(owner, end=end)
    devices = [(device, settings, wifi_active(settings, owner, end=end),
                all_properties(owner, device, NM_WIRELESS, timeout=dbus_timeout(end)))
               for device, settings in wifi_devices(owner, end=end)] if enabled and hardware else []
    points = wifi_points(devices, quick, owner, bus, end=end)
    activating = {device for device, settings, connection, _ in devices
                  if wifi_activating(settings, connection)}
    if devices and not quick:
        activating.update(pending_wifi_devices(owner, {settings.get("ActiveConnection")
                                                       for _, settings, _, _ in devices}, end=end))
    records, next_cursor, incomplete, current_cursor = wifi_profile_page(
        owner, bus, devices, quick, cursor, end=end, profile_uuid=profile_uuid)
    active_by_device = {device: active for device, _, active, _ in devices}
    for point in points:
        point["activating"] = point["device"] in activating
        point["profiles_incomplete"] = incomplete
        if point["connected"]:
            active = active_by_device[point["device"]]
            point["identity"] = active_network(point["active"], active,
                                               records.get(active.get("Connection")), bus, owner)
    connecting = any(device in activating for device, _, _, _ in devices)
    scan_due = False
    if devices and not quick and not connecting:
        now = boottime_ms()
        scan_due = any(wifi_scan_due(wifi_scan_time(wireless.get("LastScan"), now), now)
                       for _, _, _, wireless in devices)
    profiles = [profile for record in records.values()
                if (profile := wifi_profile(record, owner, bus)) is not None]
    active_uuids = {active.get("Uuid") for active in active_by_device.values() if active.get("State") == 2}
    wired = [network_identity(record, bus, owner) for record in records.values()
             if record and record["kind"] == "saved"
             and record["info"]["connection"].get("type") == "802-3-ethernet"]
    if nm_owner(end) != owner or bus_id(end) != bus:
        fail("changed")
    return {
        "enabled": enabled,
        "hardware": hardware,
        "activating": connecting,
        "scan_due": scan_due,
        "points": list(network_rows(points, profiles)),
        "profiles": [profile_target(profile) | {key: profile[key] for key in
                     ("name", "ssid", "replace_secret")} | {"active": profile["id"] in active_uuids}
                     for profile in profiles],
        "wired_profiles": wired,
        "profile_next": next_cursor,
        "profile_current": current_cursor,
    }


def wifi_scan(session=None, automatic=False):
    owner, _ = radio_target(NM, session)
    if owner == NM:
        owner = BUS.get_name_owner(NM)
    if not all(wifi_radio(owner)):
        fail("unavailable")
    waiting = dict.fromkeys((device for device, _ in wifi_devices(owner)), False)
    if not waiting:
        fail("unavailable")

    end = time.monotonic() + WIFI_SCAN_WAIT
    scanning = {}
    while waiting or scanning:
        starting = {}
        for device, was_starting in waiting.items():
            # UNAVAILABLE can be temporary just after enabling the radio.
            unavailable = False
            if automatic:
                settings = all_properties(owner, device, NM + ".Device", timeout=dbus_timeout(end))
                if not managed_wifi(settings):
                    continue
                unavailable = int(settings.get("State", 0)) == 20
                if unavailable and was_starting:
                    starting[device] = True
                    continue
                if wifi_device_activating(device, settings, owner, end=end):
                    continue
                if not all(wifi_radio(owner, end=end)):
                    fail("unavailable")
            deadline = None if unavailable else ally_claim(session)
            previous = prop(owner, device, NM_WIRELESS, "LastScan", timeout=dbus_timeout(end))
            now = boottime_ms()
            previous = wifi_scan_time(previous, now)
            if automatic and not wifi_scan_due(previous, now):
                continue
            if unavailable:
                starting[device] = True
                continue
            verify_radio_owner(NM, owner, deadline, end=end)
            interface(owner, device, NM_WIRELESS).RequestScan(
                dbus.Dictionary({}, signature="sv"), timeout=dbus_timeout(end))
            scanning[device] = previous
        waiting = starting

        for device, previous in list(scanning.items()):
            last_scan = prop(owner, device, NM_WIRELESS, "LastScan", timeout=dbus_timeout(end))
            if wifi_scan_time(last_scan, boottime_ms()) > previous:
                del scanning[device]
        remaining = end - time.monotonic()
        if remaining <= 0:
            fail("timeout")
        if not waiting and not scanning:
            verify_radio_owner(NM, owner, end=end)
            return
        time.sleep(min(0.25, remaining))


def check_point(target, service, bus, *, active_only=False, end=None):
    if target.get("owner") != service or target.get("bus") != bus:
        fail("changed")
    path = target["id"]
    device_path = target["network"].split(":", 1)[0]
    settings = all_properties(service, device_path, NM_DEVICE, timeout=dbus_timeout(end))
    if not managed_wifi(settings):
        fail("changed")
    wireless = all_properties(service, device_path, NM_WIRELESS, timeout=dbus_timeout(end))
    active = str(wireless.get("ActiveAccessPoint", "/"))
    if path != active and (active_only or path not in interface(
            service, device_path, NM_WIRELESS).GetAccessPoints(timeout=dbus_timeout(end))):
        fail("changed")
    point = read_point(device_path, settings, wireless, path, wifi_active(settings, service, end=end),
                       service, end=end, bus=bus)
    if not point or point_target(point) != target or (active_only and not point["connected"]):
        fail("changed")
    if active_only and (
            prop(service, device_path, NM_WIRELESS, "ActiveAccessPoint", timeout=dbus_timeout(end)) != path
            or prop(service, device_path, NM_DEVICE, "ActiveConnection",
                    timeout=dbus_timeout(end)) != settings.get("ActiveConnection")):
        fail("changed")
    return point


def session_permissions():
    return [f"user:{pwd.getpwuid(os.geteuid()).pw_name}:"]


def modification_permission(info):
    if info["connection"].get("permissions", []) == session_permissions():
        return "settings.modify.own"
    return "settings.modify.system"


def nm_write_authorized(owner, bus, session, *permissions, end=None, cancelled=lambda: False):
    if cancelled():
        fail("cancelled")
    permitted = nm(owner).GetPermissions(timeout=dbus_timeout(end))
    if any(permitted.get(NM_PERMISSION + name) != "yes" for name in permissions):
        fail("denied")
    if bus_id(end) != bus:
        fail("changed")
    deadline = write_deadline()
    verify_session(session)
    verify_radio_owner(NM, owner, deadline, end=end)
    if cancelled():
        fail("cancelled")
    dbus_timeout(end)
    check_write_deadline(deadline)
    return deadline


def checked_psk(security, secret):
    if not isinstance(secret, str):
        fail("invalid")
    length = len(secret.encode("utf-8"))
    raw_psk = (security == "wpa-psk" and length == 64
               and all(char in "0123456789abcdefABCDEF" for char in secret))
    if not (raw_psk or 8 <= length <= 63) or any(not char.isprintable() for char in secret):
        fail("invalid")
    return dbus.String(secret)


def trial_settings(point, trial_uuid, secret, old):
    if old is not None:
        wifi = dict(old["info"]["802-11-wireless"])
        fields = dict(old["info"][WIFI_SECURITY])
        security = str(fields["key-mgmt"])
    else:
        wifi = {"ssid": dbus.ByteArray(point["raw_ssid"]), "mode": "infrastructure"}
        security = point["security"]
        fields = {"key-mgmt": security} if security != "open" else {}
    if security not in WIFI_PERSONAL | {"open", "owe"}:
        fail("unsupported")
    connection = {
        "connection": dbus.Dictionary({"type": "802-11-wireless", "uuid": trial_uuid,
                                       "autoconnect": dbus.Boolean(False),
                                       "permissions": dbus.Array(session_permissions(), signature="s")},
                                      signature="sv"),
        "802-11-wireless": dbus.Dictionary(wifi, signature="sv"),
    }
    if old is not None:
        # The trial must also work on networks that do not offer DHCP.
        for family in ("ipv4", "ipv6"):
            if family in old["info"]:
                connection[family] = old["info"][family]
    if security in WIFI_PERSONAL:
        fields["psk"] = checked_psk(security, secret)
        fields["psk-flags"] = dbus.UInt32(2)
    elif secret is not None:
        fail("invalid")
    if fields:
        connection[WIFI_SECURITY] = dbus.Dictionary(fields, signature="sv")
    return connection, security


class WifiJoin:
    def __init__(self, owner, bus, point, session, cancelled, end):
        self.owner, self.bus, self.point, self.session = owner, bus, point, session
        self.device = point["device"]
        self.cancelled, self.end = cancelled, end
        self.wait_end = min(end, time.monotonic() + WIFI_CONNECT_WAIT)
        self.boot_end = boottime_ms() + int((end - time.monotonic()) * 1000)
        self.auth_requested = False
        self.active = ""
        self.path = ""
        self.uuid = ""
        self.trial = None
        self.manager = nm(owner)

    def observe_auth(self, state, _old_state, _reason):
        if state == 60:
            self.auth_requested = True

    def drain_auth(self):
        from gi.repository import GLib

        context = GLib.MainContext.default()
        for _ in range(256):
            if not context.pending():
                return
            context.iteration(False)
        # A busy or broken bus must never count as proof of credential provenance.
        self.auth_requested = True

    def authorize(self, *permissions, allow_cancelled=False):
        if boottime_ms() >= self.boot_end:
            fail("timeout")
        return nm_write_authorized(self.owner, self.bus, self.session, "network-control", *permissions,
                                   end=self.end, cancelled=(lambda: False) if allow_cancelled else self.cancelled)

    def activation(self, *, end=None):
        end = self.end if end is None else end
        if nm_owner(end) != self.owner:
            fail("changed")
        active = wifi_active({"ActiveConnection": self.active}, self.owner, end=end)
        if not active:
            fail("connect_failed")
        if (active.get("Connection") != self.path or active.get("Uuid") != self.uuid
                or list(active.get("Devices", [])) != [self.device] or active.get("Vpn")
                or active.get("Type") != "802-11-wireless"):
            fail("changed")
        state = int(active.get("State", 0))
        if state >= 3:
            fail("connect_failed")
        if state == 2:
            settings = all_properties(self.owner, self.device, NM_DEVICE, timeout=dbus_timeout(end))
            if (not managed_wifi(settings) or settings.get("ActiveConnection") != self.active
                    or settings.get("State") != 100):
                fail("changed")
        return state

    def wait(self, end):
        while True:
            if self.cancelled():
                fail("cancelled")
            if boottime_ms() >= self.boot_end:
                fail("timeout")
            state = self.activation(end=end)
            if state == 2:
                return
            self.drain_auth()
            delay = end - time.monotonic()
            if delay <= 0:
                fail("timeout")
            time.sleep(min(0.2, delay))

    def start_saved(self, record, *, reconnect=False):
        deadline = self.authorize()
        if not reconnect:
            check_point(point_target(self.point), self.owner, self.bus, end=self.end)
            ensure_wifi_idle(self.device, self.owner, end=self.end)
        checked = profile_record(record["path"], self.owner, end=self.end, stable=True)
        if (checked is None or checked["id"] != record["id"] or checked["binding"] != record["binding"]
                or profile_path(record["id"], self.owner, end=self.end) != record["path"]):
            fail("changed")
        self.approve_submission(deadline)
        source = "/" if reconnect else self.point["id"]
        self.path, self.uuid = record["path"], record["id"]
        self.active = str(self.manager.ActivateConnection(
            dbus.ObjectPath(self.path), dbus.ObjectPath(self.device), dbus.ObjectPath(source),
            timeout=dbus_timeout(self.end)))

    def approve_submission(self, deadline):
        verify_radio_owner(NM, self.owner, deadline, end=self.end)
        if self.cancelled():
            fail("cancelled")

    def start_trial(self, settings, trial_uuid):
        self.uuid = trial_uuid
        deadline = self.authorize("settings.modify.own")
        check_point(point_target(self.point), self.owner, self.bus, end=self.end)
        ensure_wifi_idle(self.device, self.owner, end=self.end)
        self.approve_submission(deadline)
        try:
            path, active, _ = self.manager.AddAndActivateConnection2(
                dbus.Dictionary(settings, signature="sa{sv}"), dbus.ObjectPath(self.device),
                dbus.ObjectPath(self.point["id"]), dbus.Dictionary({"persist": "volatile"}, signature="sv"),
                timeout=dbus_timeout(self.end))
        except dbus.DBusException as error:
            if dbus_error_name(error) not in NM_NO_REPLY:
                raise
            recovered = self.find_trial()
            if recovered is None:
                raise
            path, active = recovered
        self.path, self.active = str(path), str(active)
        self.trial = self.read_trial()

    def find_trial(self):
        # A lost activation reply can still leave the original request in flight.
        # Only resume observation when NM exposes precisely that trial.
        try:
            if self.owner != nm_owner(self.end):
                return None
            path = profile_path(self.uuid, self.owner, end=self.end)
            if path is None:
                return None
            paths = prop(self.owner, NM_ROOT, NM, "ActiveConnections", timeout=dbus_timeout(self.end))
            if len(paths) > 128:
                return None
            active_paths = []
            for active_path in paths:
                active = wifi_active({"ActiveConnection": active_path}, self.owner, end=self.end)
                if (active.get("Connection") == path and active.get("Uuid") == self.uuid
                        and active.get("Devices") == [self.device]
                        and active.get("SpecificObject") == self.point["id"]):
                    active_paths.append(active_path)
            if len(active_paths) == 1 and self.owner == nm_owner(self.end):
                return path, active_paths[0]
        except (DeviceError, dbus.DBusException):
            pass
        return None

    def read_trial(self):
        record = profile_record(self.path, self.owner, end=self.end, stable=True)
        if (not record or record["id"] != self.uuid or record["kind"] != "temporary"
                or not int(record["props"]["Flags"]) & 4
                or record["info"]["connection"].get("permissions") != session_permissions()
                or record["info"]["connection"].get("autoconnect")
                or record["info"]["connection"].get("type") != "802-11-wireless"
                or bytes(record["info"].get("802-11-wireless", {}).get("ssid", [])) != self.point["raw_ssid"]
                or profile_path(self.uuid, self.owner, end=self.end) != self.path
                or self.trial is not None and record["binding"] != self.trial["binding"]):
            fail("changed")
        return record

    def withdraw_pending_trial(self):
        if not self.trial:
            return
        try:
            self.read_trial()
            if self.activation() == 1:
                self.authorize(allow_cancelled=True)
                self.manager.DeactivateConnection(dbus.ObjectPath(self.active), timeout=dbus_timeout(self.end))
        except (DeviceError, dbus.DBusException):
            # Volatile profiles also leave when activation fails or the link disconnects.
            return

    def save_target(self, record, security, secret, *, replace_secret):
        info = record["info"]
        settings = {name: dict(values) for name, values in info.items()}
        if not replace_secret:
            settings["connection"]["autoconnect"] = dbus.Boolean(security in WIFI_PERSONAL)
            if security in WIFI_PERSONAL:
                settings[WIFI_SECURITY]["psk-flags"] = dbus.UInt32(0)
        digest = settings_signature(settings)
        if security in WIFI_PERSONAL:
            settings[WIFI_SECURITY]["psk"] = dbus.String(secret)
        args = dbus.Dictionary({}, signature="sv")
        if record["version"]:
            args["version-id"] = dbus.UInt64(record["version"])
        deadline = self.authorize(modification_permission(info))
        if self.activation() != 2:
            fail("changed")
        # The subscription was in place before AddAndActivateConnection2. A
        # transition through NEED_AUTH permits NM agents or WPS to supply secrets.
        self.drain_auth()
        if security in WIFI_PERSONAL and self.auth_requested:
            fail("credential_unverified")
        if self.cancelled():
            fail("cancelled")
        out = interface(self.owner, record["path"], NM_PROFILE)
        try:
            flags = 1 | 0x40 if replace_secret else 1  # TO_DISK, and NO_REAPPLY on the old profile
            check_write_deadline(deadline)
            out.Update2(dbus.Dictionary(settings, signature="sa{sv}"), dbus.UInt32(flags), args,
                        signature="a{sa{sv}}ua{sv}", timeout=dbus_timeout(self.end))
        except dbus.DBusException as error:
            name = dbus_error_name(error)
            if name in NM_DENIED:
                return {"status": "save_failed", "reason": "denied"}
            if name == "VersionIdMismatch":
                return {"status": "save_failed", "reason": "changed"}
            if name not in NM_NO_REPLY | NM_NO_OWNER:
                return {"status": "save_failed", "reason": "failed"}
            acknowledged = False
        else:
            acknowledged = True
        try:
            if self.owner != nm_owner(self.end) or self.bus != bus_id(self.end):
                fail("changed")
            saved = profile_record(record["path"], self.owner, end=self.end, stable=True)
            matched = (saved and saved["id"] == record["id"] and saved["kind"] == "saved"
                       and not int(saved["props"]["Flags"]) & 1 and saved["digest"] == digest
                       and profile_path(record["id"], self.owner, end=self.end) == record["path"])
            if not matched or not acknowledged:
                return {"status": "save_unknown"}
        except (DeviceError, dbus.DBusException):
            return {"status": "save_unknown"}
        if replace_secret:
            try:
                # An intervening edit must not be used as the newly approved credential.
                after = profile_record(saved["path"], self.owner, end=self.end, stable=True)
                if not after or after["binding"] != saved["binding"] or self.activation() != 2:
                    fail("changed")
                self.start_saved(saved, reconnect=True)
                self.wait(self.end)
            except (DeviceError, dbus.DBusException) as error:
                return {"status": "saved_reconnect_failed", "reason": outcome_reason(error)}
        return {"status": "saved"}


def outcome_reason(error):
    if isinstance(error, DeviceError):
        return str(error)
    name = dbus_error_name(error)
    if name in NM_DENIED:
        return "denied"
    if name in NM_NO_REPLY:
        return "timeout"
    if name in NM_NO_OWNER | NM_NO_OBJECT:
        return "changed"
    return "failed"


def wifi_connect(target, secret, stored, session=None, *, save=True, replace_secret=False,
                 cancelled=lambda: False):
    if not isinstance(save, bool) or not isinstance(replace_secret, bool):
        fail("invalid")
    if replace_secret and (not save or stored is None or secret is None):
        fail("invalid")
    end = time.monotonic() + WIFI_OPERATION_WAIT
    owner, bus = nm_owner(end), bus_id(end)
    point = check_point(target, owner, bus, end=end)
    profile, old = check_profile(stored, owner, bus, end=end) if stored is not None else (None, None)
    if profile is not None and not matches_profile(point, profile):
        fail("changed")
    join = WifiJoin(owner, bus, point, session, cancelled, end)
    if old is not None and not replace_secret:
        if secret is not None or point["active_uuid"] == old["id"]:
            fail("changed")
        join.start_saved(old)
        join.wait(join.wait_end)
        return {"status": "connected"}
    if replace_secret and not profile["replace_secret"]:
        fail("unsupported")
    trial_uuid = str(uuid.uuid4())
    settings, security = trial_settings(point, trial_uuid, secret, old)
    # Proof is scoped to the selected device and the current NM unique owner.
    monitor = BUS.add_signal_receiver(join.observe_auth, signal_name="StateChanged",
                                      dbus_interface=NM_DEVICE, bus_name=owner, path=point["device"])
    try:
        bus_id(end)
        try:
            join.start_trial(settings, trial_uuid)
            join.wait(join.wait_end)
        except (DeviceError, dbus.DBusException) as error:
            if join.trial is not None:
                try:
                    if join.activation() == 2:
                        return ({"status": "save_failed", "reason": outcome_reason(error)} if save
                                else {"status": "temporary"})
                except (DeviceError, dbus.DBusException):
                    pass
            join.withdraw_pending_trial()
            raise
        if not save:
            return {"status": "temporary"}
        try:
            record = join.read_trial()
            if security != str(record["info"].get(WIFI_SECURITY, {}).get("key-mgmt", "open")):
                fail("changed")
            if security in WIFI_PERSONAL and record["info"][WIFI_SECURITY].get("psk-flags") != 2:
                fail("credential_unverified")
            if old is not None:
                _, record = check_profile(stored, owner, bus, end=end)
            if join.activation() != 2:
                fail("changed")
            return join.save_target(record, security, secret, replace_secret=replace_secret)
        except (DeviceError, dbus.DBusException) as error:
            return {"status": "save_failed", "reason": outcome_reason(error)}
    finally:
        monitor.remove()


def forget_status(target, owner, bus, *, end=None):
    result = {"status": "unknown", "uuid": target["id"]}
    if target.get("owner") != owner or target.get("bus") != bus:
        return result
    try:
        path = profile_path(target["id"], owner, end=end)
        if nm_owner(end) == owner and bus_id(end) == bus:
            if path is None:
                result["status"] = "deleted"
            elif path == target["path"]:
                record = profile_record(path, owner, end=end, stable=True)
                if record and record["id"] == target["id"] and record["binding"] == target["binding"]:
                    result["status"] = "present"
    except (DeviceError, dbus.DBusException):
        pass
    return result


def wifi_forget(request, session):
    end = time.monotonic() + 12
    owner, bus = nm_owner(end), bus_id(end)
    target = request["profile"]
    point = check_point(request["point"], owner, bus, end=end) if request.get("point") else None
    profile, record = check_profile(target, owner, bus, end=end)
    if point is not None and not matches_profile(point, profile):
        fail("changed")
    if request.get("was_active") is not True:
        # A different adapter may have started using this profile since the prompt.
        paths = prop(owner, NM_ROOT, NM, "ActiveConnections", timeout=dbus_timeout(end))
        if len(paths) > 256:
            fail("unavailable")
        for path in paths:
            active = wifi_active({"ActiveConnection": path}, owner, end=end)
            if active.get("Connection") == profile["path"] or active.get("Uuid") == profile["id"]:
                fail("changed")
    check_profile(target, owner, bus, end=end)
    expiry = nm_write_authorized(owner, bus, session, "network-control", modification_permission(record["info"]),
                                 end=end, cancelled=lambda: input_closed(sys.stdin.fileno()))
    check_write_deadline(expiry)
    try:
        interface(owner, profile["path"], NM_PROFILE).Delete(timeout=dbus_timeout(end))
    except dbus.DBusException as error:
        if dbus_error_name(error) not in NM_NO_REPLY | NM_NO_OWNER | NM_NO_OBJECT:
            raise
    result = forget_status(target, owner, bus, end=end)
    if result["status"] == "present":
        result["status"] = "unknown"
    return result


def bt_objects(service=BLUEZ):
    return interface(service, "/", "org.freedesktop.DBus.ObjectManager").GetManagedObjects(timeout=DBUS_TIMEOUT)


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
        connected = any(bool(props.get("Connected")) for interfaces in objects.values()
                        if (props := interfaces.get(BLUEZ + ".Device1")) is not None)
        return {"adapters": adapters[:8], "devices": [], "connected": connected}
    devices = [{"id": str(path), "adapter": str(props["Adapter"]), "address": str(props.get("Address", "")),
                "name": clean(props.get("Alias", props.get("Address", ""))), "kind": bt_kind(props),
                "paired": bool(props.get("Paired")), "connected": bool(props.get("Connected"))}
               for path, interfaces in objects.items() if (props := interfaces.get(BLUEZ + ".Device1")) is not None]
    devices.sort(key=lambda item: (not item["connected"], not item["paired"], item["kind"] == "other", item["name"]))
    return {"adapters": adapters[:8], "devices": devices[:64]}


def bt_target(path, kind, service=BLUEZ):
    props = bt_objects(service).get(path, {}).get(BLUEZ + "." + kind)
    if props is None:
        fail("changed")
    return props


class Rejected(dbus.DBusException):
    _dbus_error_name = "org.bluez.Error.Rejected"


class PairAgent(dbus.service.Object):
    def __init__(self, path, target, request_id, loop, session, bluez_owner):
        super().__init__(BUS, path)
        self.target = target
        self.request_id = request_id
        self.loop = loop
        self.session = session
        self.bluez_owner = bluez_owner
        self.pending = None
        self.challenge_id = 0
        self.display_code = None
        self.done = None
        self.deadline = time.monotonic() + 55

    def publish(self, event, **data):
        emit({"event": event, "request": self.request_id, "target": self.target} | data)

    def challenge(self, device, sender, kind, code, reply, error):
        if (sender != self.bluez_owner or device != self.target or self.pending is not None
                or self.done is not None or time.monotonic() >= self.deadline):
            error(Rejected())
            return
        self.pending = (kind, reply, error)
        self.challenge_id += 1
        self.publish(kind, code=code, challenge=self.challenge_id)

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
        if (sender != self.bluez_owner or device != self.target or self.done is not None
                or time.monotonic() >= self.deadline):
            raise Rejected()
        code = clean(pin, 16)
        if self.pending is None and code != self.display_code:
            self.display_code = code
            self.publish("display", code=code)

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
        if sender == self.bluez_owner and self.done is None:
            if self.pending is not None or self.display_code is not None:
                self.pending = None
                self.display_code = None
                self.publish("working")

    @dbus.service.method(AGENT, sender_keyword="sender")
    def Release(self, sender=None):
        if sender == self.bluez_owner:
            self.finish("rejected")

    def finish(self, result):
        if self.done is None:
            self.done = result
            self.loop.quit()
        return False

    def receive(self, fd, _condition):
        try:
            if input_closed(fd):
                return self.finish("rejected")
            request = read_request()
            if request.get("request") != self.request_id or request.get("target") != self.target:
                return True
            if self.done is not None:
                return False
            if time.monotonic() >= self.deadline:
                return self.finish("timeout")
            action = request.get("action", "")
            if self.pending is None or request.get("challenge") != self.challenge_id:
                return True
            write_expiry = write_deadline()
            verify_session(self.session)
            check_write_deadline(write_expiry)
            if input_closed(fd):
                return self.finish("rejected")
            if time.monotonic() >= self.deadline:
                return self.finish("timeout")
            kind, reply, error = self.pending
            value = request.get("value", "")
            self.pending = None
            if action == "reject":
                error(Rejected())
                return self.finish("rejected")
            if kind == "confirm" and action == "confirm":
                reply()
            elif (kind == "passkey" and action == "pin" and isinstance(value, str)
                  and value.isascii() and value.isdecimal() and 1 <= len(value) <= 6):
                reply(dbus.UInt32(int(value)))
            elif (kind == "pin" and action == "pin" and isinstance(value, str)
                  and value.isascii() and value.isalnum() and 1 <= len(value) <= 16):
                reply(dbus.String(value))
            else:
                error(Rejected())
                return self.finish("rejected")
        except (DeviceError, dbus.DBusException, ValueError):
            return self.finish("rejected")
        return True


def input_closed(fd):
    poll = select.poll()
    poll.register(fd, select.POLLHUP | select.POLLERR)
    return bool(poll.poll(0))


def bt_pair(path, session, request_id, adapter, address):
    from gi.repository import GLib

    owner = BUS.get_name_owner(BLUEZ)
    initial = bt_target(path, "Device1", owner)
    if initial.get("Paired") or initial.get("Adapter") != adapter or initial.get("Address") != address:
        fail("changed")
    loop = GLib.MainLoop()
    agent_path = "/org/wDeck/PairAgent"
    agent = PairAgent(agent_path, path, request_id, loop, session, owner)
    manager = interface(owner, "/org/bluez", BLUEZ + ".AgentManager1")
    deadline = ally_claim(session)
    if ALLY_MODE is not None:
        verify_radio_owner(BLUEZ, owner, deadline)
    manager.RegisterAgent(dbus.ObjectPath(agent_path), "KeyboardDisplay", timeout=DBUS_TIMEOUT)
    device = interface(owner, path, BLUEZ + ".Device1")
    fd = sys.stdin.fileno()
    started = False

    def start_pairing():
        nonlocal started
        if agent.done is not None or input_closed(fd):
            return agent.finish("rejected")
        if time.monotonic() >= agent.deadline:
            return agent.finish("timeout")
        try:
            deadline = write_deadline()
            verify_session(session)
            current = bt_target(path, "Device1", owner)
            if current.get("Paired") or current.get("Adapter") != adapter or current.get("Address") != address:
                return agent.finish("changed")
            if ALLY_MODE is not None:
                verify_radio_owner(BLUEZ, owner, deadline)
            if input_closed(fd):
                return agent.finish("rejected")
            started = True
            device.Pair(reply_handler=lambda: agent.finish("ok"),
                        error_handler=lambda _error: agent.finish(
                            "timeout" if time.monotonic() >= agent.deadline else "rejected"), timeout=55)
        except DeviceError as error:
            return agent.finish(str(error))
        except dbus.DBusException:
            return agent.finish("changed")
        return False

    try:
        GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, agent.receive)
        GLib.timeout_add(max(1, int((agent.deadline - time.monotonic()) * 1000)),
                         lambda: agent.finish("timeout"))
        GLib.idle_add(start_pairing)
        loop.run()
        agent.publish(agent.done or "rejected")
    finally:
        if started and agent.done != "ok":
            try:
                if agent.pending is not None:
                    _, _, error = agent.pending
                    agent.pending = None
                    error(Rejected())
                device.CancelPairing(timeout=DBUS_TIMEOUT)
            except dbus.DBusException:
                pass
        try:
            manager.UnregisterAgent(dbus.ObjectPath(agent_path), timeout=DBUS_TIMEOUT)
        except dbus.DBusException:
            pass


def dispatch(request):
    command = request.get("op")
    target = request.get("id", "")
    if command == "wifi":
        return wifi_snapshot(request.get("quick", False), request.get("profile_cursor"), request.get("profile_uuid"))
    if command == "network.read":
        return network_read(request.get("uuid"))
    if command == "network.watch":
        network_watch()
        return None
    if command == "wifi.forget_status":
        return forget_status(request["profile"], nm_owner(), bus_id())
    if command == "bluetooth":
        return bt_snapshot(request.get("quick", False))
    if command == "ally.backlight.read":
        backlight = ally_backlight()
        if backlight is None:
            fail("unavailable")
        identity, reading = backlight
        return reading | {"proof": backlight_proof(identity)}
    if command == "ally.backlight.set":
        return set_ally_backlight(request)
    session_id = request.get("session")
    deadline = write_deadline() if command == "session" else None
    session, seat = verify_session(session_id)
    if command == "session":
        check_write_deadline(deadline)
        result = {"seat": seat}
        if deadline is not None:
            result["expires_at_ms"] = deadline
        return result
    if command == "wifi.power":
        owner, deadline = radio_target(NM, session_id)
        check_write_deadline(deadline)
        set_prop(owner, NM_ROOT, NM, "WirelessEnabled", dbus.Boolean(request["value"]))
    elif command == "wifi.scan":
        automatic = request.get("automatic", False)
        if not isinstance(automatic, bool):
            fail("invalid")
        wifi_scan(session_id, automatic)
    elif command == "wifi.connect":
        return wifi_connect(request["point"], request.pop("secret", None), request.get("profile"),
                            session_id, save=request.get("save", True),
                            replace_secret=request.get("replace_secret", False),
                            cancelled=lambda: input_closed(sys.stdin.fileno()))
    elif command == "wifi.forget":
        return wifi_forget(request, session_id)
    elif command == "wifi.disconnect":
        owner, bus = nm_owner(), bus_id()
        point = check_point(request["point"], owner, bus, active_only=True)
        deadline = nm_write_authorized(owner, bus, session_id, "network-control")
        if prop(owner, point["device"], NM_DEVICE, "ActiveConnection") != point["active"]:
            fail("changed")
        check_write_deadline(deadline)
        interface(owner, point["device"], NM_DEVICE).Disconnect(timeout=DBUS_TIMEOUT)
    elif command == "bt.power":
        owner, deadline = radio_target(BLUEZ, session_id)
        bt_target(target, "Adapter1", owner)
        verify_radio_owner(BLUEZ, owner, deadline)
        set_prop(owner, target, BLUEZ + ".Adapter1", "Powered", dbus.Boolean(request["value"]))
    elif command == "bt.scan":
        owner, deadline = radio_target(BLUEZ, session_id)
        bt_target(target, "Adapter1", owner)
        adapter = interface(owner, target, BLUEZ + ".Adapter1")
        verify_radio_owner(BLUEZ, owner, deadline)
        adapter.StartDiscovery(timeout=DBUS_TIMEOUT)
        try:
            time.sleep(4)
        finally:
            adapter.StopDiscovery(timeout=DBUS_TIMEOUT)
    elif command in ("bt.connect", "bt.disconnect", "bt.remove"):
        owner, deadline = radio_target(BLUEZ, session_id)
        props = bt_target(target, "Device1", owner)
        device = interface(owner, target, BLUEZ + ".Device1")
        verify_radio_owner(BLUEZ, owner, deadline)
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
            interface(owner, props["Adapter"], BLUEZ + ".Adapter1").RemoveDevice(
                dbus.ObjectPath(target), timeout=DBUS_TIMEOUT)
    elif command == "bt.pair":
        bt_pair(target, request["session"], request["request"], request["adapter"], request["address"])
        return None
    elif command == "brightness":
        if ALLY_MODE is not None or target not in ("ae94000.dsi.0", "sy7758-backlight"):
            fail("invalid")
        interface(LOGIN, session, LOGIN + ".Session").SetBrightness(
            "backlight", target, dbus.UInt32(request["value"]), timeout=DBUS_TIMEOUT)
    else:
        fail("invalid")
    return {}


def main():
    request = {}
    try:
        request = read_request()
        result = dispatch(request)
        if result is not None:
            emit({"ok": result})
    except DeviceError as error:
        emit({"error": str(error)})
    except dbus.DBusException as error:
        name = dbus_error_name(error)
        if (request.get("op") in ("wifi.connect", "wifi.disconnect", "wifi.forget")
                and name in ("UnknownObject", "UnknownDevice", "UnknownAccessPoint", "UnknownConnection")):
            emit({"error": "changed"})
            return
        emit({"error": "denied" if name in ("AccessDenied", "NotAuthorized", "PermissionDenied")
              else "timeout" if name in ("NoReply", "TimedOut") else "unavailable"
              if name in ("ServiceUnknown", "UnknownMethod", "UnknownInterface") else "failed"})
    except (KeyError, ValueError, TypeError, IndexError):
        emit({"error": "invalid"})


if __name__ == "__main__":
    main()
