"""Physical identity and controller lease for the supported ROG Ally boards."""
import hashlib
import json
import os
import pwd
import re
import select
import selectors
import signal
import stat
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import NamedTuple

TABLE = Path(__file__).with_name("ally.json")
PLATFORM = "gamescope-x86_64"


class Model(NamedTuple):
    board: str
    name: str
    composite: str
    capability_map: str
    usb_vendor: int
    usb_product: int
    hidraw_interfaces: tuple
    legacy_xpad: bool


def read_text(path, limit=128):
    with path.open("rb") as source:
        data = source.read(limit + 1)
    if len(data) > limit:
        raise RuntimeError("device metadata is too long")
    return data.decode("ascii").rstrip("\r\n")


def table():
    try:
        mapping = json.loads(read_text(TABLE, 8192))
    except (OSError, ValueError):
        raise RuntimeError("Ally device table is unavailable") from None
    if mapping.get("version") != 1:
        raise RuntimeError("Ally device table version is unsupported")
    return mapping


def detect(root=Path("/sys/class/dmi/id")):
    description = table()
    try:
        vendor = read_text(root / "sys_vendor")
        board = read_text(root / "board_name")
    except (OSError, ValueError):
        raise RuntimeError("Ally DMI board and manufacturer are unavailable") from None
    if vendor == description["system_vendor"]:
        for item in description["models"]:
            if item["board"] == board:
                return Model(**{**item, "hidraw_interfaces": tuple(item["hidraw_interfaces"])})
    raise RuntimeError("unrecognized Ally DMI board or manufacturer")



BUS = "org.shadowblip.InputPlumber"
PREFIX = "/org/shadowblip/InputPlumber"
COMPOSITE = "org.shadowblip.Input.CompositeDevice"
TARGET = "org.shadowblip.Input.Target"
PROPS = "org.freedesktop.DBus.Properties"
DAEMON = "org.freedesktop.DBus"
DAEMON_PATH = "/org/freedesktop/DBus"
LOGIN = "org.freedesktop.login1"
LOGIN_PATH = "/org/freedesktop/login1"
MANAGER = LOGIN + ".Manager"
SESSION = LOGIN + ".Session"
SEAT = LOGIN + ".Seat"
DEFAULT = Path("/usr/share/inputplumber/profiles/default.yaml")
BOOT_ID = Path("/proc/sys/kernel/random/boot_id")
REQUIRED = ("Guide", "QuickAccess", "LeftPaddle1", "RightPaddle1")
BUTTON_KEYS = ("home", "quick_access", "back_left", "back_right")
TARGETS = ("keyboard", "mouse", "xb360")
PROFILE = "wDeck Ally Controller"
PREPARED_TARGETS = "controller-prepared-targets"
COMPOSITE_PATH = re.compile(re.escape(PREFIX) + r"/CompositeDevice[0-9]{1,5}")
TARGET_PATH = re.compile(re.escape(PREFIX) + r"/devices/target/[a-z]+[0-9]{1,5}")
OWNER = re.compile(r":[0-9]{1,10}\.[0-9]{1,10}")
HEX = re.compile(r"[0-9a-f]{64}")
EVENT = re.compile(r"/dev/input/(event[0-9]{1,6})")
HIDRAW = re.compile(r"/dev/(hidraw[0-9]{1,6})")
IIO = re.compile(r"/dev/(iio:device[0-9]{1,6})")
USB = re.compile(r"[0-9]+-[0-9]+(?:\.[0-9]+)*")
USB_INTERFACE = re.compile(r"[0-9]+-[0-9]+(?:\.[0-9]+)*:[0-9]+\.[0-9]+")


class Changed(RuntimeError):
    """The lease can no longer authorize the available object."""


class Unavailable(RuntimeError):
    """The original authority may reappear without intervention."""


class SeatInactive(Unavailable):
    """The local login is known to be locked, inactive, or suspending."""


class SourceProof(NamedTuple):
    fingerprint: str
    events: tuple
    parts: tuple = ()


def digest(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def read_int(path, base=16):
    return int(read_text(path, 12), base)


def under_devices(link, sys):
    node = link.resolve(strict=True)
    devices = sys / "devices"
    if not node.is_relative_to(devices) or node.is_relative_to(devices / "virtual"):
        raise Changed("Ally composite contains a nonphysical source")
    return node


def usb_binding(node, sys):
    for interface in node.parents:
        if interface == sys:
            break
        usb = interface.parent
        if USB_INTERFACE.fullmatch(interface.name) and USB.fullmatch(usb.name):
            bus_link = sys / "bus/usb/devices" / usb.name
            if bus_link.resolve(strict=True) != usb:
                raise Changed("Ally USB topology could not be verified")
            interface_link = sys / "bus/usb/devices" / interface.name
            if interface_link.resolve(strict=True) != interface:
                raise Changed("Ally USB interface could not be verified")
            vid = read_int(usb / "idVendor")
            pid = read_int(usb / "idProduct")
            number = read_int(interface / "bInterfaceNumber")
            return usb, interface, vid, pid, number
    raise Changed("Ally source has no verified USB interface")


def internal(usb):
    # USB core derives this from the hub descriptor plus platform port data.
    for device in (usb, *usb.parents):
        if not USB.fullmatch(device.name):
            break
        if read_text(device / "removable", 16) != "fixed":
            return False
    return True


def evdev_node(event, sys):
    node = under_devices(sys / "class/input" / event, sys)
    if (node.name != event or not re.fullmatch(r"input[0-9]+", node.parent.name)
            or node.parent.parent.name != "input"):
        raise Changed("Ally evdev ancestry could not be verified")
    return node


def xpad_event(event, sys):
    node = evdev_node(event, sys)
    input_node = node.parent
    if (read_text(input_node / "name") != "Microsoft X-Box 360 pad"
            or tuple(read_int(input_node / "id" / attr) for attr in ("bustype", "vendor", "product"))
            != (3, 0x045e, 0x028e)):
        raise Changed("Ally XInput device identity does not match")
    usb, interface, vid, pid, number = usb_binding(node, sys)
    if ((vid, pid) != (0x045e, 0x028e)
            or (interface / "driver").resolve(strict=True) != sys / "bus/usb/drivers/xpad"):
        raise Changed("Ally XInput driver or USB identity does not match")
    if not internal(usb):
        raise Changed("Ally internal XInput port is unverified; disconnect external controllers")
    return node, usb, number


def unique_xpad(expected, sys):
    matches = []
    for index, link in enumerate((sys / "class/input").glob("event*")):
        if index >= 256:
            raise Changed("too many input devices to verify the Ally controller")
        if not re.fullmatch(r"event[0-9]{1,6}", link.name):
            continue
        try:
            node = under_devices(link, sys)
            identity = node.parent / "id"
            if tuple(read_int(identity / attr) for attr in ("bustype", "vendor", "product")) != (3, 0x045e, 0x028e):
                continue
            # Multiple matching physical gamepads are ambiguous, even if one
            # connection looks hardwired.
            matches.append(node)
        except (OSError, ValueError, Changed):
            continue
    if matches != [expected]:
        raise Changed("Ally XInput source is ambiguous; disconnect matching external controllers")


def aux_source(path, sys, auxiliary):
    if path in ("", "/sys/class/leds/" + auxiliary["led"]):
        led = under_devices(sys / "class/leds" / auxiliary["led"], sys)
        if led.name != auxiliary["led"] or (led / "subsystem").resolve(strict=True) != sys / "class/leds":
            raise Changed("Ally LED source could not be confirmed")
        drivers = {"asus", "asus-ally", "hid-asus-ally", "asus_ally"}
        driver = next((name for parent in led.parents
                       if (name := (parent / "driver").resolve().name) in drivers), None)
        if driver is None:
            raise Changed("Ally LED has an unexpected parent driver")
        usb, _, vid, pid, interface = usb_binding(led, sys)
        return "led", (usb.relative_to(sys).as_posix(), vid, pid, interface, led.name, driver)
    iio = IIO.fullmatch(path)
    if iio:
        node = under_devices(sys / "bus/iio/devices" / iio[1], sys)
        if (not re.fullmatch(r"iio:device[0-9]+", node.name)
                or read_text(node / "name") != auxiliary["imu"]
                or any(p.name.startswith("usb") for p in node.parents)
                or (node.parent / "driver").resolve(strict=True).name not in {"bmi323", "bmi323_i2c"}):
            raise Changed("Ally motion source could not be confirmed")
        return "imu", node.parent.relative_to(sys).as_posix()
    raise Changed("Ally composite contains an unsupported source")


def source_proof(model, paths, sys=Path("/sys")):
    paths = tuple(map(str, paths))
    if len(paths) > 12 or len(paths) != len(set(paths)):
        raise Changed("Ally composite source list is ambiguous")
    auxiliary = table()["auxiliary"]
    usb = None
    raw, events, aux = set(), {}, {}
    xpad = None
    try:
        for path in paths:
            event, hidraw = EVENT.fullmatch(path), HIDRAW.fullmatch(path)
            if not (event or hidraw):
                kind, identity = aux_source(path, sys, auxiliary)
                if kind in aux:
                    raise Changed("Ally auxiliary source is ambiguous")
                aux[kind] = identity
                continue
            node = (evdev_node(event[1], sys) if event else
                    under_devices(sys / "class/hidraw" / hidraw[1] / "device", sys))
            parent, interface, vid, pid, number = usb_binding(node, sys)
            if model.legacy_xpad and event and (vid, pid) == (0x045e, 0x028e):
                if xpad is not None:
                    raise Changed("Ally composite contains multiple XInput sources")
                _, external, interface_number = xpad_event(event[1], sys)
                unique_xpad(node, sys)
                xpad = (external.relative_to(sys).as_posix(), interface_number)
                events[path] = (node, ("xpad", interface_number))
                continue
            if (vid, pid) != (model.usb_vendor, model.usb_product):
                raise Changed("Ally composite contains a foreign USB source")
            if (usb is not None and usb != parent) or not internal(parent):
                raise Changed("Ally inputs do not share a verified internal USB device")
            usb = parent
            hid_id = f"0003:{vid:04X}:{pid:04X}"
            if not any(re.fullmatch(re.escape(hid_id) + r"\.[0-9A-F]+", part) for part in
                       node.relative_to(interface).parts):
                raise Changed("Ally HID identifier does not match its USB interface")
            if hidraw:
                if number not in model.hidraw_interfaces or number in raw:
                    raise Changed("Ally HID interfaces are unexpected or duplicated")
                raw.add(number)
            else:
                input_node = node.parent
                identity = tuple(read_int(input_node / "id" / attr)
                                 for attr in ("bustype", "vendor", "product"))
                if identity != (3, vid, pid):
                    raise Changed("Ally evdev identity does not match its USB interface")
                phys = read_text(input_node / "phys", 200)
                if not re.fullmatch(r"usb-[A-Za-z0-9_.:-]+/input[0-9]+", phys):
                    raise Changed("Ally evdev connection could not be confirmed")
                lane = phys.rsplit("/", 1)[1]
                events[path] = (node, ("asus", number, lane))
    except FileNotFoundError:
        raise Unavailable("Ally input sources are temporarily incomplete") from None
    except (OSError, ValueError):
        raise Changed("Ally input source metadata is unavailable") from None
    event_lanes = [kind for _, kind in events.values()]
    if len(event_lanes) != len(set(event_lanes)):
        raise Changed("Ally evdev source is duplicated")
    if (usb is None or raw != set(model.hidraw_interfaces)
            or not any(kind[0] == "asus" for kind in event_lanes)
            or (model.legacy_xpad and xpad is None)):
        raise Unavailable("Ally required inputs are not all available")
    if "led" in aux and sys / aux["led"][0] != usb:
        raise Changed("Ally LED is outside the verified controller USB device")
    core = (model.board, usb.relative_to(sys).as_posix(), sorted(raw), xpad)
    facts = [("controller", core)] + [("evdev", lane) for lane in event_lanes] + list(aux.items())
    parts = tuple(sorted(digest(json.dumps(fact)) for fact in facts))
    return SourceProof(digest(json.dumps(parts)), tuple(
        (path, node) for path, (node, _) in sorted(events.items())
    ), parts)


class Controller:
    """Calls to InputPlumber always go to the resolved unique owner."""

    def __init__(self, model, bus=None):
        import dbus
        self.model, self.dbus = model, dbus
        self.bus = dbus.SystemBus(private=True) if bus is None else bus
        self.daemon = self.interface(DAEMON, DAEMON_PATH, DAEMON)
        try:
            self.owner = str(self.daemon.GetNameOwner(BUS, timeout=1))
            self.bus_id = str(self.daemon.GetId(timeout=1))
            self.path = self.discover()
            self.api = self.interface(self.owner, self.path, COMPOSITE)
        except Exception:
            if bus is None:
                self.close()
            raise

    def interface(self, owner, path, name):
        return self.dbus.Interface(self.bus.get_object(owner, path, introspect=False), name)

    def props(self, path=None):
        return self.interface(self.owner, self.path if path is None else path, PROPS)

    def discover(self):
        xml = str(self.interface(self.owner, PREFIX, "org.freedesktop.DBus.Introspectable")
                  .Introspect(timeout=1))
        if len(xml) > 65_536:
            raise Changed("InputPlumber composite enumeration is too large")
        tree = ET.fromstring(xml)
        paths = {f"{PREFIX}/{node.get('name', '')}" for node in tree.findall("node")}
        candidates = sorted(path for path in paths if COMPOSITE_PATH.fullmatch(path))
        if len(candidates) > 32:
            raise Changed("too many InputPlumber composite objects")
        names = []
        until = time.monotonic() + 2
        for path in candidates:
            remaining = until - time.monotonic()
            if remaining <= 0:
                raise Unavailable("InputPlumber composite discovery timed out")
            proxy = self.interface(self.owner, path, PROPS)
            if str(proxy.Get(COMPOSITE, "Name", timeout=min(0.5, remaining))) == self.model.composite:
                names.append(path)
        if len(names) != 1:
            raise Changed("Ally composite is missing or ambiguous")
        return names[0]

    def close(self):
        self.bus.close()

    def current_owner(self):
        return str(self.daemon.GetNameOwner(BUS, timeout=0.6)) == self.owner

    def observe(self):
        values = self.props().GetAll(COMPOSITE, timeout=0.7)
        if str(values["Name"]) != self.model.composite or int(values["InterceptMode"]) != 0:
            raise Changed("Ally composite name or intercept mode changed")
        capabilities = {str(entry) for entry in values["Capabilities"]}
        if not all("Gamepad:Button:" + name in capabilities for name in REQUIRED):
            raise Unavailable("Ally Guide, QuickAccess or rear button capability is unavailable")
        persistent = str(values["PersistentId"])
        if not persistent or len(persistent) > 300 or not persistent.isprintable():
            raise Changed("Ally composite identity is unavailable")
        paths = tuple(sorted(map(str, values["TargetDevices"])))
        if len(paths) > 8 or len(set(paths)) != len(paths) or not all(
                TARGET_PATH.fullmatch(path) for path in paths):
            raise Changed("Ally target object list is invalid")
        return values, source_proof(self.model, values["SourceDevicePaths"]), paths

    def describe(self, paths):
        targets = {}
        for path in paths:
            try:
                row = self.props(path).GetAll(TARGET, timeout=0.5)
            except self.dbus.DBusException as error:
                if (error.get_dbus_name() or "").endswith(("UnknownObject", "NoReply")):
                    raise Unavailable("Ally virtual target objects are being recreated") from None
                raise
            kind = str(row["DeviceType"])
            if kind in targets:
                raise Changed("Ally composite has duplicated target types")
            targets[kind] = str(row["Name"])
        return targets

    def yaml(self):
        value = str(self.api.GetProfileYaml(timeout=0.7))
        if len(value.encode("utf-8")) > 8192:
            raise Changed("InputPlumber profile exceeds the supported size")
        return value

    def load(self, token):
        self.api.LoadProfileFromYaml(self.dbus.String(profile_yaml(token)), timeout=2)

    def original(self):
        self.api.LoadProfilePath(self.dbus.String(str(DEFAULT)), timeout=2)

    def set_targets(self, kinds):
        self.api.SetTargetDevices(self.dbus.Array(kinds, signature="s"), timeout=2)


def profile_yaml(token):
    # serde_yaml's block form also gives pre-readback recovery a strict known
    # representation. After the initial readback, use a digest of its bytes.
    out = (f"version: 1\nkind: DeviceProfile\nname: {PROFILE}\n"
           f"target_devices:\n- xb360\n- keyboard\n- mouse\ndescription: wdeck-{token}\nmapping:\n")
    buttons = table()["buttons"]
    for button, key in zip(REQUIRED, BUTTON_KEYS, strict=True):
        code = buttons[key] - 170
        out += (f"- name: {button}\n  source_event:\n    gamepad:\n      button: {button}\n"
                f"  target_events:\n  - keyboard: KeyF{code}\n")
    return out


def default_file():
    try:
        fd = os.open(DEFAULT, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(fd, "rb") as file:
            meta = os.fstat(file.fileno())
            if not stat.S_ISREG(meta.st_mode) or meta.st_uid != 0 or meta.st_mode & 0o022:
                raise Changed("InputPlumber default profile is not a system-owned regular file")
            data = file.read(8193)
        if len(data) > 8192:
            raise Changed("InputPlumber default profile is too large")
        return hashlib.sha256(data).hexdigest()
    except OSError:
        raise Unavailable("InputPlumber default profile is unavailable") from None


def proc_boot():
    boot = read_text(BOOT_ID)
    if str(uuid.UUID(boot)) != boot:
        raise Changed("running system boot identity is invalid")
    return boot


def session_from_environment():
    identifier = os.environ.get("WDECK_SESSION_ID", "")
    raw_pid = os.environ.get("WDECK_SEAT_PID", "")
    if not re.fullmatch(r"[A-Za-z0-9_-]{1,64}", identifier) or not re.fullmatch(r"[1-9][0-9]{0,8}", raw_pid):
        raise Changed("Ally controller requires a verified local Gamescope session")
    return identifier, int(raw_pid)


def seat_active(device, proof, *, detached=False):
    identifier, login_pid = proof
    fd = os.pidfd_open(login_pid)
    try:
        if detached and not ancestor_is_login(login_pid):
            raise Changed("Ally detached caller is outside the original login process tree")
        active = query_seat(device, identifier, login_pid, detached)
        if select.select([fd], [], [], 0)[0]:
            raise Changed("Ally login process exited during verification")
        return active
    finally:
        os.close(fd)


def query_seat(device, identifier, login_pid, detached):
    owner = str(device.daemon.GetNameOwner(LOGIN, timeout=0.5))
    manager = device.interface(owner, LOGIN_PATH, MANAGER)
    path = str(manager.GetSessionByPID(device.dbus.UInt32(login_pid), timeout=0.5))
    own = path if detached else str(manager.GetSessionByPID(device.dbus.UInt32(os.getpid()), timeout=0.5))
    if own != path or not re.fullmatch(re.escape(LOGIN_PATH) + r"/session/[A-Za-z0-9_]+", path):
        raise Changed("Ally controller caller does not belong to the original logind session")
    values = device.interface(owner, path, PROPS).GetAll(SESSION, timeout=0.5)
    if (str(values["Id"]) != identifier or int(values["User"][0]) != os.getuid()
            or str(values["Seat"][0]) != "seat0" or bool(values["Remote"])
            or str(values["Type"]) != "wayland"):
        raise Changed("Ally controller caller is outside the local Wayland seat")
    seat_path = str(values["Seat"][1])
    if seat_path != LOGIN_PATH + "/seat/seat0":
        raise Changed("Ally controller seat identity changed")
    seat = device.interface(owner, seat_path, PROPS)
    active = seat.Get(SEAT, "ActiveSession", timeout=0.5)
    manager_props = device.interface(owner, LOGIN_PATH, PROPS)
    preparing_sleep = bool(manager_props.Get(MANAGER, "PreparingForSleep", timeout=0.5))
    return (not preparing_sleep and bool(values["Active"]) and str(values["State"]) == "active"
            and not bool(values["LockedHint"])
            and tuple(map(str, active)) == (identifier, path)
            and str(device.daemon.GetNameOwner(LOGIN, timeout=0.5)) == owner)


def demand_seat(device, session):
    if not seat_active(device, session):
        raise SeatInactive("Ally controller seat is inactive or locked")


def private_dir(path, create=False):
    if not path.is_absolute():
        raise Changed("Ally controller directory is not absolute")
    if create:
        path.mkdir(mode=0o700, exist_ok=True)
    meta = path.lstat()
    if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
        raise Changed("Ally controller requires a private directory")
    return path


def state_file(create=False):
    home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    if not home.is_absolute():
        raise Changed("Ally controller home directory is unavailable")
    state = home
    for component in (".local", "state", "wdeck"):
        state /= component
        if create:
            state.mkdir(mode=0o700, exist_ok=True)
        meta = state.lstat()
        if not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o022:
            raise Changed("Ally controller state directory has unsafe ownership or permissions")
    return private_dir(state) / "ally-controller.json"


def runtime_dir():
    base = private_dir(Path(os.environ.get("XDG_RUNTIME_DIR", ".")))
    return private_dir(base / "wdeck")


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def save(helpers, journal, lease, replace=True):
    helpers.publish(journal, json.dumps(lease, sort_keys=True), replace=replace)
    sync_directory(journal.parent)


def discard(journal):
    journal.unlink()
    sync_directory(journal.parent)


def load(helpers, journal):
    try:
        value = json.loads(helpers.read_private(journal, 4096))
    except FileNotFoundError:
        return None
    except (ValueError, TypeError):
        raise Changed("invalid Ally controller recovery record") from None
    expected = {"version", "boot", "bus", "owner", "path", "board", "persistent",
                "source", "parts", "token", "digest", "stock", "default", "phase", "session"}
    if (not isinstance(value, dict) or set(value) != expected or type(value["version"]) is not int
            or value["version"] != 1
            or not all(isinstance(s, str) for k, s in value.items() if k not in ("version", "digest", "parts"))
            or value["phase"] not in {"intent", "lease", "restore"}
            or not COMPOSITE_PATH.fullmatch(value["path"]) or not OWNER.fullmatch(value["owner"])
            or not re.fullmatch(r"[a-f0-9]{32}", value["token"])
            or not all(HEX.fullmatch(value[k]) for k in ("stock", "default", "persistent", "source"))
            or not isinstance(value["parts"], list) or len(value["parts"]) > 16
            or not all(isinstance(part, str) and HEX.fullmatch(part) for part in value["parts"])
            or sorted(set(value["parts"])) != value["parts"]
            or (value["digest"] is not None and
                (not isinstance(value["digest"], str) or not HEX.fullmatch(value["digest"])))
            or (value["phase"] != "intent" and value["digest"] is None)):
        raise Changed("invalid Ally controller recovery record")
    return value


def proves_lease(device, lease, values, sources):
    if (device.model.board != lease["board"] or device.owner != lease["owner"]
            or device.bus_id != lease["bus"] or device.path != lease["path"]
            or not device.current_owner()):
        raise Changed("Ally lease owner or composite identity changed")
    if sources.fingerprint != lease["source"]:
        if sources.parts and set(sources.parts) < set(lease["parts"]):
            raise Unavailable("Ally verified sources are temporarily incomplete")
        raise Changed("Ally controller physical sources changed")
    if digest(str(values["PersistentId"])) != lease["persistent"]:
        raise Changed("Ally persistent composite identity changed")


def stock(values):
    return str(values["ProfileName"]) == "Default" and str(values["ProfilePath"]) == str(DEFAULT)


def profile_digest(device, lease, values):
    if str(values["ProfileName"]) != PROFILE or str(values["ProfilePath"]):
        raise Changed("Ally controller profile changed")
    yaml = device.yaml()
    checksum = digest(yaml)
    if f"description: wdeck-{lease['token']}" not in yaml.splitlines():
        raise Changed("Ally controller profile token changed")
    expected = lease["digest"]
    if (expected is None and yaml != profile_yaml(lease["token"])) or (
            expected is not None and checksum != expected):
        raise Changed("Ally controller profile contents changed")
    return checksum


def wait_proof(check, timeout=3):
    until = time.monotonic() + timeout
    while True:
        try:
            result = check()
            if result is not None:
                return result
        except Unavailable:
            pass
        if time.monotonic() >= until:
            raise Unavailable("Ally controller configuration did not settle")
        time.sleep(0.08)


RESET = ("mouse",)


def stock_identity(device):
    values, sources, targets = device.observe()
    if not stock(values) or tuple(sorted(device.describe(targets))) != tuple(table()["stock_targets"]):
        raise Changed("Ally stock profile or virtual targets do not match")
    profile = device.yaml()
    if not device.current_owner():
        raise Changed("InputPlumber service owner changed")
    return values, sources, digest(profile), default_file()


def validate_active(device, lease):
    values, sources, paths = device.observe()
    proves_lease(device, lease, values, sources)
    profile_digest(device, lease, values)
    return values, sources, paths


def target_kinds(device, paths):
    return tuple(sorted(device.describe(paths)))


def verify_outputs(helpers, device, paths, found):
    expected = {kind: name for kind, (name, _, _) in helpers.EVDEV_TARGETS.items()}
    expected["mouse"] = "InputPlumber Mouse"
    actual = device.describe(paths)
    if any(expected.get(kind) != name for kind, name in actual.items()):
        raise Changed("Ally virtual target types or identities changed")
    if actual != expected or not helpers.unique_nodes(found):
        raise Unavailable("Ally virtual evdev targets are unavailable or ambiguous")


def mint_targets(helpers, device, lease, authorize):
    # The target interface exposes kind and name without an evdev path. Bind
    # both nodes by observing them disappear and reappear during our own
    # verified target transaction. Never substitute another same-name node.
    def verify():
        authorize()
        return validate_active(device, lease)

    _, _, paths = verify()
    if target_kinds(device, paths) not in (TARGETS, RESET, tuple(table()["stock_targets"])):
        raise Changed("Ally controller targets were changed externally")
    authorize()
    device.set_targets(RESET)

    def removed():
        _, _, observed = verify()
        if target_kinds(device, observed) != RESET:
            return None
        scan = helpers.evdev_targets()
        if any(scan.values()):
            raise Unavailable("another virtual controller prevents a unique Ally lease")
        return observed

    reset_paths = wait_proof(removed)
    _, _, last_reset = verify()
    if last_reset != reset_paths or target_kinds(device, last_reset) != RESET or any(helpers.evdev_targets().values()):
        raise Changed("Ally virtual targets changed before creating the new pair")
    authorize()
    device.set_targets(TARGETS)

    def attached():
        _, _, observed = verify()
        found = helpers.evdev_targets()
        verify_outputs(helpers, device, observed, found)
        _, _, confirm = verify()
        if observed != confirm or found != helpers.evdev_targets():
            return None
        return found, observed

    return wait_proof(attached)


def prepare(helpers, device, journal, runtime, session):
    demand_seat(device, session)
    restore(helpers, device, journal)
    values, sources, profile, factory = stock_identity(device)
    lease = {
        "version": 1, "boot": proc_boot(), "bus": device.bus_id, "owner": device.owner,
        "path": device.path, "board": device.model.board, "persistent": digest(str(values["PersistentId"])),
        "source": sources.fingerprint, "parts": list(sources.parts), "token": uuid.uuid4().hex, "digest": None,
        "stock": profile, "default": factory, "phase": "intent", "session": session[0],
    }
    save(helpers, journal, lease, replace=False)
    demand_seat(device, session)
    observed, proven, original_paths = device.observe()
    proves_lease(device, lease, observed, proven)
    if (not stock(observed) or digest(device.yaml()) != profile or default_file() != factory
            or target_kinds(device, original_paths) != tuple(table()["stock_targets"])):
        raise Changed("Ally original profile changed before leasing")
    demand_seat(device, session)
    device.load(lease["token"])

    def own_profile():
        values, sources, _ = device.observe()
        proves_lease(device, lease, values, sources)
        if stock(values):
            return None
        return profile_digest(device, lease, values)

    lease["digest"] = wait_proof(own_profile)
    lease["phase"] = "lease"
    save(helpers, journal, lease)
    found, paths = mint_targets(helpers, device, lease, lambda: demand_seat(device, session))
    _, _, observed = validate_active(device, lease)
    demand_seat(device, session)
    if paths != observed or found != helpers.evdev_targets() or not device.current_owner():
        raise Changed("Ally output identity changed before initial publication")
    helpers.publish(runtime / PREPARED_TARGETS, helpers.format_targets(found), replace=True)
    print("wDeck Ally controller prepared", flush=True)


def restore(helpers, device, journal):
    lease = load(helpers, journal)
    if lease is None:
        return
    if lease["board"] != device.model.board:
        raise Changed("Ally recovery record belongs to another model")
    values, sources, paths = device.observe()
    kinds = target_kinds(device, paths)
    original_kinds = tuple(table()["stock_targets"])
    if stock(values) and kinds == original_kinds:
        if digest(device.yaml()) != lease["stock"] or default_file() != lease["default"]:
            raise Changed("Ally stock profile contents changed since leasing")
        discard(journal)
        return
    if (lease["boot"] != proc_boot() or lease["owner"] != device.owner
            or lease["bus"] != device.bus_id or default_file() != lease["default"]):
        raise Changed("Ally recovery cannot verify the original service or system profile")
    proves_lease(device, lease, values, sources)
    if kinds not in (TARGETS, RESET, original_kinds):
        raise Changed("Ally recovery will not replace changed target types")
    if not stock(values):
        checksum = profile_digest(device, lease, values)
        lease["digest"] = checksum
        lease["phase"] = "restore"
        save(helpers, journal, lease)
        _, _, latest_paths = validate_active(device, lease)
        if latest_paths != paths or target_kinds(device, latest_paths) != kinds:
            raise Changed("Ally restore target identity changed before profile recovery")
        if default_file() != lease["default"]:
            raise Changed("Ally original system profile changed")
        device.original()
    elif lease["phase"] != "restore":
        raise Changed("Ally profile was changed externally")
    if default_file() != lease["default"]:
        raise Changed("Ally original system profile changed")

    def restored_profile():
        current, sources, observed = device.observe()
        proves_lease(device, lease, current, sources)
        if not stock(current):
            profile_digest(device, lease, current)
            return None
        if digest(device.yaml()) != lease["stock"]:
            raise Changed("Ally restored profile does not match its original contents")
        return target_kinds(device, observed)

    current = wait_proof(restored_profile)
    if current != original_kinds:
        if current not in (TARGETS, RESET) or restored_profile() != current or not device.current_owner():
            raise Changed("Ally restore target identity changed")
        device.set_targets(original_kinds)
        wait_proof(lambda: True if restored_profile() == original_kinds else None)
    discard(journal)
    print("wDeck Ally controller restored", flush=True)


def idle_sources(helpers, device, journal, runtime, session):
    lease = load(helpers, journal)
    if (lease is None or lease["phase"] != "lease" or not lease["digest"]
            or lease["session"] != session[0] or lease["boot"] != proc_boot()):
        raise Unavailable("Ally idle coverage requires a current controller lease")
    demand_seat(device, session)
    targets = runtime / "controller-targets"
    manifest = helpers.read_private(targets, 512)
    _, sources, paths = validate_active(device, lease)
    found = helpers.evdev_targets()
    verify_outputs(helpers, device, paths, found)
    if helpers.format_targets(found) != manifest or not helpers.manifest_current(targets):
        raise Changed("Ally idle coverage target proof changed")
    lines = []
    for source, sys_event in sources.events:
        path = Path(source)
        meta = path.lstat()
        major, minor = map(int, read_text(sys_event / "dev").split(":"))
        if not stat.S_ISCHR(meta.st_mode) or meta.st_rdev != os.makedev(major, minor):
            raise Changed("Ally idle source is not a verified evdev node")
        lines.append(f"source {path.name} {sys_event} {meta.st_dev} {meta.st_ino} {meta.st_rdev}\n")
    _, confirm, observed = validate_active(device, lease)
    demand_seat(device, session)
    if (not lines or confirm != sources or observed != paths or load(helpers, journal) != lease
            or helpers.read_private(targets, 512) != manifest or not helpers.manifest_current(targets)):
        raise Changed("Ally idle coverage changed during observation")
    return "".join(lines)


class SeatBus:
    def __init__(self):
        import dbus
        self.dbus = dbus
        self.bus = dbus.SystemBus(private=True)
        self.daemon = self.interface(DAEMON, DAEMON_PATH, DAEMON)

    def interface(self, owner, path, name):
        return self.dbus.Interface(self.bus.get_object(owner, path, introspect=False), name)


def owned_process(pid):
    # /proc/<pid> may be owned by root for a non-dumpable program that has
    # CAP_SYS_NICE. Inspect the kernel's actual uid tuple for this task.
    with (Path("/proc") / str(pid) / "status").open("rb") as status:
        for line in status.read(8192).splitlines():
            if line.startswith(b"Uid:"):
                return line.split()[1:] == [str(os.getuid()).encode("ascii")] * 4
    return False


def ancestor_is_login(login_pid):
    current = os.getpid()
    for _ in range(64):
        proc = Path("/proc") / str(current)
        if current <= 1 or not owned_process(current):
            return False
        if current == login_pid:
            return True
        # Only the parent field is used. Process names may contain spaces or
        # parentheses, so find the final delimiter before reading state/ppid.
        current = int(read_text(proc / "stat", 4096).rsplit(")", 1)[1].split()[1])
    return False


def check_session(detached=False):
    """Verify the original local login independently of InputPlumber."""
    bus = SeatBus()
    try:
        proof = session_from_environment()
        if not seat_active(bus, proof, detached=detached):
            raise Unavailable("Ally controller seat is inactive or locked")
    except (ValueError, OSError, bus.dbus.DBusException):
        raise Unavailable("logind could not verify the Ally login session") from None
    finally:
        bus.bus.close()


class Grant:
    """Retain the old manifest inode until neutralization or a short timeout."""

    def __init__(self, helpers, runtime):
        self.helpers = helpers
        self.targets = runtime / "controller-targets"
        self.ack = runtime / "controller-neutral"
        self.idle_proof = runtime / "controller-idle-proof"
        self.authority = runtime / "controller-seat"
        self.monitor_pid = os.getpid()
        self.monitor_start = int(read_text(Path("/proc/self/stat"), 4096).rsplit(")", 1)[1].split()[19])
        self.seat_state = None
        self.seat_revision = 0
        self.seat_lost_at = 0
        self.lock = threading.RLock()
        self.epoch = 0
        self.sleeping = False
        self.fatal = False
        self.pending = None
        self.retired_fd = None
        self.object_paths = None
        self.wakeup = None

    def notify(self):
        if self.wakeup is not None:
            try:
                os.write(self.wakeup, b"x")
            except (BlockingIOError, OSError):
                pass

    def changed(self, *, sleeping=None, fatal=False, seat=None, wake=True):
        try:
            with self.lock:
                self.epoch += 1
                if sleeping is not None:
                    self.sleeping = sleeping
                self.fatal |= fatal
                state = "unknown" if self.fatal else seat or ("inactive" if sleeping else None)
                if state is not None:
                    self.publish_seat(state)
                self.retire()
        finally:
            if wake:
                self.notify()

    def publish_seat(self, state):
        with self.lock:
            if self.seat_state == state:
                return
            now = time.monotonic_ns()
            lost = now if self.seat_state == "active" and state != "active" else self.seat_lost_at
            revision = self.seat_revision + 1
            try:
                self.helpers.publish(
                    self.authority, f"seat1 {self.monitor_pid} {self.monitor_start} {revision} {state} {now} {lost}\n",
                    replace=True,
                )
            except (OSError, RuntimeError):
                self.fatal = True
                self.seat_state = None
                # Preserve the old grant for its normal release receipt when possible.
                # Even without an open device the reader must lose the old authority.
                try:
                    self.retire()
                except (OSError, RuntimeError):
                    pass
                finally:
                    for path in (self.authority, self.targets, self.idle_proof):
                        try:
                            path.unlink(missing_ok=True)
                        except OSError:
                            pass
                    self.notify()
                raise
            self.seat_state = state
            self.seat_revision = revision
            self.seat_lost_at = lost

    def confirm_seat(self, epoch):
        with self.lock:
            self.authorize(epoch)
            if self.acknowledged():
                self.publish_seat("active")

    def retire(self):
        with self.lock:
            self.object_paths = None
            self.idle_proof.unlink(missing_ok=True)
            try:
                fd = os.open(self.targets, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC)
            except FileNotFoundError:
                return
            try:
                meta = os.fstat(fd)
                if (not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.getuid()
                        or meta.st_mode & 0o077 or meta.st_size > 512):
                    raise Changed("unsafe Ally target grant")
                self.ack.unlink(missing_ok=True)
                self.targets.unlink(missing_ok=True)
                if self.pending is not None:
                    os.close(self.pending[0])
                self.pending = (fd, (meta.st_dev, meta.st_ino), time.monotonic() + 0.25)
            except Exception:
                os.close(fd)
                raise

    def acknowledged(self):
        with self.lock:
            if self.pending is None:
                return True
            fd, identity, until = self.pending
            if time.monotonic() < until:
                try:
                    expected = f"neutral {identity[0]} {identity[1]}\n"
                    if self.helpers.read_private(self.ack, 100) != expected:
                        return False
                except (OSError, RuntimeError, ValueError):
                    return False
            if self.retired_fd is not None:
                os.close(self.retired_fd)
            self.retired_fd = fd
            self.pending = None
            return True

    def authorize(self, epoch):
        with self.lock:
            if self.fatal or self.sleeping or self.epoch != epoch:
                raise Unavailable("Ally input permission was withdrawn")

    def publish(self, epoch, found, paths):
        with self.lock:
            self.authorize(epoch)
            if not self.acknowledged():
                raise Unavailable("awaiting Ally input neutralization")
            self.helpers.publish(self.targets, self.helpers.format_targets(found), replace=False)
            self.object_paths = paths
            self.close_retired()

    def close_retired(self):
        if self.retired_fd is not None:
            os.close(self.retired_fd)
            self.retired_fd = None

    def shutdown(self):
        try:
            self.changed(fatal=True)
            while not self.acknowledged():
                time.sleep(0.01)
        finally:
            with self.lock:
                if self.pending is not None:
                    os.close(self.pending[0])
                    self.pending = None
                self.close_retired()
                self.authority.unlink(missing_ok=True)


class Signals:
    """D-Bus callbacks run independently of bounded physical verification."""

    def __init__(self, grant, owner, path, session):
        self.grant, self.owner, self.path, self.login = grant, owner, path, session
        self.ready = threading.Event()
        self.loop = None
        self.delay = None
        self.delay_generation = 0
        self.login_generation = 0
        self.watcher = threading.Thread(target=self.run, daemon=True)

    def __enter__(self):
        self.watcher.start()
        if not self.ready.wait(2.5) or self.grant.fatal:
            raise Unavailable("Ally logind and InputPlumber signal subscription is unavailable")
        return self

    def __exit__(self, *_):
        if self.loop is not None:
            self.loop.quit()
        self.watcher.join(0.5)

    def run(self):
        bus = None
        try:
            import dbus
            from dbus.mainloop.glib import DBusGMainLoop, threads_init
            from gi.repository import GLib
            threads_init()
            self.glib = GLib
            self.loop = GLib.MainLoop()
            bus = dbus.SystemBus(private=True, mainloop=DBusGMainLoop())
            self.dbus = dbus
            self.daemon = dbus.Interface(bus.get_object(DAEMON, DAEMON_PATH, introspect=False), DAEMON)
            obj = bus.get_object(LOGIN, LOGIN_PATH, introspect=False, follow_name_owner_changes=True)
            self.manager = dbus.Interface(obj, MANAGER)
            self.manager_props = dbus.Interface(obj, PROPS)
            self.session_path = str(self.manager.GetSessionByPID(dbus.UInt32(self.login[1]), timeout=0.5))
            bus.add_signal_receiver(self.sleep, "PrepareForSleep", MANAGER, LOGIN, LOGIN_PATH)
            bus.add_signal_receiver(self.session, "PropertiesChanged", PROPS, LOGIN, path_keyword="path")
            bus.add_signal_receiver(self.composite, "PropertiesChanged", PROPS, self.owner,
                                    path_keyword="path")
            bus.add_signal_receiver(self.owner_changed, "NameOwnerChanged", DAEMON, DAEMON, DAEMON_PATH)
            bus.call_on_disconnection(lambda *_: self.grant.changed(fatal=True))
            if bool(self.manager_props.Get(MANAGER, "PreparingForSleep", timeout=0.5)):
                self.grant.changed(sleeping=True)
            else:
                self.inhibit()
            self.ready.set()
            self.loop.run()
        except Exception:
            self.grant.changed(fatal=True)
        finally:
            self.ready.set()
            self.release()
            if bus is not None:
                bus.close()

    def inhibit(self):
        self.release()
        try:
            maximum = int(self.manager_props.Get(MANAGER, "InhibitDelayMaxUSec", timeout=0.35))
            self.release_after = min(0.25, maximum / 2_000_000)
            if self.release_after > 0:
                fd = self.manager.Inhibit("sleep", "wDeck", "Neutralize the Ally controller",
                                          "delay", timeout=0.35)
                self.delay = fd.take()
        except Exception:
            # Delay authorization is optional. The sleep signal still revokes.
            self.delay = None

    def release(self):
        self.delay_generation += 1
        if self.delay is not None:
            os.close(self.delay)
            self.delay = None

    def sleep(self, starting):
        self.grant.changed(sleeping=bool(starting))
        if starting and self.delay is not None:
            until = time.monotonic() + self.release_after
            generation = self.delay_generation

            def check():
                if generation != self.delay_generation:
                    return False
                if self.grant.acknowledged() or time.monotonic() >= until:
                    self.release()
                    return False
                return True
            check_result = check()
            if check_result:
                self.glib.timeout_add(10, check)
        elif not starting:
            self.inhibit()

    def session(self, interface, changed, invalidated, path=None):
        keys = set(changed) | set(invalidated)
        if interface == SESSION and path == self.session_path and keys.intersection({"Active", "LockedHint", "State"}):
            inactive = (("Active" in changed and not bool(changed["Active"]))
                        or ("LockedHint" in changed and bool(changed["LockedHint"]))
                        or ("State" in changed and str(changed["State"]) != "active")
                        or {"Active", "LockedHint", "State"}.intersection(invalidated))
            if inactive:
                unknown = keys.intersection(invalidated)
                self.grant.changed(seat="unknown" if unknown else "inactive")
            else:
                self.grant.notify()
        elif interface == SEAT and path == LOGIN_PATH + "/seat/seat0" and "ActiveSession" in keys:
            new = tuple(map(str, changed.get("ActiveSession", ())))
            if new != (self.login[0], self.session_path):
                self.grant.changed(seat="unknown" if "ActiveSession" in invalidated else "inactive")
            else:
                self.grant.notify()

    def composite(self, interface, changed, invalidated, path=None):
        keys = set(changed) | set(invalidated)
        if interface != COMPOSITE or path != self.path:
            return
        if keys.intersection({"SourceDevicePaths", "ProfileName", "ProfilePath", "InterceptMode",
                              "Capabilities", "PersistentId"}):
            self.grant.changed()
        elif "TargetDevices" in keys:
            updated = tuple(sorted(map(str, changed.get("TargetDevices", ()))))
            with self.grant.lock:
                # InputPlumber may emit this while we are minting the pair.
                # Nothing is authorized until both objects have been verified.
                if self.grant.object_paths is not None and updated != self.grant.object_paths:
                    self.grant.changed()
                else:
                    self.grant.notify()

    def owner_changed(self, name, previous, current):
        if name == BUS and previous == self.owner and current != self.owner:
            self.grant.changed(fatal=True)
        elif name == LOGIN and previous != current:
            self.grant.changed(sleeping=True, seat="unknown")
            self.release()
            self.session_path = None
            self.login_generation += 1
            generation = self.login_generation
            if current:
                def reconnect():
                    if generation != self.login_generation or self.grant.fatal:
                        return False
                    try:
                        path = str(self.manager.GetSessionByPID(self.dbus.UInt32(self.login[1]), timeout=0.5))
                        sleeping = bool(self.manager_props.Get(MANAGER, "PreparingForSleep", timeout=0.5))
                        if str(self.daemon.GetNameOwner(LOGIN, timeout=0.5)) != current:
                            return False
                    except self.dbus.DBusException:
                        return True
                    self.session_path = path
                    if not sleeping:
                        self.inhibit()
                    self.grant.changed(sleeping=sleeping)
                    return False
                if reconnect():
                    self.glib.timeout_add(800, reconnect)


def refresh_idle(helpers, device, journal, runtime, session, grant):
    request = runtime / "controller-idle-request"

    def current():
        token, stamp = helpers.read_private(request, 128).split()
        age = int(time.clock_gettime(time.CLOCK_BOOTTIME) * 1000) - int(stamp)
        if not re.fullmatch(r"[0-9]+-[0-9]+", token) or not 0 <= age <= 12_000:
            raise Unavailable("Ally idle request expired")
        return token

    try:
        token = current()
        epoch = grant.epoch
        grant.authorize(epoch)
        proof = idle_sources(helpers, device, journal, runtime, session)
        with grant.lock:
            grant.authorize(epoch)
            if token != current():
                raise Unavailable("Ally idle request changed")
            stamp = int(time.clock_gettime(time.CLOCK_BOOTTIME) * 1000)
            helpers.publish(grant.idle_proof, f"proof {token} {stamp}\n" + proof, replace=True)
    except (RuntimeError, OSError, ValueError, device.dbus.DBusException):
        grant.idle_proof.unlink(missing_ok=True)


def current_outputs(helpers, device, lease):
    _, _, paths = validate_active(device, lease)
    found = helpers.evdev_targets()
    verify_outputs(helpers, device, paths, found)
    return found, paths


def monitor(helpers, device, journal, runtime, session, parent):
    if parent <= 1 or os.getppid() != parent:
        raise Changed("Ally controller monitor requires its direct supervisor")
    lease = load(helpers, journal)
    if (lease is None or lease["phase"] != "lease" or not lease["digest"]
            or lease["session"] != session[0] or lease["boot"] != proc_boot()):
        raise Changed("Ally controller monitor requires the current prepared lease")
    grant = Grant(helpers, runtime)
    stopping = False

    def stop(_signum, _frame):
        nonlocal stopping
        stopping = True
        grant.notify()

    def alive():
        return not stopping and os.getppid() == parent

    parent_fd = os.pidfd_open(parent)
    if os.getppid() != parent:
        os.close(parent_fd)
        raise Changed("Ally controller supervisor has already exited")
    handlers = {sig: signal.signal(sig, stop) for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
    try:
        input_fd = helpers.input_watch(Path("/dev/input"))
        try:
            read_fd, write_fd = os.pipe2(os.O_NONBLOCK | os.O_CLOEXEC)
            grant.wakeup = write_fd
            try:
                run_monitor(helpers, device, journal, runtime, session, lease,
                            grant, parent_fd, input_fd, read_fd, alive)
            finally:
                grant.wakeup = None
                os.close(read_fd)
                os.close(write_fd)
        finally:
            os.close(input_fd)
    finally:
        try:
            grant.shutdown()
        finally:
            os.close(parent_fd)
            for sig, handler in handlers.items():
                signal.signal(sig, handler)


def run_monitor(helpers, device, journal, runtime, session, lease, grant,
                parent_fd, input_fd, read_fd, alive):
    # Bind startup evidence to the manifest produced by prepare. Subsequent
    # devices must retain these exact identities or be minted by this lease.
    approved = None
    candidate = runtime / PREPARED_TARGETS
    try:
        proof = helpers.read_private(candidate, 512)
        found, objects = current_outputs(helpers, device, lease)
        if proof == helpers.format_targets(found) and helpers.manifest_current(candidate):
            approved = found, objects
    except (RuntimeError, OSError, device.dbus.DBusException):
        pass
    candidate.unlink(missing_ok=True)
    grant.publish_seat("unknown")
    grant.retire()

    due = time.monotonic()
    minting = False
    idle_due = due + 5
    with selectors.DefaultSelector() as poll, Signals(grant, lease["owner"], lease["path"], session):
        poll.register(parent_fd, selectors.EVENT_READ, "parent")
        poll.register(input_fd, selectors.EVENT_READ, "input")
        poll.register(read_fd, selectors.EVENT_READ, "signals")
        while True:
            now = time.monotonic()
            timeout = max(0, min(due, idle_due) - now)
            if grant.pending is not None:
                timeout = min(timeout, 0.02)
            ready = {key.data for key, _ in poll.select(timeout)}
            if "parent" in ready or not alive():
                return
            if "signals" in ready:
                os.read(read_fd, 4096)
                due = time.monotonic()
            if "input" in ready:
                if helpers.watch_lost(input_fd):
                    raise Changed("Ally input node monitor was lost")
                if not helpers.manifest_current(grant.targets):
                    grant.retire()
                due = min(due, time.monotonic() + 0.06)
            neutral = grant.acknowledged()
            now = time.monotonic()
            if grant.fatal:
                raise Changed("Ally lease service owner or monitor was lost")
            if now >= idle_due:
                if not grant.sleeping and neutral and grant.targets.is_file():
                    refresh_idle(helpers, device, journal, runtime, session, grant)
                idle_due = now + 5
            if now < due:
                continue
            if grant.sleeping:
                due = now + 1.5
                continue
            if not neutral:
                due = now + 0.03
                continue
            epoch = grant.epoch

            def authorize():
                if not alive():
                    raise Unavailable("Ally controller supervisor exited")
                grant.authorize(epoch)
                try:
                    demand_seat(device, session)
                    if grant.seat_state != "active" and not device.current_owner():
                        raise Changed("InputPlumber service owner changed")
                except SeatInactive:
                    grant.changed(seat="inactive", wake=False)
                    raise
                except (Unavailable, OSError, device.dbus.DBusException):
                    grant.changed(seat="unknown", wake=False)
                    raise
                if load(helpers, journal) != lease:
                    raise Changed("Ally durable lease record changed")
                if not alive():
                    raise Unavailable("Ally controller supervisor exited")
                grant.confirm_seat(epoch)

            try:
                authorize()
                current = None if minting else current_outputs(helpers, device, lease)
                if approved is None or approved != current:
                    grant.retire()
                    if not grant.acknowledged():
                        due = time.monotonic() + 0.03
                        continue
                    minting = True
                    with helpers.controller_lock(journal.parent):
                        approved = mint_targets(helpers, device, lease, authorize)
                    minting = False
                found, objects = approved
                actual = helpers.format_targets(found)
                if grant.targets.is_file():
                    if (helpers.read_private(grant.targets, 512) != actual
                            or not helpers.manifest_current(grant.targets)):
                        grant.retire()
                        due = now + 0.03
                        continue
                else:
                    authorize()
                    if current_outputs(helpers, device, lease) != (found, objects):
                        raise Unavailable("Ally virtual nodes are still changing")
                    grant.publish(epoch, found, objects)
                due = time.monotonic() + 2.5
            except device.dbus.DBusException as error:
                name = error.get_dbus_name() or ""
                if name.endswith(("ServiceUnknown", "NameHasNoOwner", "NoReply", "Disconnected")):
                    grant.changed(seat="unknown", wake=False)
                else:
                    grant.retire()
                due = time.monotonic() + 0.6
            except (Unavailable, OSError):
                grant.retire()
                due = time.monotonic() + 0.6



def fail_dbus(error):
    name = error.get_dbus_name() or ""
    if name.endswith(("AccessDenied", "AuthFailed", "PermissionDenied", "NotAuthorized")):
        raise Unavailable("InputPlumber or logind denied the Ally controller request") from None
    if name.endswith(("UnknownMethod", "UnknownProperty", "UnknownInterface")):
        raise Unavailable("InputPlumber or logind does not expose the required Ally interface") from None
    if name.endswith(("ServiceUnknown", "NameHasNoOwner", "NoReply", "Disconnected")):
        raise Unavailable("InputPlumber or logind is unavailable or timed out") from None
    raise Unavailable("InputPlumber or logind could not complete the Ally controller request") from None


def run(args, helpers):
    import dbus
    try:
        run_operation(args, helpers)
    except dbus.DBusException as error:
        fail_dbus(error)


def run_operation(args, helpers):
    if args == ["check"]:
        model = detect()
        device = Controller(model)
        try:
            stock_identity(device)
            print(f"{model.name} stock controller verified")
        finally:
            device.close()
        return
    if args == ["restore"]:
        try:
            journal = state_file()
        except FileNotFoundError:
            return
        with helpers.controller_lock(journal.parent):
            lease = load(helpers, journal)
            if lease is None:
                return
            model = detect()
            if model.board != lease["board"]:
                raise Changed("Ally recovery record belongs to another model")
            # The supervisor stops its live monitor before acquiring this lock.
            with lifetime_lock(helpers, journal.parent):
                try:
                    runtime = runtime_dir()
                except (FileNotFoundError, Changed):
                    runtime = None
                if runtime is not None:
                    Grant(helpers, runtime).shutdown()
                    (runtime / PREPARED_TARGETS).unlink(missing_ok=True)
                device = Controller(model)
                try:
                    restore(helpers, device, journal)
                finally:
                    device.close()
        return
    managed = os.environ.get("WDECK_MANAGED") == "1"
    if not managed or not (args in (["prepare"], ["idle-sources"])
                           or len(args) == 2 and args[0] == "watch"
                           and re.fullmatch(r"[1-9][0-9]{0,8}", args[1])):
        raise Changed("invalid Ally controller operation")
    session = session_from_environment()
    runtime = runtime_dir()
    journal = state_file(create=args == ["prepare"])
    device = Controller(detect())
    try:
        if args == ["prepare"]:
            with helpers.controller_lock(journal.parent), lifetime_lock(helpers, journal.parent):
                demand_seat(device, session)
                Grant(helpers, runtime).shutdown()
                (runtime / PREPARED_TARGETS).unlink(missing_ok=True)
                prepare(helpers, device, journal, runtime, session)
        elif args == ["idle-sources"]:
            print(idle_sources(helpers, device, journal, runtime, session), end="")
        else:
            with lifetime_lock(helpers, journal.parent):
                monitor(helpers, device, journal, runtime, session, int(args[1]))
    finally:
        device.close()


def lifetime_lock(helpers, directory):
    # Keep the watcher lock distinct from the journal lock. One can check the
    # watcher lifetime without holding it across profile RPCs.
    root = private_dir(directory / "ally-controller-live", create=True)
    return helpers.controller_lock(root)
