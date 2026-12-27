import importlib.util
import json
import os
from pathlib import Path
import re
import select
import stat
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
NM_AP = NM + ".AccessPoint"
NM_ACTIVE = NM + ".Connection.Active"
WIFI_CONNECT_WAIT = 14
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


def managed_wifi(settings):
    return int(settings.get("DeviceType", 0)) == 2 and settings.get("Managed", False)


def wifi_devices(service=NM):
    result = []
    for device in nm(service).GetDevices(timeout=DBUS_TIMEOUT)[:16]:
        settings = all_properties(service, device, NM + ".Device")
        if managed_wifi(settings):
            result.append((device, settings))
    return result[:4]


def read_saved_wifi(path, service=NM):
    try:
        info = interface(service, path, NM_SETTINGS + ".Connection").GetSettings(timeout=DBUS_TIMEOUT)
    except dbus.DBusException as error:
        if dbus_error_name(error) in ("UnknownObject", "UnknownConnection"):
            return None
        raise
    connection = info.get("connection", {})
    wifi = info.get("802-11-wireless", {})
    if str(connection.get("type", "")) != "802-11-wireless" or not wifi.get("ssid") or not connection.get("uuid"):
        return None
    security = info.get("802-11-wireless-security", {})
    profile = {
        "id": str(connection["uuid"]),
        "name": clean(connection.get("id", "")),
        "ssid": ssid_text(wifi["ssid"]),
        "path": str(path),
        "raw_ssid": bytes(wifi["ssid"]),
        "mode": str(wifi.get("mode", "infrastructure")),
        "security": str(security.get("key-mgmt", "open" if not security else "unknown")),
        "bssid": bytes(wifi.get("bssid", [])).hex(),
        "interface": str(connection.get("interface-name", "")),
        "mac": bytes(wifi.get("mac-address", [])).hex(),
        "band": str(wifi.get("band", "")),
        "channel": int(wifi.get("channel", 0)),
        "proto": sorted(map(str, security.get("proto", []))),
    }
    auth = [str(security.get("auth-alg", "")), int(security.get("pmf", 0)),
            sorted(map(str, security.get("pairwise", []))), sorted(map(str, security.get("group", []))),
            sorted(map(str, info.get("802-1x", {}).get("eap", [])))]
    profile["binding"] = json.dumps([
        profile["raw_ssid"].hex(), *[profile[k] for k in
            ("mode", "security", "bssid", "interface", "mac", "band", "channel", "proto")], auth],
        separators=(",", ":"))
    return profile


def saved_wifi():
    settings = interface(NM, NM_ROOT + "/Settings", NM_SETTINGS)
    return [profile for path in settings.ListConnections(timeout=DBUS_TIMEOUT)[:64]
            if (profile := read_saved_wifi(path)) is not None]


def profile_target(profile):
    return {key: profile[key] for key in ("id", "path", "binding")}


def check_profile(target, service=NM):
    profile = read_saved_wifi(target["path"], service)
    if profile is None or profile_target(profile) != target:
        fail("changed")
    return profile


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


def read_point(device, settings, wireless, path, connection, service=NM):
    try:
        props = all_properties(service, path, NM_AP)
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
        "device": device,
        "interface": str(settings.get("Interface", "")),
        "mac": normalize_mac(wireless.get("PermHwAddress", settings.get("PermHwAddress", ""))),
        "raw_ssid": ssid,
    }


def wifi_points(devices, only_active=False):
    result = []
    for device, settings, connection, wireless in devices:
        active = str(wireless.get("ActiveAccessPoint", "/"))
        live = [active] if active != "/" else []
        points = live if only_active else dict.fromkeys(live + list(
            interface(NM, device, NM_WIRELESS).GetAccessPoints(timeout=DBUS_TIMEOUT)[:128]))
        for path in points:
            point = read_point(device, settings, wireless, path, connection)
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


def ensure_wifi_idle(device, owner):
    settings = all_properties(owner, device, NM + ".Device")
    if not managed_wifi(settings):
        fail("changed")
    if wifi_device_activating(device, settings, owner):
        fail("connect_pending")
    if BUS.get_name_owner(NM) != owner:
        fail("changed")


def wifi_attempt_status(attempt):
    owner, active = attempt["owner"], attempt["active"]
    prefix = NM_ROOT + "/ActiveConnection/"
    path = active.removeprefix(prefix)
    if (not active.startswith(prefix) or not path.isascii() or not path.isdecimal()
            or len(path) > 20 or not owner.startswith(":")):
        fail("invalid")
    try:
        if BUS.get_name_owner(NM) != owner:
            return "failed"
        state = int(prop(owner, active, NM_ACTIVE, "State"))
    except dbus.DBusException as error:
        if dbus_error_name(error) in ("UnknownObject", "UnknownConnection", "NameHasNoOwner", "ServiceUnknown"):
            return "failed"
        raise
    return "connected" if state == 2 else "failed" if state >= 3 else "pending"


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
    return {"id": point["id"], "bssid": point["bssid"], "network": network_key(point)}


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
                                "active": point["active_uuid"] == profile["id"]})
        yield point_target(first) | {k: first[k] for k in ("name", "strength", "security", "connected")} | {
            "activating": first.get("activating", False),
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


def wifi_snapshot(quick=False, attempt=None):
    enabled, hardware = wifi_radio(NM)
    status = wifi_attempt_status(attempt) if attempt is not None else None
    devices = [(device, settings, wifi_active(settings), all_properties(NM, device, NM_WIRELESS))
               for device, settings in wifi_devices()] if enabled and hardware else []
    points = wifi_points(devices, quick)
    activating = {device for device, settings, connection, _ in devices
                  if wifi_activating(settings, connection)}
    if devices and not quick:
        activating.update(pending_wifi_devices(NM, {settings.get("ActiveConnection")
                                                   for _, settings, _, _ in devices}))
    if status == "pending":
        activating.add(attempt["device"])
    for point in points:
        point["activating"] = point["device"] in activating
    connecting = any(device in activating for device, _, _, _ in devices)
    scan_due = False
    if devices and not quick and not connecting:
        now = boottime_ms()
        scan_due = any(wifi_scan_due(wifi_scan_time(wireless.get("LastScan"), now), now)
                       for _, _, _, wireless in devices)
    profiles = [] if quick else saved_wifi()
    return {
        "enabled": enabled,
        "hardware": hardware,
        "activating": connecting,
        "scan_due": scan_due,
        "attempt": status,
        "points": list(network_rows(points, profiles)),
        "profiles": [profile_target(profile) | {key: profile[key] for key in ("name", "ssid")} for profile in profiles],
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


def check_point(target, active_only=False, service=NM):
    path = target["id"]
    device_path = target["network"].split(":", 1)[0]
    for device, settings in wifi_devices(service):
        if device != device_path:
            continue
        wireless = all_properties(service, device, NM_WIRELESS)
        active = str(wireless.get("ActiveAccessPoint", "/"))
        if path != active and (active_only or path not in
                interface(service, device, NM_WIRELESS).GetAccessPoints(timeout=DBUS_TIMEOUT)):
            break
        point = read_point(device, settings, wireless, path, wifi_active(settings, service), service)
        if point and point_target(point) == target and (not active_only or point["connected"]):
            if active_only and service != NM and (
                    prop(service, device, NM_WIRELESS, "ActiveAccessPoint") != path
                    or prop(service, device, NM + ".Device", "ActiveConnection") != settings.get("ActiveConnection")):
                fail("changed")
            return point
        break
    fail("changed")


def wifi_connect(target, secret, profile_target, session=None):
    service, deadline = radio_target(NM, session)
    profile = check_profile(profile_target, service) if profile_target is not None else None
    point = check_point(target, service=service)
    path = dbus.ObjectPath(point["id"])
    owner = BUS.get_name_owner(NM) if service == NM else service
    manager = interface(owner, NM_ROOT, NM)
    if profile is not None:
        if secret or not matches_profile(point, profile) or point["active_uuid"] == profile["id"]:
            fail("changed")
        ensure_wifi_idle(point["device"], owner)
        check_write_deadline(deadline)
        active = manager.ActivateConnection(dbus.ObjectPath(profile["path"]), point["device"],
                                         path, timeout=DBUS_TIMEOUT)
    else:
        if point["connected"]:
            fail("changed")
        security = point["security"]
        if security == "other":
            fail("unsupported")
        wifi = dbus.Dictionary({
            "ssid": dbus.ByteArray(point["raw_ssid"]),
            "mode": dbus.String("infrastructure"),
            "bssid": dbus.ByteArray(bytes.fromhex(normalize_mac(point["bssid"]))),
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
        ensure_wifi_idle(point["device"], owner)
        check_write_deadline(deadline)
        _, active, _ = manager.AddAndActivateConnection2(
            dbus.Dictionary(connection, signature="sa{sv}"), point["device"], path,
            dbus.Dictionary({"persist": "volatile"}, signature="sv"), timeout=DBUS_TIMEOUT)
    attempt = {"owner": str(owner), "active": str(active), "device": str(point["device"])}
    end = time.monotonic() + WIFI_CONNECT_WAIT
    while True:
        status = wifi_attempt_status(attempt)
        if status == "connected":
            return {}
        if status == "failed":
            fail("connect_failed")
        delay = end - time.monotonic()
        if delay <= 0:
            return {"pending": attempt}
        time.sleep(min(0.35, delay))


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
        return wifi_snapshot(request.get("quick", False), request.get("attempt"))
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
        return wifi_connect(request["point"], request.get("secret"), request.get("profile"), session_id)
    elif command == "wifi.forget":
        owner, deadline = radio_target(NM, session_id)
        point = check_point(request["point"], service=owner) if request.get("point") else None
        profile = check_profile(request["profile"], owner)
        if point is not None and not matches_profile(point, profile):
            fail("changed")
        verify_radio_owner(NM, owner, deadline)
        interface(owner, profile["path"], NM_SETTINGS + ".Connection").Delete(timeout=DBUS_TIMEOUT)
    elif command == "wifi.disconnect":
        owner, deadline = radio_target(NM, session_id)
        point = check_point(request["point"], active_only=True, service=owner)
        verify_radio_owner(NM, owner, deadline)
        interface(owner, point["device"], NM + ".Device").Disconnect(timeout=DBUS_TIMEOUT)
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
