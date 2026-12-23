#!/usr/bin/env python3
"""Translate verified Pocket DS chassis evdev events to wDeck requests."""

import argparse
import ctypes
import errno
import fcntl
import os
import re
import selectors
import stat
import subprocess
import struct
import sys
import time
from dataclasses import dataclass
from pathlib import Path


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


POWER = Source("pmic_pwrkey", 0, EV_KEY, KEY_POWER, b"suspend\n")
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
    def __init__(self, emit):
        self.emit = emit
        self.states = {}
        self.power_deadline = None
        self.repeat_at = {}
        self.lid_changed_at = 0.0
        self.resume_until = 0.0

    def replace(self, source, state=None):
        if state is None:
            self.states.pop(source, None)
        else:
            self.states[source] = state
        if source in (POWER, LID):
            self.power_deadline = None
        self.repeat_at.pop(source, None)

    def resumed(self, now):
        self.power_deadline = None
        self.resume_until = now + RESUME_GUARD_SECONDS

    def tick(self, now):
        if self.power_deadline is not None and now >= self.power_deadline:
            self.power_deadline = None
            self.emit(b"power-menu\n")

    def event(self, source, value, when):
        if source not in self.states:
            return
        previous = self.states[source]
        if value in (0, 1):
            self.states[source] = bool(value)
            if previous == bool(value):
                return
        elif value != 2 or source in (POWER, LID):
            return
        if source == LID:
            self.lid_changed_at = when
            if value and when >= self.resume_until:
                self.emit(source.action)
            self.power_deadline = None
        elif source == POWER:
            if value:
                if self.states.get(LID) is False and when >= max(self.resume_until, self.lid_changed_at):
                    self.power_deadline = when + LONG_SECONDS
            elif self.power_deadline is not None:
                self.emit(b"power-menu\n" if when >= self.power_deadline else source.action)
                self.power_deadline = None
        elif value == 0:
            self.repeat_at.pop(source, None)
        elif value == 1 or (previous and when >= self.repeat_at.get(source, float("inf"))):
            self.repeat_at[source] = when + VOLUME_REPEAT_SECONDS
            self.emit(source.action)


class EvdevStream:
    def __init__(self, source, fd, node):
        self.source = source
        self.fd = fd
        self.node = node
        self.desynced = False

    def consume(self, buttons):
        try:
            data = os.read(self.fd, INPUT_EVENT.size * 128)
        except BlockingIOError:
            return
        if not data or len(data) % INPUT_EVENT.size:
            raise OSError(errno.ENODEV, "evdev stream ended")
        for seconds, micros, event_type, code, value in INPUT_EVENT.iter_unpack(data):
            if event_type == EV_SYN:
                if code == SYN_DROPPED:
                    buttons.replace(self.source)
                    self.desynced = True
                elif code == SYN_REPORT and self.desynced:
                    buttons.replace(self.source, snapshot(self.fd, self.source))
                    self.desynced = False
                    # The snapshot also covers changes in the rest of this read.
                    break
            elif not self.desynced and (event_type, code) == (self.source.event_type, self.source.code):
                buttons.event(self.source, value, seconds + micros / 1_000_000)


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
    def __init__(self, devices, wanted, emit, clock=boottime, sleep_delta=suspend_delta):
        self.devices = devices
        self.wanted = wanted
        self.buttons = Buttons(emit)
        self.clock = clock
        self.sleep_delta = sleep_delta
        self.delta = sleep_delta()
        self.streams = {}
        self.watch = None
        self.retry_at = None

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

    def run(self, input_fd, parent_fd):
        with selectors.DefaultSelector() as selector:
            selector.register(input_fd, selectors.EVENT_READ, "stdin")
            selector.register(parent_fd, selectors.EVENT_READ, "parent")
            try:
                self.scan(selector)
                self.loop(selector, input_fd)
            finally:
                for source in list(self.streams):
                    self.close_stream(selector, source)
                if self.watch is not None:
                    self.close_watch(selector)

    def loop(self, selector, input_fd):
        while True:
            deadlines = [at for at in (self.retry_at, self.buttons.power_deadline) if at is not None]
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
            for stream in sorted(streams, key=lambda stream: stream.source != LID):
                if self.streams.get(stream.source) is not stream:
                    continue
                try:
                    stream.consume(self.buttons)
                except OutputClosed:
                    raise
                except OSError:
                    self.close_stream(selector, stream.source)
                    self.retry_at = self.clock() + RETRY_SECONDS
            self.buttons.tick(self.clock())


class OutputClosed(Exception):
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

    def __init__(self):
        self.fd = None
        self.stopped = False
        self.marker = Path(os.environ.get("XDG_RUNTIME_DIR","/nonexistent")) / "wdeck/power.lease"

    def systemctl(self, verb):
        return subprocess.run(["/usr/bin/systemctl","--user",verb,self.unit],
                              stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL,timeout=6).returncode

    def acquire(self):
        import dbus
        if self.systemctl("is-active") != 0 or self.marker.is_symlink():
            return False
        bus = dbus.SystemBus()
        obj = bus.get_object("org.freedesktop.login1","/org/freedesktop/login1",introspect=False)
        self.fd = dbus.Interface(obj,"org.freedesktop.login1.Manager").Inhibit(
            "handle-power-key:handle-suspend-key:handle-lid-switch","wDeck",
            "Pocket DS power and lid buttons","block",timeout=4).take()
        self.marker.write_text("active\n")
        self.stopped = True
        if self.systemctl("stop") != 0 or self.systemctl("is-active") != 3:
            return False
        print("wDeck: power and lid acquired",file=sys.stderr)
        return True

    def close(self):
        try:
            if self.stopped and self.systemctl("start") == 0:
                self.stopped = False
                self.marker.unlink(missing_ok=True)
        finally:
            if self.fd is not None:
                os.close(self.fd)
                self.fd = None

def main():
    parser = argparse.ArgumentParser(description=__doc__, add_help=False)
    parser.add_argument("-h", "--help", action="store_true", help="show this help on stderr")
    parser.add_argument("--power", action="store_true", help="listen for power and lid requests")
    parser.add_argument("--volume", action="store_true", help="listen for volume requests")
    parser.add_argument("--lease", action="store_true", help="hand over vendor events while running")
    parser.add_argument("--probe", action="store_true", help="return 2 if selected sources are unavailable")
    parser.add_argument("--parent-pid", type=int, help="PID of the direct managing process")
    args = parser.parse_args()
    if args.help:
        parser.print_help(sys.stderr)
        return 0
    enabled = ((POWER, LID) if args.power else ()) + ((VOLUME_UP, VOLUME_DOWN) if args.volume else ())
    if not enabled and not args.probe:
        return 0
    if not enabled or os.environ.get("WDECK_MANAGED") != "1":
        return 2
    devices = LinuxDevices()
    if args.probe:
        return probe(devices, enabled)
    if args.parent_pid is None or args.parent_pid <= 1 or os.getppid() != args.parent_pid:
        return 2
    if not stat.S_ISFIFO(os.fstat(sys.stdin.fileno()).st_mode):
        return 2
    if not stat.S_ISFIFO(os.fstat(sys.stdout.fileno()).st_mode):
        return 2
    parent_fd = os.pidfd_open(args.parent_pid)
    lease = PowerLease()
    try:
        if args.lease and args.power:
            ok = False
            try:
                ok = probe(devices,(POWER,LID)) == 0 and lease.acquire()
            except Exception as error:
                print("wDeck: power handoff failed",type(error).__name__,file=sys.stderr)
            if not ok:
                lease.close()
                enabled = tuple(s for s in enabled if s not in (POWER,LID))
                if not enabled:
                    return 2
        if os.getppid() == args.parent_pid:
            os.set_blocking(sys.stdout.fileno(), False)
            Bridge(devices, enabled, emit_request).run(sys.stdin.fileno(), parent_fd)
    finally:
        os.close(parent_fd)
        lease.close()
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, OutputClosed) as error:
        print(f"wDeck chassis buttons: {error}", file=sys.stderr)
        sys.exit(1)
