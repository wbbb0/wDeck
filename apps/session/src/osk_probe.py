"""Observe pointer taps for one foreground X11 client. Never read text or keys."""
import ctypes as c
import os
import signal
import sys

parent = int(sys.argv[1])
epoch = window = pid = 0
c.CDLL(None).prctl(1, signal.SIGTERM, 0, 0, 0)
if os.getppid() != parent:
    sys.exit(0)

import gi

from gi.repository import GLib

# Manual keyboards only need XI2. Keep observing real pointer boundaries
# when the desktop does not ship the optional accessibility binding.
try:
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi
except (ValueError, ImportError):
    Atspi = None
else:
    Atspi.set_timeout(180, 350)
    state = Atspi.StateType
    screen = Atspi.CoordType.SCREEN


def is_editor(node):
    node.clear_cache()
    flags = node.get_state_set()
    return (all(flags.contains(k) for k in (state.FOCUSED, state.EDITABLE,
                                             state.ENABLED, state.SHOWING))
            and not flags.contains(state.READ_ONLY) and node.get_process_id() == pid)


def editable_at(x, y):
    desktop = Atspi.get_desktop(0)
    for i in range(min(128, desktop.get_child_count())):
        app = desktop.get_child_at_index(i)
        if not app or app.get_process_id() != pid:
            continue
        for j in range(min(32, app.get_child_count())):
            node = app.get_child_at_index(j)
            for _ in range(24):
                if not node or not node.contains(x, y, screen):
                    break
                if is_editor(node):
                    return node
                child = node.get_accessible_at_point(x, y, screen)
                if child == node:
                    break
                node = child
    return None


# XI2 raw button events observe clicks without intercepting the application's
# pointer grab. Do not subscribe to keys, motion or accessibility text events.
I, U, W, P = c.c_int, c.c_uint, c.c_ulong, c.c_void_p
ref = c.byref
xlib = c.CDLL("libX11.so.6")
xi = c.CDLL("libXi.so.6")


def bind(lib, name, result, *args):
    fn = getattr(lib, name)
    fn.restype = result
    fn.argtypes = args
    return fn


class Mask(c.Structure):
    _fields_ = [("device", I), ("length", I), ("bits", P)]


class Cookie(c.Structure):
    _fields_ = [("type", I), ("serial", W), ("sent", I), ("display", P),
                ("extension", I), ("event", I), ("cookie", U), ("data", P)]


class Raw(c.Structure):
    _fields_ = Cookie._fields_[:6] + [("time", W), ("device", I), ("source", I), ("detail", I)]


display = bind(xlib, "XOpenDisplay", P, c.c_char_p)(None)
if not display:
    sys.exit(1)
root = bind(xlib, "XDefaultRootWindow", W, P)(display)
opcode = I()
if not bind(xlib, "XQueryExtension", I, P, c.c_char_p, P, P, P)(
        display, b"XInputExtension", ref(opcode), ref(I()), ref(I())):
    sys.exit(1)
if bind(xi, "XIQueryVersion", I, P, P, P)(display, ref(I(2)), ref(I(2))) != 0:
    sys.exit(1)
bits = (c.c_ubyte * 3)(0, 128, 1)  # RawButtonPress (15), RawButtonRelease (16)
mask = Mask(1, 3, c.addressof(bits))
select = bind(xi, "XISelectEvents", I, P, W, P, I)
flush = bind(xlib, "XFlush", I, P)
pending = bind(xlib, "XPending", I, P)
next_event = bind(xlib, "XNextEvent", I, P, P)
get_data = bind(xlib, "XGetEventData", I, P, P)
free_data = bind(xlib, "XFreeEventData", None, P, P)
query = bind(xlib, "XQueryPointer", I, P, W, *([P] * 7))
focus = bind(xlib, "XGetInputFocus", I, P, P, P)
fd = bind(xlib, "XConnectionNumber", I, P)(display)


def position():
    current, child, x, y = W(), W(), I(), I()
    focus(display, ref(current), ref(I()))
    if current.value == window and query(display, root, ref(W()), ref(child), ref(x),
                                         ref(y), ref(I()), ref(I()), ref(U())):
        if child.value == window:
            return x.value, y.value


start = None
revision = 0
watch = 0
editor = None
parked = None


def recheck(tap):
    # A drag is not a new editor request. Re-enable the previously clicked
    # editor only if that exact accessibility object still has focus.
    global editor, watch
    if tap != revision or not editor:
        return False
    watch += 1
    if check_editor(editor, watch):
        print(epoch, "retained")
        GLib.timeout_add(350, check_editor, editor, watch)
    return False


def inspect(tap, point, retry=True):
    global watch, editor
    if tap != revision or position() is None:
        return recheck(tap)
    try:
        node = editable_at(*point)
    except GLib.Error:
        node = None
    if node and tap == revision and position() is not None:
        watch += 1
        editor = node
        print(epoch, "show")
        GLib.timeout_add(350, check_editor, node, watch)
    elif retry:
        GLib.timeout_add(130, inspect, tap, point, False)
    else:
        return recheck(tap)
    return False


def check_editor(node, owner):
    global editor
    # A short-lived AT-SPI listener can disturb GTK3 key snoopers when
    # disconnected during a layer switch. Recheck only the clicked node.
    # A secondary keyboard never owns the primary pointer. Older field
    # watchers cannot hide a replacement, even within the same window.
    if owner != watch:
        return False
    try:
        if is_editor(node):
            return True
    except GLib.Error:
        pass
    editor = None
    print(epoch, "hide")
    return False


class Sample(c.Structure):
    _fields_ = [("time", W), ("x", c.c_short), ("y", c.c_short)]


history = bind(xlib, "XGetMotionEvents", c.POINTER(Sample), P, W, W, W, P)
release = bind(xlib, "XFree", I, P)


def stationary(begin, end, point):
    n = I()
    # A burst can be fully queued before XQueryPointer runs. Check samples
    # from this press only. Xwayland may report empty (0, 0) samples.
    events = history(display, root, begin, end, ref(n))
    if not events:
        return True
    try:
        return all((events[i].x - point[0]) ** 2 + (events[i].y - point[1]) ** 2 <= 16 ** 2
                   for i in range(n.value) if events[i].x or events[i].y)
    finally:
        release(events)


def button(press, timestamp):
    global start, revision, watch
    point = position()
    if press:
        if point:
            revision += 1
            watch += 1
            print(epoch, "press")
            # pid=0 observes only the pointer for a manual keyboard.
            start = (point, timestamp) if pid and Atspi else None
        return
    if not start:
        return
    origin, began = start
    start = None
    if (point and (timestamp - began) % (1 << 32) <= 650
            and sum((a - b) ** 2 for a, b in zip(origin, point)) <= 16 ** 2
            and stationary(began, timestamp, point)):
        GLib.timeout_add(55, inspect, revision, point)
    else:
        recheck(revision)


def drain(*_):
    buf = (W * 24)()
    while pending(display):
        next_event(display, buf)
        cookie = Cookie.from_buffer(buf)
        if cookie.type != 35 or cookie.extension != opcode.value or cookie.event not in (15, 16):
            continue
        if get_data(display, buf):
            try:
                if window and Raw.from_address(cookie.data).detail == 1:
                    button(cookie.event == 15, Raw.from_address(cookie.data).time)
            finally:
                free_data(display, buf)
    return True


buffer = b""


def resume_editor(saved):
    # Keep a single AT-SPI object, never its text or coordinates. No polling
    # while the sidebar owns input. A new focus lease rechecks that exact node.
    global editor
    current = W()
    focus(display, ref(current), ref(I()))
    if saved and saved[:2] == (window, pid) and current.value == window:
        try:
            if is_editor(saved[2]):
                editor = saved[2]
                GLib.timeout_add(350, check_editor, editor, watch)
                return True
        except GLib.Error:
            pass
    return False


def retarget(*_):
    global epoch, window, pid, revision, start, buffer, watch, editor, parked
    chunk = os.read(0, 4096)
    if not chunk:
        sys.exit(0)
    buffer += chunk
    while b"\n" in buffer:
        line, buffer = buffer.split(b"\n", 1)
        revision += 1
        watch += 1
        start = None
        fields = line.split()
        mode = fields[3] if len(fields) == 4 else b""
        saved = parked
        parked = (window, pid, editor) if mode == b"park" and editor else None
        editor = None
        epoch, window, pid = map(int, fields[:3])
        if mode == b"resume":
            print(epoch, "resumed" if resume_editor(saved) else "expired")
        mask.length = 3 if window else 0
        if select(display, root, ref(mask), 1) != 0:
            sys.exit(1)
        flush(display)
    return True


GLib.io_add_watch(0, GLib.PRIORITY_HIGH, GLib.IO_IN | GLib.IO_HUP, retarget)
GLib.io_add_watch(fd, GLib.PRIORITY_DEFAULT, GLib.IO_IN, drain)
drain()
GLib.MainLoop().run()
