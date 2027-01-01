#!/usr/bin/python3 -I
"""One Firefox native message in, one local candidate out. No URL logging."""

import json
import os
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
LENGTH = struct.Struct("=I")
CREDENTIALS = struct.Struct("=iII")


def read_link(stream):
    size, = LENGTH.unpack(stream.read(LENGTH.size))
    if not 0 < size <= LIMIT:
        return None
    data = stream.read(size)
    if len(data) != size:
        return None
    message = json.loads(data.decode("utf-8"))
    if not isinstance(message, dict) or message.keys() != {"url"}:
        return None
    raw = message["url"]
    if not isinstance(raw, str):
        return None
    # Firefox serializes the URL before sending it. Reject ambiguous input
    # instead of relying on differences between URL parsers.
    url = raw.partition("#")[0]
    if "\\" in url or any(not 33 <= ord(ch) <= 126 for ch in url):
        return None
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.hostname or "@" in parts.netloc:
        return None
    if parts.port == 0:
        return None
    return url


def submit(url):
    record = {"id": str(uuid.uuid4()), "created": time.clock_gettime_ns(time.CLOCK_BOOTTIME), "url": url}
    line = json.dumps(record, separators=(",", ":")).encode() + b"\n"
    if len(line) > LIMIT:
        return False
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    if not os.path.isabs(runtime):
        return False
    directory = os.lstat(runtime)
    uid = os.geteuid()
    if not stat.S_ISDIR(directory.st_mode) or directory.st_uid != uid or directory.st_mode & 0o077:
        return False
    path = os.path.join(runtime, "wdeck-downloads.sock")
    endpoint = os.lstat(path)
    if not stat.S_ISSOCK(endpoint.st_mode) or endpoint.st_uid != uid:
        return False
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(2)
        client.connect(path)
        peer = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, CREDENTIALS.size)
        if CREDENTIALS.unpack(peer)[1] != uid:
            return False
        client.sendall(line)
        with client.makefile("rb") as source:
            reply = source.readline(128)
        if not reply.endswith(b"\n"):
            return False
        answer = json.loads(reply.decode("utf-8"))
        return isinstance(answer, dict) and answer.keys() == {"accepted"} and answer["accepted"] is True


def expired(*_):
    raise TimeoutError


def main():
    signal.signal(signal.SIGALRM, expired)
    signal.alarm(4)
    accepted = False
    try:
        if len(sys.argv) == 3 and sys.argv[2] == EXTENSION:
            url = read_link(sys.stdin.buffer)
            accepted = url is not None and submit(url)
    except (OSError, ValueError, struct.error, RecursionError):
        pass
    finally:
        signal.alarm(0)
    reply = json.dumps({"accepted": accepted}).encode()
    try:
        os.write(sys.stdout.fileno(), LENGTH.pack(len(reply)) + reply)
    except OSError:
        pass


if __name__ == "__main__":
    main()
