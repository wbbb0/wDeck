"""Loopback only. Uses the save transport fixture's Samba and private TLS trust."""
from collections import Counter
from http.server import BaseHTTPRequestHandler
from pathlib import Path
import runpy
import sys
import tempfile
import time
from urllib.parse import quote, unquote

loopback = runpy.run_path(str(Path(__file__).with_name("save_remote_smoke.py")))["loopback"]
LIMIT = 16 * 1024 * 1024
SIZES = {"small.exe": 1024, "large.exe": LIMIT + 1, "exact.ExE": LIMIT}
UNKNOWN = {"queried.exe", "unknown.exe", "queried-large.exe", "slowhead.exe"}


class Dav(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def log_message(self, *args):
        pass

    def send(self, status, size, tag=None):
        self.send_response(status)
        if size is None:
            self.send_header("Connection", "close")
            self.close_connection = True
        else:
            self.send_header("Content-Length", str(size))
        if tag:
            self.send_header("ETag", tag)
        self.end_headers()

    def do_PROPFIND(self):
        assert self.headers.get("Authorization") == self.server.auth
        assert self.headers["Depth"] == "1"
        self.rfile.read(int(self.headers["Content-Length"]))
        directory = unquote(self.path)
        assert directory in ("/", "/test #1/")
        xml = ['<d:multistatus xmlns:d="DAV:">']
        for name in ["", *(["test #1"] if directory == "/" else self.server.sizes)]:
            href = quote(directory + name)
            kind = "<d:collection/>" if name in ("", "test #1") else ""
            if name == "link.exe":
                kind = "<d:redirectref/>"
            facts = ""
            if not kind and name not in UNKNOWN:
                facts = f'<d:getcontentlength>{self.server.sizes[name]}</d:getcontentlength><d:getetag>"v1"</d:getetag>'
            xml.append(f"<d:response><d:href>{href}</d:href><d:propstat><d:prop>"
                       f"<d:resourcetype>{kind}</d:resourcetype>{facts}</d:prop>"
                       "<d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>")
        body = ("".join(xml) + "</d:multistatus>").encode()
        self.send(207, len(body))
        self.wfile.write(body)

    def do_HEAD(self):
        name = Path(unquote(self.path)).name
        self.server.heads[name] += 1
        if name == "slowhead.exe":
            time.sleep(1)
            self.close_connection = True
            return
        self.send(200, None if name == "unknown.exe" else self.server.sizes[name], '"v1"')

    def do_GET(self):
        assert self.headers.get("Authorization") == self.server.auth
        name = Path(unquote(self.path)).name
        if self.headers.get("Range"):
            if name == "small.exe":
                assert self.headers["Range"] == "bytes=0-" and self.headers["If-Match"] == '"v1"'
                self.server.resumed += 1
                self.send_response(206)
                self.send_header("Content-Length", "1024")
                self.send_header("Content-Range", "bytes 0-1023/1024")
                self.send_header("ETag", '"v1"')
                self.end_headers()
                self.wfile.write(b"Z" * 1024)
                return
            assert name == "unknown.exe" and self.headers["Range"] == "bytes=0-0"
            return self.send(416, 0)
        self.server.gets[name] += 1
        if name == "stalled.exe":
            time.sleep(7)
            self.close_connection = True
            return
        if name == "changed.exe":
            assert self.headers["If-Match"] == '"v1"'
            return self.send(412, 0)
        if name == "growing.exe":
            self.send(200, None, '"v1"')
            self.wfile.write(b"Z" * 1025)
            return
        size = self.server.sizes[name]
        self.send(200, size, '"v1"')
        for offset in range(0, size, 65536):
            self.wfile.write(b"Z" * min(65536, size-offset))


def prepare(server, smb, dav):
    dav.mkdir()
    folder = smb / "test #1"
    folder.mkdir(parents=True)
    for name, size in SIZES.items():
        (folder / name).write_bytes(b"Z" * size)
    server.sizes = dict(SIZES)
    for name in (*UNKNOWN, "changed.exe", "growing.exe", "stalled.exe", "link.exe"):
        server.sizes[name] = 1024
    server.sizes["queried-large.exe"] = LIMIT+1
    server.resumed = 0
    server.gets = Counter()
    server.heads = Counter()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="exe-preview-") as folder:
        server = loopback(Path(folder), *sys.argv[1:], Dav, prepare)
        assert server.heads == Counter([*UNKNOWN, "small.exe"]), server.heads
        assert server.resumed == 1
        assert server.gets["exact.ExE"] == 1
        assert server.gets["queried.exe"] == 1
        assert all(not server.gets[name] for name in ("large.exe", "queried-large.exe", "unknown.exe", "slowhead.exe", "link.exe"))
        print("HEAD and GET counts", server.heads, server.gets)
