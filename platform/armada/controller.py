#!/usr/bin/python3
"""Lease a known Pocket DS composite controller for one session, with rollback."""
import ctypes
import fcntl
import hashlib
import json
import os
import re
import selectors
import stat
import struct
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

BUS = "org.shadowblip.InputPlumber"
COMPOSITE = "org.shadowblip.Input.CompositeDevice"
TARGET = "org.shadowblip.Input.Target"
PROP = "org.freedesktop.DBus.Properties"
PATH = "/org/shadowblip/InputPlumber/CompositeDevice0"
DEFAULT = "/usr/share/inputplumber/profiles/default.yaml"
ORIGINAL = ("deck-uhid", "keyboard", "mouse")
LEASE = ("keyboard", "mouse", "xb360")
PROFILE = "wDeck Pocket DS"
SYS_INPUT = Path("/sys/class/input")
DEV_INPUT = Path("/dev/input")
SYS_VIRTUAL = Path("/sys/devices/virtual/input")
SOURCE_NAMES = {"1C4F:0002": "AYANEO DEVICE", "4001:0428": "AYANEO Controller"}
EVDEV_TARGETS = {
    "xb360": ("Microsoft X-Box 360 pad", 0x045e, 0x028e),
    "keyboard": ("InputPlumber Keyboard", 0x1234, 0x5678),
}
YAML = """version: 1
kind: DeviceProfile
name: wDeck Pocket DS
description: wdeck-LEASE
target_devices: [xb360, keyboard, mouse]
mapping:
"""
for index, button in enumerate(["Guide", "QuickAccess", "LeftPaddle1", "RightPaddle1"]):
    YAML += f"""  - name: {button}
    source_event:
      gamepad:
        button: {button}
    target_events:
      - keyboard: KeyF{13+index}
"""

class Adapter:
    def __init__(self):
        import dbus
        self.dbus = dbus
        self.bus = dbus.SystemBus(private=True)
        daemon = self.bus.get_object("org.freedesktop.DBus", "/org/freedesktop/DBus", introspect=False)
        self.daemon = dbus.Interface(daemon, "org.freedesktop.DBus")
        self.owner = str(self.daemon.GetNameOwner(BUS, timeout=2))
        self.bus_id = str(self.daemon.GetId(timeout=2))
        self.obj = self.bus.get_object(self.owner, PATH, introspect=False)
        self.api = dbus.Interface(self.obj, COMPOSITE)
        self.props = dbus.Interface(self.obj, PROP)
    def read(self, key):
        return self.props.Get(COMPOSITE, key, timeout=2)
    def properties(self):
        return self.props.GetAll(COMPOSITE, timeout=2)
    def still_owns_bus(self):
        return str(self.daemon.GetNameOwner(BUS, timeout=2)) == self.owner
    def close(self):
        self.bus.close()
    def targets(self):
        return tuple(sorted(kind for kind, _ in self.target_descriptions(names=False)))
    def target_descriptions(self, names=True, paths=None):
        result = []
        paths = tuple(map(str, self.read("TargetDevices") if paths is None else paths))
        if len(paths) > 8 or len(set(paths)) != len(paths):
            raise RuntimeError("unexpected composite targets")
        for path in paths:
            if not re.fullmatch(r"/org/shadowblip/InputPlumber/devices/target/[a-z]+[0-9]+", path):
                raise RuntimeError("unexpected composite target path")
            obj = self.bus.get_object(self.owner, str(path), introspect=False)
            prop = self.dbus.Interface(obj, PROP)
            if names:
                values = prop.GetAll(TARGET, timeout=2)
                kind = str(values["DeviceType"])
                name = str(values["Name"]) if kind in EVDEV_TARGETS else None
            else:
                kind = str(prop.Get(TARGET, "DeviceType", timeout=2))
                name = None
            result.append((kind, name))
        return result
    def profile_yaml(self):
        return str(self.api.GetProfileYaml(timeout=2))
    def load(self, token):
        self.api.LoadProfileFromYaml(self.dbus.String(YAML.replace("wdeck-LEASE", "wdeck-" + token)), timeout=4)
    def revert(self):
        self.api.LoadProfilePath(self.dbus.String(DEFAULT), timeout=4)
    def set_targets(self, kinds):
        self.api.SetTargetDevices(self.dbus.Array(kinds, signature="s"), timeout=4)

def trusted(device):
    if str(device.read("Name")) != "AYANEO Pocket DS" or int(device.read("InterceptMode")) != 0:
        raise RuntimeError("unexpected device or intercept mode")

class OwnershipChanged(RuntimeError):
    pass

def device_identity(device, values, sys_class=Path("/sys/class"),
                    sys_platform=Path("/sys/devices/platform")):
    if str(values["Name"]) != "AYANEO Pocket DS" or int(values["InterceptMode"]) != 0:
        raise OwnershipChanged("Pocket DS composite or intercept mode changed")
    persistent = str(values["PersistentId"])
    if not re.fullmatch(r"[A-Za-z0-9_.:-]{1,200}", persistent):
        raise RuntimeError("missing Pocket DS persistent identity")
    paths = tuple(map(str, values["SourceDevicePaths"]))
    if len(paths) != 3 or len(set(paths)) != 3:
        raise RuntimeError("unexpected Pocket DS sources")
    evdev, hidraw = {}, []
    for path in paths:
        event = re.fullmatch(r"/dev/input/(event[0-9]+)", path)
        raw = re.fullmatch(r"/dev/(hidraw[0-9]+)", path)
        if event:
            node = (sys_class / "input" / event[1] / "device").resolve(strict=True)
            if not re.fullmatch(r"input[0-9]+", node.name) or node.parent.name != "input":
                raise RuntimeError("unexpected Pocket DS evdev ancestry")
            hid = node.parent.parent
        elif raw:
            hid = (sys_class / "hidraw" / raw[1] / "device").resolve(strict=True)
        else:
            raise RuntimeError("unexpected Pocket DS source path")
        identifier = re.fullmatch(r"0003:([0-9A-F]{4}:[0-9A-F]{4})\.[0-9A-F]+", hid.name)
        if identifier is None or not hid.is_relative_to(sys_platform):
            raise RuntimeError("unexpected Pocket DS USB source")
        hw = identifier[1]
        anchor = str(hid.with_name("0003:" + hw))
        if event:
            if hw not in SOURCE_NAMES or hw in evdev or (node / "name").read_text().rstrip("\r\n") != SOURCE_NAMES[hw]:
                raise RuntimeError("unexpected Pocket DS source name")
            evdev[hw] = anchor
        else:
            hidraw.append(anchor)
    if evdev.keys() != SOURCE_NAMES.keys() or hidraw != [evdev["4001:0428"]]:
        raise RuntimeError("incomplete Pocket DS built-in sources")
    sources = hashlib.sha256(json.dumps(evdev, sort_keys=True).encode()).hexdigest()
    return {"owner": str(device.owner), "bus": device.bus_id, "persistent": persistent, "sources": sources}

def demand_identity(device, values, lease):
    if str(device.owner) != lease["owner"] or device.bus_id != lease["bus"]:
        raise OwnershipChanged("InputPlumber owner changed")
    if device_identity(device, values) != {key: lease[key] for key in ("owner", "bus", "persistent", "sources")}:
        raise OwnershipChanged("Pocket DS source identity changed")

def profile_digest(device, values, lease):
    if str(values["ProfileName"]) != PROFILE or str(values["ProfilePath"]) != "":
        raise OwnershipChanged("controller profile changed")
    yaml = device.profile_yaml()
    if len(yaml) > 8_192 or f"description: wdeck-{lease['token']}" not in yaml.splitlines():
        raise OwnershipChanged("controller profile ownership changed")
    digest = hashlib.sha256(yaml.encode()).hexdigest()
    if lease["digest"] is not None and lease["digest"] != digest:
        raise OwnershipChanged("controller profile contents changed")
    return digest

def await_profile(device, lease):
    until = time.monotonic() + 2
    while time.monotonic() < until:
        values = device.properties()
        demand_identity(device, values, lease)
        if str(values["ProfileName"]) == PROFILE:
            return profile_digest(device, values, lease)
        if str(values["ProfileName"]) != "Default" or str(values["ProfilePath"]) != DEFAULT:
            raise OwnershipChanged("controller profile changed")
        time.sleep(0.08)
    raise RuntimeError("controller profile did not load")

def known(device):
    return str(device.read("ProfileName")) == "Default" and str(device.read("ProfilePath")) == DEFAULT

def settle(device, profile, targets):
    until = time.monotonic()+4
    while time.monotonic()<until:
        try:
            if str(device.read("ProfileName"))==profile and device.targets()==targets:
                return
        except Exception:
            pass
        time.sleep(.08)
    raise RuntimeError("controller configuration did not settle")

def evdev_targets(sys_input=SYS_INPUT, dev_input=DEV_INPUT, virtual_input=SYS_VIRTUAL):
    found = {kind: [] for kind in EVDEV_TARGETS}
    for link in sys_input.glob("event*"):
        if not re.fullmatch(r"event[0-9]+", link.name):
            continue
        try:
            target = link.resolve(strict=True)
            if not re.fullmatch(r"input[0-9]+/" + link.name, target.relative_to(virtual_input).as_posix()):
                continue
            device = target.parent
            name = (device / "name").read_text().rstrip("\r\n")
            kind = next((kind for kind, expected in EVDEV_TARGETS.items() if name == expected[0]), None)
            if kind is None:
                continue
            # Count matching names before accepting IDs. An ambiguous or
            # underspecified virtual node cannot stand in for this target.
            found[kind].append(None)
            identity = (name, int((device / "id/vendor").read_text(), 16),
                        int((device / "id/product").read_text(), 16))
            if identity != EVDEV_TARGETS[kind]:
                continue
            node = (dev_input / link.name).lstat()
            major, minor = (int(number) for number in (target / "dev").read_text().split(":"))
            if stat.S_ISCHR(node.st_mode) and node.st_rdev == os.makedev(major, minor):
                found[kind][-1] = (link.name, str(target), node.st_dev, node.st_ino, node.st_rdev)
        except (OSError, ValueError):
            continue
    return found

def unique_nodes(found):
    return all(len(found[kind]) == 1 and found[kind][0] is not None for kind in EVDEV_TARGETS)

def format_targets(found):
    return "".join(f"{kind} {' '.join(map(str, nodes[0]))}\n"
                   for kind, nodes in sorted(found.items()))

def expected_targets(device, paths=None):
    expected = sorted((kind, EVDEV_TARGETS[kind][0] if kind in EVDEV_TARGETS else None)
                      for kind in LEASE)
    descriptions = device.target_descriptions() if paths is None else device.target_descriptions(paths=paths)
    return sorted(descriptions) == expected

def match_targets(device, before, scan=evdev_targets, wait=3):
    until = time.monotonic() + wait
    while time.monotonic() < until:
        found = scan()
        if unique_nodes(found) and found["xb360"][0] not in before["xb360"]:
            trusted(device)
            if (str(device.read("ProfileName")) == PROFILE
                    and expected_targets(device)
                    and found == scan()):
                return format_targets(found)
        time.sleep(0.08)
    raise RuntimeError("cannot identify unique Pocket DS controller targets")

def publish(path, contents, *, replace=False):
    fd, stage = tempfile.mkstemp(prefix=f".{path.name}-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            output.write(contents)
            output.flush()
            os.fsync(output.fileno())
        if replace:
            os.replace(stage, path)
        else:
            os.link(stage, path, follow_symlinks=False)
    finally:
        Path(stage).unlink(missing_ok=True)

def read_private(path, maximum):
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC)
    with os.fdopen(fd, "rb") as source:
        meta = os.fstat(source.fileno())
        if (not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.getuid()
                or meta.st_mode & 0o077 or meta.st_size > maximum):
            raise RuntimeError("unsafe controller state file")
        contents = source.read(maximum + 1)
    if len(contents) > maximum:
        raise RuntimeError("oversize controller state file")
    return contents.decode()

def read_lease(journal):
    try:
        lease = json.loads(read_private(journal, 2_048))
    except FileNotFoundError:
        return None
    if isinstance(lease, dict) and lease.get("v") == 1:
        return lease
    if (not isinstance(lease, dict) or lease.get("v") != 2
            or set(lease) != {"v", "owner", "bus", "persistent", "sources", "token", "digest", "restoring"}
            or not isinstance(lease["owner"], str) or not isinstance(lease["persistent"], str)
            or not isinstance(lease["bus"], str) or not isinstance(lease["sources"], str)
            or not isinstance(lease["token"], str)
            or not re.fullmatch(r"[0-9a-f]{32}", lease["token"])
            or type(lease["restoring"]) is not bool
            or (lease["digest"] is not None and not isinstance(lease["digest"], str))):
        raise RuntimeError("invalid controller lease")
    return lease

@contextmanager
def controller_lock(root):
    fd = os.open(root / "controller.lock",
                 os.O_RDWR | os.O_CREAT | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    try:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
            raise RuntimeError("unsafe controller lock")
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)

def prepare(device, journal, targets):
    restore(device, journal)
    if not known(device) or device.targets() != ORIGINAL:
        raise RuntimeError("original controller settings changed")
    lease = {"v": 2, **device_identity(device, device.properties()), "token": uuid.uuid4().hex,
             "digest": None, "restoring": False}
    before = evdev_targets()
    publish(journal, json.dumps(lease))
    device.load(lease["token"])
    time.sleep(0.25)
    lease["digest"] = await_profile(device, lease)
    publish(journal, json.dumps(lease), replace=True)
    if device.targets() != LEASE:
        device.set_targets(LEASE)
    settle(device, PROFILE, LEASE)
    manifest = match_targets(device, before)
    values = device.properties()
    demand_identity(device, values, lease)
    profile_digest(device, values, lease)
    if not device.still_owns_bus():
        raise OwnershipChanged("InputPlumber owner changed")
    publish(targets, manifest, replace=True)
    print("wDeck controller prepared", flush=True)

def restore(device, journal):
    lease = read_lease(journal)
    if lease is None:
        return
    trusted(device)
    if known(device) and device.targets() == ORIGINAL:
        journal.unlink()
        return
    if lease["v"] != 2:
        raise OwnershipChanged("previous controller lease has no verified profile")
    values = device.properties()
    demand_identity(device, values, lease)
    if not device.still_owns_bus():
        raise OwnershipChanged("InputPlumber owner changed")
    if str(values["ProfileName"]) == PROFILE:
        profile_digest(device, values, lease)
        if device.targets() not in (ORIGINAL, LEASE):
            raise OwnershipChanged("composite targets changed")
        lease["restoring"] = True
        publish(journal, json.dumps(lease), replace=True)
        device.revert()
        time.sleep(0.25)
    elif not lease["restoring"]:
        raise OwnershipChanged("controller profile changed")
    if not known(device) or device.targets() not in (ORIGINAL, LEASE):
        raise OwnershipChanged("original controller configuration could not be confirmed")
    if device.targets() == LEASE:
        device.set_targets(ORIGINAL)
    settle(device, "Default", ORIGINAL)
    journal.unlink()
    print("wDeck controller restored", flush=True)

def manifest_current(targets, sys_input=SYS_INPUT, dev_input=DEV_INPUT, virtual_input=SYS_VIRTUAL):
    try:
        entries = read_private(targets, 512).splitlines()
        kinds = set()
        events = set()
        for entry in entries:
            kind, event, sys_event, *identity = entry.split()
            if (kind not in EVDEV_TARGETS or kind in kinds or event in events
                    or not re.fullmatch(r"event[0-9]+", event) or len(identity) != 3):
                return False
            node = (dev_input / event).lstat()
            identity = tuple(map(int, identity))
            actual = (sys_input / event).resolve(strict=True)
            if (not stat.S_ISCHR(node.st_mode) or identity != (node.st_dev, node.st_ino, node.st_rdev)
                    or actual != Path(sys_event)
                    or not re.fullmatch(r"input[0-9]+/" + event, actual.relative_to(virtual_input).as_posix())):
                return False
            kinds.add(kind)
            events.add(event)
        return kinds == EVDEV_TARGETS.keys()
    except (OSError, RuntimeError, ValueError):
        return False

def refresh_targets(journal, targets, lease, alive, adapter=Adapter, scan=evdev_targets):
    with controller_lock(journal.parent):
        if not alive() or read_lease(journal) != lease:
            return None
        device = None
        try:
            device = adapter()
            if str(device.owner) != lease["owner"] or device.bus_id != lease["bus"]:
                raise OwnershipChanged("InputPlumber owner changed")
            values = device.properties()
            demand_identity(device, values, lease)
            profile_digest(device, values, lease)
            found = scan()
            if not unique_nodes(found):
                return False
            paths = sorted(map(str, values["TargetDevices"]))
            if not expected_targets(device, paths):
                return False
            current = device.properties()
            demand_identity(device, current, lease)
            profile_digest(device, current, lease)
            if not device.still_owns_bus():
                raise OwnershipChanged("InputPlumber owner changed")
            if found != scan() or paths != sorted(map(str, current["TargetDevices"])):
                return False
        except OwnershipChanged:
            if alive():
                targets.unlink(missing_ok=True)
            print("wDeck controller refresh stopped because the leased controller changed", file=sys.stderr)
            return None
        finally:
            if device is not None:
                device.close()
        if not alive():
            return None
        publish(targets, format_targets(found), replace=True)
        print("wDeck controller targets refreshed", flush=True)
        return True

def input_watch(directory):
    # inotify_change events need no udev subprocess. Parent death is handled
    # by a separate pidfd and wins over a queued input event.
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "input watch unavailable")
    # IN_ATTRIB | IN_MOVED_FROM | IN_MOVED_TO | IN_CREATE | IN_DELETE |
    # IN_DELETE_SELF | IN_MOVE_SELF
    if libc.inotify_add_watch(fd, os.fsencode(directory), 0x0FC4) < 0:
        error = ctypes.get_errno()
        os.close(fd)
        raise OSError(error, "input watch unavailable")
    return fd

def watch_lost(fd):
    header = struct.Struct("=iIII")
    try:
        events = os.read(fd, 16_384)
    except BlockingIOError:
        return False
    offset = 0
    while offset < len(events):
        _, mask, _, name_length = header.unpack_from(events, offset)
        if mask & 0x8C00:  # IN_IGNORED | IN_DELETE_SELF | IN_MOVE_SELF
            return True
        offset += header.size + name_length
    return not events

def watch_loop(parent_fd, input_fd, current, refresh):
    retry = time.monotonic()
    expires = None
    with selectors.DefaultSelector() as poll:
        poll.register(parent_fd, selectors.EVENT_READ, "parent")
        poll.register(input_fd, selectors.EVENT_READ, "input")
        while True:
            interval = None if retry is None else max(0.0, retry - time.monotonic())
            ready = {key.data for key, _ in poll.select(interval)}
            if "parent" in ready:
                return
            now = time.monotonic()
            if "input" in ready:
                if watch_lost(input_fd):
                    return
                if retry is None:
                    retry = now + 0.18
            if retry is None or now < retry:
                continue
            if current():
                retry, expires = None, None
                continue
            if expires is None:
                expires = now + 9
            try:
                outcome = refresh()
            except Exception:
                outcome = False
            if outcome is None:
                return
            if outcome:
                retry, expires = None, None
                continue
            retry = time.monotonic() + 0.7
            if retry > expires:
                retry, expires = None, None

def watch(parent, journal, targets):
    def alive():
        return os.getppid() == parent

    if parent <= 1 or not alive():
        raise RuntimeError("controller watch requires its direct supervisor")
    lease = read_lease(journal)
    if lease is None or lease["v"] != 2 or lease["restoring"] or lease["digest"] is None:
        raise RuntimeError("controller watch requires a prepared lease")
    parent_fd = os.pidfd_open(parent)
    try:
        input_fd = input_watch(DEV_INPUT)
        try:
            watch_loop(parent_fd, input_fd, lambda: manifest_current(targets),
                       lambda: refresh_targets(journal, targets, lease, alive))
        finally:
            os.close(input_fd)
    finally:
        os.close(parent_fd)

def main():
    mode = sys.argv[1]
    if mode == "check" and len(sys.argv) == 2:
        device = Adapter()
        trusted(device)
        if not known(device) or device.targets() != ORIGINAL:
            raise RuntimeError("stock target or profile mismatch")
        print("Pocket DS stock controller verified")
        return
    root = Path(os.environ["XDG_RUNTIME_DIR"]) / "wdeck"
    meta = root.lstat()
    if not root.is_absolute() or not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid() or meta.st_mode & 0o077:
        raise RuntimeError("missing private session directory")
    journal = root / "controller.json"
    targets = root / "controller-targets"
    managed = os.environ.get("WDECK_MANAGED") == "1"
    if mode == "watch" and managed and len(sys.argv) == 3:
        watch(int(sys.argv[2]), journal, targets)
        return
    if len(sys.argv) != 2 or (mode != "restore" and not (mode == "prepare" and managed)):
        raise RuntimeError("invalid controller operation")
    with controller_lock(root):
        targets.unlink(missing_ok=True)
        device = Adapter()
        if mode == "prepare":
            prepare(device, journal, targets)
        else:
            restore(device, journal)

if __name__=="__main__":
    os.umask(0o077)
    try:
        main()
    except Exception as exc:
        print("Controller setup:",str(exc) if type(exc) is RuntimeError else type(exc).__name__,file=sys.stderr)
        sys.exit(1)
