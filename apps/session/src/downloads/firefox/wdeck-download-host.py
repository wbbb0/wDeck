#!/usr/bin/python3 -I
# wDeck user native helper (wdeck.downloads)
"""Relay Firefox native messages to the active user's wDeck session."""

import json
import os
import select
import signal
import socket
import stat
import struct
import sys
import time
import uuid
from urllib.parse import urlsplit

EXTENSION = "downloads@wdeck.local"
LIMIT = 16384
FRAME_TIME = 2
LENGTH = struct.Struct("=I")
CREDENTIALS = struct.Struct("=iII")


def parse_object(data):
    message = json.loads(data.decode("utf-8"))
    if not isinstance(message, dict):
        raise ValueError("expected a JSON object")
    return message


def encode(message):
    return json.dumps(message, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()


def read_exact(fd, size):
    data = bytearray()
    while len(data) < size:
        part = os.read(fd, size - len(data))
        if not part:
            raise EOFError
        data.extend(part)
    return data


def read_message(fd):
    size, = LENGTH.unpack(read_exact(fd, LENGTH.size))
    if not 0 < size <= LIMIT:
        raise ValueError("invalid native frame size")
    return parse_object(read_exact(fd, size))


def link(message):
    if message.keys() != {"url"}:
        return None
    raw = message["url"]
    if not isinstance(raw, str):
        return None
    # Firefox serializes the URL before sending it. Reject ambiguous input.
    url = raw.partition("#")[0]
    if "\\" in url or any(not 33 <= ord(ch) <= 126 for ch in url):
        return None
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.hostname or "@" in parts.netloc:
        return None
    if parts.port == 0:
        return None
    return url


def connect():
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if not os.path.isabs(runtime):
        raise ValueError("invalid session directory")
    directory = os.lstat(runtime)
    uid = os.geteuid()
    if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != uid or directory.st_mode & 0o077:
        raise ValueError("invalid session directory")
    path = os.path.join(runtime, "wdeck-downloads.sock")
    endpoint = os.lstat(path)
    if not stat.S_ISSOCK(endpoint.st_mode) or endpoint.st_uid != uid:
        raise ValueError("invalid session socket")
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        client.settimeout(FRAME_TIME)
        client.connect(path)
        peer = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, CREDENTIALS.size)
        if CREDENTIALS.unpack(peer)[1] != uid:
            raise ValueError("invalid session peer")
        return client
    except BaseException:
        client.close()
        raise


def socket_frame(message):
    line = encode(message) + b"\n"
    if len(line) > LIMIT:
        raise ValueError("invalid socket frame size")
    return line


def native_frame(data):
    if not 0 < len(data) <= LIMIT:
        raise ValueError("invalid native frame size")
    return LENGTH.pack(len(data)) + data


def submit(url):
    record = {"id": str(uuid.uuid4()), "created": time.clock_gettime_ns(time.CLOCK_BOOTTIME), "url": url}
    line = socket_frame(record)
    with connect() as client:
        client.sendall(line)
        with client.makefile("rb") as source:
            reply = source.readline(128)
    if not reply.endswith(b"\n"):
        return False
    answer = parse_object(reply)
    return answer.keys() == {"accepted"} and answer["accepted"] is True


def from_native(data):
    if len(data) < LENGTH.size:
        return None
    size, = LENGTH.unpack_from(data)
    if not 0 < size <= LIMIT:
        raise ValueError("invalid native frame size")
    end = LENGTH.size + size
    if len(data) < end:
        return None
    message = parse_object(data[LENGTH.size:end])
    return end, socket_frame(message)


def from_socket(data):
    end = data.find(b"\n") + 1
    if not end:
        if len(data) >= LIMIT:
            raise ValueError("invalid socket frame size")
        return None
    if end > LIMIT:
        raise ValueError("invalid socket frame size")
    return end, native_frame(encode(parse_object(data[:end])))


class Pipe:
    def __init__(self, source, sink, frame):
        self.source = source
        self.sink = sink
        self.frame = frame
        self.data = bytearray()
        self.pending = memoryview(b"")
        self.deadline = None

    def read(self):
        part = os.read(self.source, 8192)
        if not part:
            raise EOFError
        if not self.data:
            self.deadline = time.monotonic() + FRAME_TIME
        self.data.extend(part)
        self.prepare()

    def prepare(self):
        framed = self.frame(self.data)
        if framed is not None:
            end, message = framed
            del self.data[:end]
            self.pending = memoryview(message)
            self.deadline = time.monotonic() + FRAME_TIME

    def write(self):
        count = os.write(self.sink, self.pending)
        if count == 0:
            raise EOFError
        self.pending = self.pending[count:]
        if not self.pending:
            self.deadline = time.monotonic() + FRAME_TIME if self.data else None
            self.prepare()


def relay(hello, stdin, stdout):
    first = socket_frame(hello)
    with connect() as client:
        client.sendall(first)
        os.set_blocking(stdin, False)
        os.set_blocking(stdout, False)
        client.setblocking(False)
        outgoing = Pipe(stdin, client.fileno(), from_native)
        incoming = Pipe(client.fileno(), stdout, from_socket)
        pipes = (outgoing, incoming)
        while True:
            deadlines = [pipe.deadline for pipe in pipes if pipe.deadline is not None]
            timeout = min(deadlines) - time.monotonic() if deadlines else None
            if timeout is not None and timeout <= 0:
                return
            reads, writes, _ = select.select(
                [pipe.source for pipe in pipes if not pipe.pending],
                [pipe.sink for pipe in pipes if pipe.pending],
                [],
                timeout,
            )
            for pipe in pipes:
                try:
                    if pipe.source in reads:
                        pipe.read()
                    elif pipe.sink in writes:
                        pipe.write()
                except BlockingIOError:
                    pass


def expired(*_):
    raise TimeoutError


def main():
    signal.signal(signal.SIGALRM, expired)
    signal.alarm(4)
    accepted = False
    persistent = False
    try:
        if len(sys.argv) == 3 and sys.argv[2] == EXTENSION:
            stdin = sys.stdin.fileno()
            message = read_message(stdin)
            persistent = message.get("type") == "hello"
            if persistent:
                signal.alarm(0)
                relay(message, stdin, sys.stdout.fileno())
            else:
                url = link(message)
                accepted = url is not None and submit(url)
    except (OSError, ValueError, EOFError, struct.error, RecursionError):
        pass
    finally:
        signal.alarm(0)
    if not persistent:
        try:
            os.write(sys.stdout.fileno(), native_frame(encode({"accepted": accepted})))
        except OSError:
            pass


if __name__ == "__main__":
    main()
