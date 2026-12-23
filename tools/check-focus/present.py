"""Read-only gamescope_control v6 frame feedback for the managed trial scene."""
from pathlib import Path
import os
import socket
import struct
import time


def words(*numbers):
    return struct.pack(f"={len(numbers)}I", *numbers)


class Feedback:
    # Private connection: wl_display=1, registry=2, callback=3, control=4.
    def __init__(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(2)
        self.sock.connect(str(Path(os.environ["XDG_RUNTIME_DIR"]) / os.environ["WAYLAND_DISPLAY"]))
        self.send(1, 1, words(2))
        self.send(1, 0, words(3))
        binding = None
        while True:
            obj, opcode, data = self.event()
            if obj == 3:
                break
            if obj == 2 and opcode == 0:
                ident, size = struct.unpack_from("=II", data)
                if data[8:8+size] == b"gamescope_control\0":
                    self.version = min(6, struct.unpack_from("=I", data, len(data)-4)[0])
                    binding = data[:-4] + words(self.version, 4)
        if binding is None or self.version < 6:
            raise RuntimeError("gamescope_control v6+ unavailable")
        self.send(2, 0, binding)
        self.sync()

    def send(self, obj, opcode, payload):
        self.sock.sendall(words(obj, (8 + len(payload)) << 16 | opcode) + payload)

    def read(self, n):
        data = self.sock.recv(n, socket.MSG_WAITALL)
        if len(data) != n:
            raise EOFError("Incomplete compositor reply")
        return data

    def event(self):
        obj, head = struct.unpack("=II", self.read(8))
        size = head >> 16
        if size < 8 or size % 4:
            raise ValueError("Invalid Wayland event")
        data = self.read(size - 8) if size > 8 else b""
        op = head & 65535
        if obj == 1 and op == 0:
            raise RuntimeError(f"Display error: {data!r}")
        return obj, op, data

    def sync(self):
        # Consume delete_id for the previous callback and use a fresh callback.
        self.send(1, 0, words(5))
        while True:
            obj, op, data = self.event()
            if obj == 1 and op == 1 and data == words(5):
                return

    def next_ms(self, app_id):
        self.send(4, 6, words(app_id))
        while True:
            obj, op, data = self.event()
            if obj == 4 and op == 3:
                ident, low, high = struct.unpack("=III", data)
                if ident == app_id:
                    return ((high << 32) | low) / 1e6

    def close(self):
        self.sock.close()
