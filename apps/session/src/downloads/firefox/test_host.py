"""Linux-only Firefox framing and private local socket tests, with no browser."""
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import uuid

HERE = Path(__file__).resolve().parent
EXTENSION = json.loads((HERE / "extension" / "manifest.json").read_text("utf-8"))
ID = EXTENSION["browser_specific_settings"]["gecko"]["id"]
LINK = "https://example.invalid/a%20b?signature=private%2Fvalue&x=2#secret"


def frame(message):
    data = json.dumps(message).encode()
    return struct.pack("=I", len(data)) + data


class Host(unittest.TestCase):
    def setUp(self):
        runtime = tempfile.TemporaryDirectory()
        self.addCleanup(runtime.cleanup)
        self.runtime = Path(runtime.name)
        self.endpoint = self.runtime / "wdeck-downloads.sock"

    def listen(self):
        server = socket.socket(socket.AF_UNIX)
        self.addCleanup(server.close)
        server.settimeout(3)
        server.bind(str(self.endpoint))
        server.listen()
        return server

    def invoke(self, body, extension=ID, server=None, reply=None):
        cmd = [sys.executable, "-I", "-B", str(HERE / "wdeck-download-host.py"),
               str(self.runtime / "wdeck.downloads.json"), extension]
        env = {"XDG_RUNTIME_DIR": str(self.runtime)}
        with subprocess.Popen(cmd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as proc:
            if server is None:
                result, errors = proc.communicate(body, timeout=6)
            else:
                proc.stdin.write(body)
                proc.stdin.flush()
                with server.accept()[0] as peer:
                    peer.settimeout(3)
                    with peer.makefile("rb") as stream:
                        line = stream.readline(16385)
                    self.assertLessEqual(len(line), 16384)
                    self.assertTrue(line.endswith(b"\n"))
                    self.candidate = json.loads(line)
                    if reply is not None:
                        peer.sendall(reply)
                        peer.shutdown(socket.SHUT_WR)
                    result, errors = proc.communicate(timeout=6)
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(errors, b"")
        self.assertEqual(struct.unpack("=I", result[:4])[0], len(result) - 4)
        answer = json.loads(result[4:])
        self.assertEqual(set(answer), {"accepted"})
        self.assertIs(type(answer["accepted"]), bool)
        return answer["accepted"]

    def test_handoff_keeps_query_and_creates_distinct_clicks(self):
        server = self.listen()
        ids = set()
        for _ in range(2):
            start = time.clock_gettime_ns(time.CLOCK_BOOTTIME)
            self.assertTrue(self.invoke(frame({"url": LINK}), server=server, reply=b'{"accepted":true}\n'))
            self.assertEqual(set(self.candidate), {"url", "created", "id"})
            self.assertEqual(self.candidate["url"], LINK.split("#")[0])
            self.assertIs(type(self.candidate["created"]), int)
            self.assertTrue(start <= self.candidate["created"] <= time.clock_gettime_ns(time.CLOCK_BOOTTIME))
            ident = uuid.UUID(self.candidate["id"])
            self.assertEqual(ident.version, 4)
            ids.add(ident)
        self.assertEqual(len(ids), 2)

    def test_rejects_before_connecting(self):
        server = self.listen()
        self.assertFalse(self.invoke(frame({"url": LINK}), extension="other@example.invalid"))
        for data in [b"", b"\x00", struct.pack("=I", 16385), frame({"url": LINK})[:-1],
                     frame({"url": LINK, "path": "/tmp/a"}), frame([]), frame({"url": None}),
                     frame({"url": "https://example.invalid/" + "x" * 16320})]:
            self.assertFalse(self.invoke(data))
        for url in ["file:///tmp/a", "blob:https://example.invalid/x", "https://user:password@host",
                    "https://user@host", "http://host\\@other", "https://[broken", "http://x:99999",
                    "https://", "http://host/\nother"]:
            self.assertFalse(self.invoke(frame({"url": url})))
        self.runtime.chmod(0o755)
        self.assertFalse(self.invoke(frame({"url": LINK})))
        server.setblocking(False)
        with self.assertRaises(BlockingIOError):
            server.accept()

    def test_missing_host_reply_timeout_disconnect_and_rejection(self):
        data = frame({"url": LINK})
        self.assertFalse(self.invoke(data))
        server = self.listen()
        for reply in [None, b"", b'{"accepted":false}\n', b'{"accepted":true}', b'{"accepted":1}\n',
                      b'{"accepted":true,"extra":true}\n', b' ' * 128 + b'{"accepted":true}\n']:
            self.assertFalse(self.invoke(data, server=server, reply=reply))


if __name__ == "__main__":
    unittest.main()
