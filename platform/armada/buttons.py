#!/usr/bin/env python3
"""Translate verified handheld chassis evdev events to wDeck requests."""

import argparse
import ctypes
import errno
import fcntl
import json
import os
import re
import selectors
import stat
import subprocess
import struct
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parent))
import handheld


EV_SYN, EV_KEY, EV_SW = 0, 1, 5
SYN_REPORT, SYN_DROPPED = 0, 3
KEY_VOLUMEDOWN, KEY_VOLUMEUP, KEY_POWER = 114, 115, 116
SW_LID = 0
INPUT_EVENT = struct.Struct("@llHHi")
INPUT_MASK = struct.Struct("=IIQ")
WORD_BYTES = struct.calcsize("@L")
WORD_BITS = WORD_BYTES * 8
RETRY_SECONDS = 3.0
LONG_SECONDS = 1.0
VOLUME_DELAY_SECONDS = 0.36
VOLUME_REPEAT_SECONDS = 0.12
RESUME_GUARD_SECONDS = 1.0
SUSPEND_DELTA_SECONDS = 0.02


@dataclass(frozen=True)
class Source:
    name: str
    bus: int
    event_type: int
    code: int
    action: bytes


POWER = Source("pmic_pwrkey", 0, EV_KEY, KEY_POWER, b"power-up\n")
LID = Source("gpio-keys-lid", 0x19, EV_SW, SW_LID, b"lid-close\n")
VOLUME_UP = Source("gpio-keys", 0x19, EV_KEY, KEY_VOLUMEUP, b"volume-up\n")
VOLUME_DOWN = Source("pmic_resin", 0, EV_KEY, KEY_VOLUMEDOWN, b"volume-down\n")


@dataclass(frozen=True)
class Node:
    path: Path
    sys_path: Path
    dev: int
    inode: int


class LinuxDevices:
    directory = Path("/dev/input")
    sys_input = Path("/sys/class/input")
    sys_platform = Path("/sys/devices/platform")

    def scan(self, wanted):
        by_name = {source.name: source for source in wanted}
        matches = {}
        ambiguous = set()
        for link in self.sys_input.glob("event*"):
            if not re.fullmatch(r"event[0-9]+", link.name):
                continue
            try:
                sys_path = link.resolve(strict=True)
                if not sys_path.is_relative_to(self.sys_platform):
                    continue
                device = sys_path.parent
                source = by_name.get((device / "name").read_text().strip())
                if source is None or int((device / "id/bustype").read_text(), 16) != source.bus:
                    continue
                capability = "key" if source.event_type == EV_KEY else "sw"
                words = (device / "capabilities" / capability).read_text().split()
                word, bit = divmod(source.code, WORD_BITS)
                if word >= len(words) or not int(words[-word - 1], 16) & (1 << bit):
                    continue
                major, minor = (int(number) for number in (sys_path / "dev").read_text().split(":"))
                path = self.directory / link.name
                dev = os.makedev(major, minor)
                info = path.lstat()
                if not stat.S_ISCHR(info.st_mode) or info.st_rdev != dev:
                    continue
                if source in matches:
                    ambiguous.add(source)
                matches[source] = Node(path, sys_path, dev, info.st_ino)
            except (OSError, ValueError):
                continue
        return {source: node for source, node in matches.items() if source not in ambiguous}

    def open(self, source, node):
        stage = "open"
        fd = None
        try:
            fd = os.open(node.path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW)
            stage = "identity"
            info = os.fstat(fd)
            if not stat.S_ISCHR(info.st_mode) or (info.st_rdev, info.st_ino) != (node.dev, node.inode):
                raise OSError(errno.ENODEV, "evdev node replaced")
            name = bytearray(64)
            fcntl.ioctl(fd, ioctl_code(2, 0x06, len(name)), name)
            identity = bytearray(8)
            fcntl.ioctl(fd, ioctl_code(2, 0x02, len(identity)), identity)
            exact_name = bytes(name).split(b"\0", 1)[0] == source.name.encode()
            exact_bus = struct.unpack("=4H", identity)[0] == source.bus
            if not (exact_name and exact_bus):
                raise OSError(errno.ENODEV, "evdev identity changed")
            # Set both the permitted code and permitted type on this reader only.
            stage = "event code mask"
            set_mask(fd, source.event_type, source.code)
            stage = "event type mask"
            set_mask(fd, EV_SYN, source.event_type)
            stage = "event clock"
            fcntl.ioctl(fd, ioctl_code(1, 0xA0, 4), struct.pack("=i", time.CLOCK_BOOTTIME))
            stage = "state snapshot"
            return fd, snapshot(fd, source)
        except OSError as error:
            if fd is not None:
                os.close(fd)
            raise OSError(error.errno, f"{stage}: {error.strerror or error}") from error
        except BaseException:
            if fd is not None:
                os.close(fd)
            raise


def ioctl_code(direction, number, size):
    return (direction << 30) | (size << 16) | (ord("E") << 8) | number


def set_mask(fd, event_type, code):
    # Linux requires codes_size to be a multiple of sizeof(unsigned long).
    size = (code // WORD_BITS + 1) * WORD_BYTES
    bits = (1 << code).to_bytes(size, sys.byteorder)
    buffer = ctypes.create_string_buffer(bits, len(bits))
    request = INPUT_MASK.pack(event_type, len(bits), ctypes.addressof(buffer))
    fcntl.ioctl(fd, ioctl_code(1, 0x93, len(request)), request)


def snapshot(fd, source):
    # EVIOCGKEY/EVIOCGSW also remove already queued events of the queried type.
    bits = bytearray((source.code // WORD_BITS + 1) * WORD_BYTES)
    number = 0x18 if source.event_type == EV_KEY else 0x1B
    fcntl.ioctl(fd, ioctl_code(2, number, len(bits)), bits)
    return bool(int.from_bytes(bits, sys.byteorder) & (1 << source.code))


def boottime():
    return time.clock_gettime(time.CLOCK_BOOTTIME)


def suspend_delta():
    # Preemption between the reads can only lower a sample.
    return max(boottime() - time.monotonic() for _ in range(3))


class Buttons:
    def __init__(self, emit, *, require_lid=True, clock=None):
        self.emit = emit
        self.clock = clock
        self.require_lid = require_lid
        self.states = {}
        self.power_deadline = None
        self.volume = None
        self.volume_deadline = None
        self.volume_since = 0.0
        self.lid_changed_at = 0.0
        self.resume_until = 0.0

    def replace(self, source, state=None):
        if state is None and source in (VOLUME_UP, VOLUME_DOWN) and source in self.states:
            self.stop_volume(lost=True)
        if state is None:
            self.states.pop(source, None)
        else:
            self.states[source] = state
        if source in (POWER, LID):
            self.cancel_power()

    def resumed(self, now):
        self.cancel_power()
        if VOLUME_UP in self.states or VOLUME_DOWN in self.states:
            self.stop_volume(lost=True)
        self.volume_since = now
        self.resume_until = now + RESUME_GUARD_SECONDS

    def stop_volume(self, *, lost=False):
        if self.volume is not None or lost:
            self.volume = self.volume_deadline = None
            self.emit(b"volume-lost\n" if lost else b"volume-stop\n")

    def cancel_power(self):
        if self.power_deadline is not None:
            self.power_deadline = None
            self.emit(b"power-cancel\n")

    def tick(self, now):
        if self.power_deadline is not None and now >= self.power_deadline:
            self.power_deadline = None
            self.emit(b"power-menu\n")
        if self.volume_deadline is not None and now >= self.volume_deadline:
            self.volume_deadline = now + VOLUME_REPEAT_SECONDS
            self.emit(b"volume-repeat %d\n" % int(now * 1_000_000))

    def event(self, source, value, event_us):
        if source not in self.states:
            return
        when = event_us / 1_000_000
        previous = self.states[source]
        if value in (0, 1):
            self.states[source] = bool(value)
            if previous == bool(value):
                return
        else:
            # EV_KEY autorepeat varies by driver. One timer owns both keys.
            return
        if source == LID:
            self.lid_changed_at = when
            self.cancel_power()
            if value:
                self.stop_volume()
            if value and when >= self.resume_until:
                self.emit(source.action)
        elif source == POWER:
            if value:
                lid_open = not self.require_lid or self.states.get(LID) is False
                if lid_open and when >= max(self.resume_until, self.lid_changed_at):
                    self.power_deadline = when + LONG_SECONDS
                    self.emit(f"power-down {event_us}\n".encode("ascii"))
            elif self.power_deadline is not None:
                action = b"power-menu\n" if when >= self.power_deadline else source.action
                self.power_deadline = None
                self.emit(action)
        elif value == 0:
            if self.volume == source:
                self.stop_volume()
        elif when >= self.volume_since:
            # A newer press takes over. Releasing it never resumes a previous
            # direction. A buffered press cannot spend its delay in the queue.
            self.volume = source
            now = max(when, self.clock()) if self.clock else when
            self.volume_deadline = now + VOLUME_DELAY_SECONDS
            self.emit(b"%s %d\n" % (source.action.rstrip(), event_us))


class EvdevStream:
    def __init__(self, source, fd, node):
        self.source = source
        self.fd = fd
        self.node = node
        self.desynced = False

    def consume(self, buttons, volume=None):
        try:
            data = os.read(self.fd, INPUT_EVENT.size * 128)
        except BlockingIOError:
            return
        if not data or len(data) % INPUT_EVENT.size:
            raise OSError(errno.ENODEV, "evdev stream ended")
        for seconds, micros, event_type, code, value in INPUT_EVENT.iter_unpack(data):
            if event_type == EV_SYN:
                if code == SYN_DROPPED:
                    if volume:
                        volume[:] = [item for item in volume if item[1] != self.source]
                    buttons.replace(self.source)
                    self.desynced = True
                elif code == SYN_REPORT and self.desynced:
                    buttons.replace(self.source, snapshot(self.fd, self.source))
                    self.desynced = False
                    # The snapshot also covers changes in the rest of this read.
                    break
            elif not self.desynced and (event_type, code) == (self.source.event_type, self.source.code):
                when = seconds * 1_000_000 + micros
                if volume is not None and self.source in (VOLUME_UP, VOLUME_DOWN):
                    volume.append((when, self.source, value))
                else:
                    buttons.event(self.source, value, when)


IN_ATTRIB, IN_MOVED_FROM, IN_MOVED_TO = 0x00000004, 0x00000040, 0x00000080
IN_CREATE, IN_DELETE = 0x00000100, 0x00000200
IN_DELETE_SELF, IN_MOVE_SELF, IN_IGNORED = 0x00000400, 0x00000800, 0x00008000
WATCH_MASK = IN_ATTRIB | IN_MOVED_FROM | IN_MOVED_TO | IN_CREATE | IN_DELETE | IN_DELETE_SELF | IN_MOVE_SELF
WATCH_INVALID = IN_DELETE_SELF | IN_MOVE_SELF | IN_IGNORED
WATCH_EVENT = struct.Struct("=iIII")


def watch_input(directory):
    libc = ctypes.CDLL(None, use_errno=True)
    fd = libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    if fd < 0:
        raise OSError(ctypes.get_errno(), "inotify_init1")
    if libc.inotify_add_watch(fd, os.fsencode(directory), WATCH_MASK) < 0:
        error = ctypes.get_errno()
        os.close(fd)
        raise OSError(error, "inotify_add_watch")
    return fd


def watch_invalid(fd):
    data = os.read(fd, 4096)
    offset = 0
    while offset < len(data):
        _, mask, _, name_size = WATCH_EVENT.unpack_from(data, offset)
        if mask & WATCH_INVALID:
            return True
        offset += WATCH_EVENT.size + name_size
    return False


class Bridge:
    def __init__(self, devices, wanted, emit, clock=boottime, sleep_delta=suspend_delta,
                 power_handoff=False, *, power_sources=(POWER, LID)):
        self.devices = devices
        self.wanted = wanted
        self.buttons = Buttons(emit, require_lid=LID in power_sources, clock=clock)
        self.clock = clock
        self.sleep_delta = sleep_delta
        self.delta = sleep_delta()
        self.streams = {}
        self.watch = None
        self.retry_at = None
        self.handoff_sources = power_sources if power_handoff else ()

    def check_handoff(self):
        for source in self.handoff_sources:
            if source not in self.streams:
                raise HandoffLost(f"{source.name} input disappeared")

    def close_stream(self, selector, source):
        stream = self.streams.pop(source)
        selector.unregister(stream.fd)
        os.close(stream.fd)
        self.buttons.replace(source)

    def close_watch(self, selector):
        selector.unregister(self.watch)
        os.close(self.watch)
        self.watch = None

    def scan(self, selector):
        if self.watch is None:
            try:
                self.watch = watch_input(self.devices.directory)
                selector.register(self.watch, selectors.EVENT_READ, "watch")
            except OSError:
                if self.watch is not None:
                    os.close(self.watch)
                    self.watch = None
        candidates = self.devices.scan(self.wanted)
        for source, stream in list(self.streams.items()):
            if candidates.get(source) != stream.node:
                self.close_stream(selector, source)
        for source, node in candidates.items():
            if source not in self.streams:
                try:
                    fd, initial = self.devices.open(source, node)
                except OSError:
                    continue
                stream = EvdevStream(source, fd, node)
                try:
                    selector.register(fd, selectors.EVENT_READ, stream)
                except OSError:
                    os.close(fd)
                    continue
                self.streams[source] = stream
                self.buttons.replace(source, initial)
        self.retry_at = None
        if self.watch is None or len(self.streams) != len(self.wanted):
            self.retry_at = self.clock() + RETRY_SECONDS
        self.check_handoff()

    def run(self, input_fd, parent_fd):
        with selectors.DefaultSelector() as selector:
            selector.register(input_fd, selectors.EVENT_READ, "stdin")
            selector.register(parent_fd, selectors.EVENT_READ, "parent")
            try:
                self.scan(selector)
                if self.handoff_sources:
                    self.buttons.emit(b"power-ready\n")
                try:
                    self.loop(selector, input_fd)
                finally:
                    # Lease recovery may wait for the vendor service.
                    if self.handoff_sources:
                        self.buttons.emit(b"power-lost\n")
            finally:
                for source in list(self.streams):
                    self.close_stream(selector, source)
                if self.watch is not None:
                    self.close_watch(selector)

    def loop(self, selector, input_fd):
        while True:
            deadlines = [at for at in (self.retry_at, self.buttons.power_deadline,
                                        self.buttons.volume_deadline) if at is not None]
            timeout = max(0, min(deadlines) - self.clock()) if deadlines else None
            ready = [key.data for key, _ in selector.select(timeout)]
            if "parent" in ready:
                return
            if "stdin" in ready:
                # The parent holds this pipe open and does not write to it.
                if not os.read(input_fd, 4096):
                    return
            now = self.clock()
            delta = self.sleep_delta()
            if delta - self.delta >= SUSPEND_DELTA_SECONDS:
                self.buttons.resumed(now)
                self.delta = delta
            if "watch" in ready:
                if watch_invalid(self.watch):
                    self.close_watch(selector)
                self.scan(selector)
            elif self.retry_at is not None and now >= self.retry_at:
                self.scan(selector)
            # A close or disappearance of the lid wins over a queued power action.
            streams = [event for event in ready if isinstance(event, EvdevStream)]
            volume = []
            for stream in sorted(streams, key=lambda stream: stream.source != LID):
                if self.streams.get(stream.source) is not stream:
                    continue
                try:
                    stream.consume(self.buttons, volume)
                except OutputClosed:
                    raise
                except OSError:
                    self.close_stream(selector, stream.source)
                    self.check_handoff()
                    self.retry_at = self.clock() + RETRY_SECONDS
            # The two volume keys use different fds. Process rapid alternations
            # in event order, not in selector or per-fd read order.
            for when, source, value in sorted(volume, key=lambda item: item[0]):
                self.buttons.event(source, value, when)
            now = self.clock()
            deadline = self.buttons.volume_deadline
            # A release or invalidation may already be in a second read or
            # have arrived during discovery. Drain it before issuing a step.
            if deadline is not None and now >= deadline and selector.select(0):
                continue
            self.buttons.tick(now)


class OutputClosed(Exception):
    pass


class HandoffLost(Exception):
    pass


def emit_request(action):
    try:
        if os.write(sys.stdout.fileno(), action) != len(action):
            raise OutputClosed("incomplete request pipe write")
    except OSError as error:
        raise OutputClosed("request pipe unavailable") from error


def probe(devices, wanted):
    nodes = devices.scan(wanted)
    status = 0
    for source in wanted:
        if source not in nodes:
            print(f"wDeck chassis buttons: {source.name}: discovery: no unique matching device", file=sys.stderr)
            status = 2
            continue
        try:
            fd, _ = devices.open(source, nodes[source])
        except OSError as error:
            print(f"wDeck chassis buttons: {source.name}: {error}", file=sys.stderr)
            status = 2
            continue
        os.close(fd)
    return status


class PowerLease:
    """Keep the low-level inhibitor across the entire hand-off."""
    unit = "armada-powerbuttond.service"

    def __init__(self, root=None, *, require_lid=True):
        self.fd = None
        self.lock_fd = None
        self.record = None
        self.require_lid = require_lid
        self.root = root if root is not None else Path(os.environ.get("XDG_RUNTIME_DIR", "/nonexistent")) / "wdeck"
        self.marker = self.root / "power.lease"

    def lock(self, wait=0):
        info = self.root.lstat()
        if not self.root.is_absolute() or not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise RuntimeError("unsafe session state directory")
        fd = os.open(self.root / "power.lock", os.O_CREAT | os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
                raise RuntimeError("unsafe power lock")
            until = time.monotonic() + wait
            while True:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() >= until:
                        raise
                    time.sleep(0.05)
        except BaseException:
            os.close(fd)
            raise
        self.lock_fd = fd

    def systemctl(self, *args):
        # Keep the lock in the bounded command even if this Python process is
        # killed. A pending stop must complete before anyone attempts a start.
        return subprocess.run(
            ["/usr/bin/timeout", "--foreground", "--kill-after=1s", "3s",
             "/usr/bin/systemctl", "--user", *args, self.unit],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            pass_fds=(self.lock_fd,),
        )

    def state(self):
        result = self.systemctl("show", "--property=ActiveState", "--value")
        return result.stdout.strip().decode("ascii") if result.returncode == 0 else None

    def read_marker(self, legacy=False):
        try:
            fd = os.open(self.marker, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        except FileNotFoundError:
            return None
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077 or info.st_size > 256:
                raise RuntimeError("unsafe power lease")
            data = stream.read(257)
        if legacy and data == b"active\n":
            return "legacy"
        record = json.loads(data)
        if (type(record) is not dict or set(record) != {"v", "pid", "start"}
                or record["v"] != 1 or type(record["pid"]) is not int or record["pid"] <= 1
                or type(record["start"]) is not int or record["start"] <= 0):
            raise RuntimeError("invalid power lease")
        return record

    def write_marker(self):
        record = {"v": 1, "pid": os.getpid(), "start": process_start(os.getpid())}
        if record["start"] is None:
            raise RuntimeError("unknown power lease owner")
        fd, temporary = tempfile.mkstemp(prefix=".power-", dir=self.root)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as stream:
                json.dump(record, stream)
                stream.flush()
                os.fsync(stream.fileno())
            os.link(temporary, self.marker, follow_symlinks=False)
            self.record = record
        finally:
            os.unlink(temporary)

    def stop(self, owner_alive):
        import dbus
        bus = dbus.SystemBus()
        obj = bus.get_object("org.freedesktop.login1", "/org/freedesktop/login1", introspect=False)
        inhibitors = "handle-power-key:handle-suspend-key"
        reason = "Power button"
        if self.require_lid:
            inhibitors += ":handle-lid-switch"
            reason = "Power button and lid switch"
        self.fd = dbus.Interface(obj, "org.freedesktop.login1.Manager").Inhibit(
            inhibitors, "wDeck", reason, "block", timeout=4).take()
        if not owner_alive():
            return False
        self.write_marker()
        return self.systemctl("stop").returncode == 0 and self.state() == "inactive"

    def acquire(self, owner_alive):
        self.lock()
        if (not owner_alive() or self.read_marker() is not None or self.state() != "active"
                or not self.stop(owner_alive)):
            return False
        inputs = "power and lid" if self.require_lid else "power"
        print(f"wDeck: {inputs} acquired", file=sys.stderr)
        return True

    def restore(self, record, legacy=False):
        if record is None:
            return True
        if self.read_marker(legacy) != record:
            return False
        # Starting the unit synchronously also replaces a pending stop job.
        if self.systemctl("start").returncode != 0 or self.state() != "active":
            return False
        self.marker.unlink()
        return True

    def recover(self, legacy=False):
        self.lock(wait=5)
        record = self.read_marker(legacy)
        if isinstance(record, dict) and process_start(record["pid"]) == record["start"]:
            return False
        return self.restore(record, legacy)

    def close(self):
        try:
            return self.restore(self.record)
        finally:
            self.record = None
            if self.fd is not None:
                os.close(self.fd)
                self.fd = None
            if self.lock_fd is not None:
                os.close(self.lock_fd)
                self.lock_fd = None


def process_start(pid):
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
        if fields[0] != "Z":
            return int(fields[19])
    except (OSError, IndexError, ValueError):
        pass
    return None

def main():
    parser = argparse.ArgumentParser(description=__doc__, add_help=False)
    parser.add_argument("-h", "--help", action="store_true", help="show this help on stderr")
    parser.add_argument("--power", action="store_true", help="listen for power and supported lid requests")
    parser.add_argument("--volume", action="store_true", help="listen for volume requests")
    parser.add_argument("--lease", action="store_true", help="hand over vendor events while running")
    parser.add_argument("--recover-lease", action="store_true", help="restore an abandoned power handoff")
    parser.add_argument("--legacy-lease", action="store_true", help="permit recovery of the previous marker format")
    parser.add_argument("--probe", action="store_true", help="return 2 if selected sources are unavailable")
    parser.add_argument("--parent-pid", type=int, help="PID of the direct managing process")
    args = parser.parse_args()
    if args.help:
        parser.print_help(sys.stderr)
        return 0
    if args.recover_lease:
        if os.environ.get("WDECK_MANAGED") != "1":
            return 2
        lease = PowerLease()
        try:
            return 0 if lease.recover(args.legacy_lease) else 1
        finally:
            lease.close()
    if not (args.power or args.volume or args.probe):
        return 0
    if not (args.power or args.volume) or os.environ.get("WDECK_MANAGED") != "1":
        return 2
    if not args.probe:
        if args.parent_pid is None or args.parent_pid <= 1 or os.getppid() != args.parent_pid:
            return 2
        if not all(stat.S_ISFIFO(os.fstat(stream.fileno()).st_mode) for stream in (sys.stdin, sys.stdout)):
            return 2
    try:
        device = handheld.detect()
    except (OSError, UnicodeError, RuntimeError) as error:
        print(f"wDeck chassis buttons: cannot identify the handheld: {error}", file=sys.stderr)
        return 2
    power_sources = (POWER, LID) if device.lid else (POWER,)
    volume_sources = (VOLUME_UP, VOLUME_DOWN) if args.volume else ()
    enabled = (power_sources if args.power else ()) + volume_sources
    devices = LinuxDevices()
    if args.probe:
        return probe(devices, enabled)
    parent_fd = os.pidfd_open(args.parent_pid)
    lease = PowerLease(require_lid=device.lid)
    def owner_alive():
        return os.getppid() == args.parent_pid

    try:
        handoff = False
        if args.lease and args.power:
            try:
                handoff = probe(devices, power_sources) == 0 and lease.acquire(owner_alive)
            except Exception as error:
                print("wDeck: power handoff failed", type(error).__name__, file=sys.stderr)
            if not handoff:
                if not lease.close():
                    return 1
                emit_request(b"stock-power\n")
                enabled = volume_sources
                if not enabled:
                    return 2
        if owner_alive():
            os.set_blocking(sys.stdout.fileno(), False)
            Bridge(devices, enabled, emit_request, power_handoff=handoff,
                   power_sources=power_sources).run(sys.stdin.fileno(), parent_fd)
    finally:
        os.close(parent_fd)
        restored = lease.close()
    if not restored:
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, ValueError, OutputClosed, HandoffLost) as error:
        print("wDeck chassis buttons failed:", type(error).__name__, file=sys.stderr)
        sys.exit(1)
