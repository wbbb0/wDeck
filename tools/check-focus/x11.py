"""Small Xlib/XTest bindings shared by the isolated fixtures and driver."""
import ctypes as c
from contextlib import contextmanager


INT, UINT, LONG, XID, PTR = c.c_int, c.c_uint, c.c_long, c.c_ulong, c.c_void_p
KEY_PRESS, KEY_RELEASE, EXPOSE, CLIENT_MESSAGE = 2, 3, 12, 33
KEY_MASK = (1 << 0) | (1 << 1)
SHIFT, LOCK, CONTROL, ALT = 1, 2, 4, 8
KEYS = {"ctrl": 0xFFE3, "alt": 0xFFE9, "left": 0xFF51, "tab": 0xFF09, "q": ord("q"),
        "probe-a": 0xFFC3, "probe-b": 0xFFC4}
COMMON = [("type", INT), ("serial", XID), ("send_event", INT), ("display", PTR), ("window", XID)]


class KeyEvent(c.Structure):
    _fields_ = COMMON + [("root", XID), ("subwindow", XID), ("time", XID), ("x", INT), ("y", INT),
                         ("x_root", INT), ("y_root", INT), ("state", UINT), ("keycode", UINT), ("same_screen", INT)]


class MessageData(c.Union):
    _fields_ = [("bytes", c.c_char * 20), ("shorts", c.c_short * 10), ("words", LONG * 5)]


class ClientMessage(c.Structure):
    _fields_ = COMMON + [("message_type", XID), ("format", INT), ("data", MessageData)]


class Event(c.Union):
    _fields_ = [("type", INT), ("key", KeyEvent), ("message", ClientMessage), ("pad", LONG * 24)]


class Attributes(c.Structure):
    _fields_ = [(name, INT) for name in ("x", "y", "width", "height", "border_width", "depth")] + [
        ("visual", PTR), ("root", XID), ("window_class", INT), ("bit_gravity", INT), ("win_gravity", INT),
        ("backing_store", INT), ("backing_planes", XID), ("backing_pixel", XID), ("save_under", INT),
        ("colormap", XID), ("map_installed", INT), ("map_state", INT), ("all_event_masks", LONG),
        ("your_event_mask", LONG), ("do_not_propagate_mask", LONG), ("override_redirect", INT), ("screen", PTR),
    ]


class ClassHint(c.Structure):
    _fields_ = [("name", c.c_char_p), ("class_name", c.c_char_p)]


class ErrorEvent(c.Structure):
    _fields_ = [("type", INT), ("display", PTR), ("resource", XID), ("serial", XID),
                ("error_code", c.c_ubyte), ("request_code", c.c_ubyte), ("minor_code", c.c_ubyte)]


Handler = c.CFUNCTYPE(INT, PTR, c.POINTER(ErrorEvent))


class X11:
    def __init__(self, display, *, xtest=False):
        self.display_name = display
        self.lib = c.CDLL("libX11.so.6")
        self.errors = []
        self.callback = Handler(self.on_error)
        self.bind("SetErrorHandler", PTR, Handler)(self.callback)
        self.display = self.bind("OpenDisplay", PTR, c.c_char_p)(display.encode("ascii"))
        if not self.display:
            raise RuntimeError(f"Cannot open X11 display {display}")
        self.root = self.call("DefaultRootWindow", XID)
        self.fd = self.call("ConnectionNumber", INT)
        self.atoms = {}
        self.xtest = c.CDLL("libXtst.so.6") if xtest else None
        self.codes = {name: self.call("KeysymToKeycode", c.c_ubyte, (XID, sym)) for name, sym in KEYS.items()}
        if 0 in self.codes.values() or len(set(self.codes.values())) != len(self.codes):
            raise RuntimeError("Required shortcut or probe keys are unavailable in this X11 keymap")
        if xtest:
            major, minor, event, error = INT(), INT(), INT(), INT()
            probe = self.xtest.XTestQueryExtension
            probe.argtypes = [PTR] + [c.POINTER(INT)] * 4
            probe.restype = INT
            if not probe(self.display, c.byref(event), c.byref(error), c.byref(major), c.byref(minor)):
                raise RuntimeError("XTest is not available on this display")
            self.fake = self.xtest.XTestFakeKeyEvent
            self.fake.argtypes = [PTR, UINT, INT, XID]
            self.fake.restype = INT

    def on_error(self, _display, event):
        error = event.contents
        self.errors.append((int(error.error_code), int(error.request_code), int(error.resource)))
        return 0

    def bind(self, name, result, *args):
        fn = getattr(self.lib, "X" + name)
        fn.restype = result
        fn.argtypes = args
        return fn

    def call(self, name, result, *args):
        return self.bind(name, result, PTR, *(kind for kind, _ in args))(self.display, *(value for _, value in args))

    def close(self):
        self.call("CloseDisplay", INT)

    def sync(self):
        self.call("Sync", INT, (INT, 0))

    def atom(self, name):
        if name not in self.atoms:
            self.atoms[name] = self.call("InternAtom", XID, (c.c_char_p, name.encode("ascii")), (INT, 0))
        return self.atoms[name]

    def property(self, window, name):
        kind, width, count, remaining, data = XID(), INT(), XID(), XID(), PTR()
        result = self.call("GetWindowProperty", INT, (XID, window), (XID, self.atom(name)),
                           (LONG, 0), (LONG, 32), (INT, 0), (XID, 0),
                           (c.POINTER(XID), c.byref(kind)), (c.POINTER(INT), c.byref(width)),
                           (c.POINTER(XID), c.byref(count)), (c.POINTER(XID), c.byref(remaining)),
                           (c.POINTER(PTR), c.byref(data)))
        try:
            if result or not data or remaining.value:
                return None
            if width.value == 32:
                words = c.cast(data, c.POINTER(XID))
                return tuple(words[index] & 0xFFFF_FFFF for index in range(count.value))
            if width.value == 8:
                return c.string_at(data, count.value)
            return None
        finally:
            if data:
                self.bind("Free", INT, PTR)(data)

    def word(self, window, name):
        value = self.property(window, name)
        return value[0] if isinstance(value, tuple) and len(value) == 1 else None

    def change(self, window, name, value):
        if isinstance(value, bytes):
            data, size, kind, width = c.create_string_buffer(value), len(value), "UTF8_STRING", 8
        else:
            data, size, kind, width = (XID * 1)(value), 1, "CARDINAL", 32
        self.call("ChangeProperty", INT, (XID, window), (XID, self.atom(name)), (XID, self.atom(kind)),
                  (INT, width), (INT, 0), (PTR, c.cast(data, PTR)), (INT, size))

    def keyboard(self):
        window, revert = XID(), INT()
        self.call("GetInputFocus", INT, (c.POINTER(XID), c.byref(window)), (c.POINTER(INT), c.byref(revert)))
        return window.value

    def any_key_down(self, keycodes):
        state = (c.c_ubyte * 32)()
        self.call("QueryKeymap", INT, (PTR, c.cast(state, PTR)))
        return any(state[code // 8] & (1 << (code % 8)) for code in keycodes)

    def graphics(self):
        return (self.word(self.root, "GAMESCOPE_FOCUSED_WINDOW"),
                self.word(self.root, "GAMESCOPE_FOCUSED_APP_GFX"))

    def attrs(self, window):
        attrs = Attributes()
        if self.call("GetWindowAttributes", INT, (XID, window), (c.POINTER(Attributes), c.byref(attrs))):
            return attrs
        return None

    def children(self):
        root, parent, count, children = XID(), XID(), UINT(), c.POINTER(XID)()
        success = self.call("QueryTree", INT, (XID, self.root), (c.POINTER(XID), c.byref(root)),
                            (c.POINTER(XID), c.byref(parent)), (c.POINTER(c.POINTER(XID)), c.byref(children)),
                            (c.POINTER(UINT), c.byref(count)))
        try:
            if not success or count.value > 4096:
                raise RuntimeError("Cannot inspect the main X11 window tree")
            return tuple(children[index] for index in range(count.value))
        finally:
            if children:
                self.bind("Free", INT, PTR)(c.cast(children, PTR))

    def events(self):
        while self.call("Pending", INT):
            event = Event()
            self.call("NextEvent", INT, (c.POINTER(Event), c.byref(event)))
            yield event

    def create(self, title, instance, color, properties, *, visible=True, width=700, height=430):
        window = self.call("CreateSimpleWindow", XID, (XID, self.root), (INT, 30), (INT, 30),
                           (UINT, width), (UINT, height), (UINT, 0), (XID, 0), (XID, color))
        self.call("StoreName", INT, (XID, window), (c.c_char_p, title.encode("ascii")))
        hint = ClassHint(instance.encode("ascii"), b"wDeckFocusCheck")
        self.call("SetClassHint", INT, (XID, window), (c.POINTER(ClassHint), c.byref(hint)))
        for key, value in properties.items():
            self.change(window, key, value)
        protocol = (XID * 1)(self.atom("WM_DELETE_WINDOW"))
        self.call("SetWMProtocols", INT, (XID, window), (c.POINTER(XID), protocol), (INT, 1))
        self.call("SelectInput", INT, (XID, window), (LONG, KEY_MASK | (1 << 15)))
        if visible:
            self.call("MapWindow", INT, (XID, window))
        self.sync()
        return window

    def draw(self, window, title):
        gc = self.call("CreateGC", PTR, (XID, window), (XID, 0), (PTR, None))
        self.call("SetForeground", INT, (PTR, gc), (XID, 0xE8F1EA))
        for index, text in enumerate((title, "Records only mapped fixture keys", "Close with WM_DELETE_WINDOW")):
            data = text.encode("ascii")
            self.call("DrawString", INT, (XID, window), (PTR, gc), (INT, 35), (INT, 45 + index * 28),
                      (c.c_char_p, data), (INT, len(data)))
        self.call("FreeGC", INT, (PTR, gc))
        self.call("Flush", INT)

    def request_close(self, window):
        event = Event()
        event.message.type = CLIENT_MESSAGE
        event.message.display = self.display
        event.message.window = window
        event.message.message_type = self.atom("WM_PROTOCOLS")
        event.message.format = 32
        event.message.data.words[0] = self.atom("WM_DELETE_WINDOW")
        if not self.call("SendEvent", INT, (XID, window), (INT, 0), (LONG, 0), (c.POINTER(Event), c.byref(event))):
            raise RuntimeError("X11 did not accept the private fixture close request")
        self.sync()

    @contextmanager
    def grabbed(self):
        self.call("GrabServer", INT)
        self.sync()
        try:
            yield
        finally:
            self.call("UngrabServer", INT)
            self.sync()

    def inject(self, events):
        pressed = []
        try:
            for code, down in events:
                if not self.fake(self.display, code, int(down), 0):
                    raise RuntimeError("XTest rejected the input batch")
                if down:
                    pressed.append(code)
                else:
                    pressed.remove(code)
            self.sync()
        finally:
            for code in reversed(pressed):
                self.fake(self.display, code, 0, 0)
            if pressed:
                self.sync()

    def grab_key(self, name, modifiers):
        for locks in (0, LOCK, 16, LOCK | 16):
            self.call("GrabKey", INT, (INT, self.codes[name]), (UINT, modifiers | locks), (XID, self.root),
                      (INT, 0), (INT, 1), (INT, 1))
        self.sync()
