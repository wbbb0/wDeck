#!/usr/bin/env python3
"""Loopback DAV, FTP, and FTPS fixture for the protocol reader examples."""
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import unquote
from xml.sax.saxutils import escape

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.handlers import FTPHandler, TLS_FTPHandler
from pyftpdlib.ioloop import IOLoop
from pyftpdlib.servers import FTPServer

FILES = {
    "game.exe": b"W" * (128 * 1024),
    "ignore.bin": b"W" * (128 * 1024),
    "weak.bin": b"hello world",
    "empty.bin": b"",
    "changed.bin": b"W" * 64,
    "changed-header.bin": b"W" * 64,
    "short.bin": b"W" * 128,
}
TAG = '"synthetic-representation"'
TRANSFER_SIZE = 64 * 1024 * 1024
RECOVERY_FOLDERS = ("recovery", "changed-recovery", "missing-recovery")
RECOVERY_FILES = {"early.exe": b"MZfixture", "payload.bin": None}
LISTED_DOWNLOADS = {
    "empty-known": (0, b"", TAG),
    "size-unknown": (None, b"fixture", None),
    "exact": (7, b"fixture", TAG),
    "truncated": (12, b"fixture", TAG),
    "overlong": (3, b"fixture", TAG),
}
CA_FILE = Path("/etc/ssl/certs/ca-certificates.crt")


class Dav(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    reads = Counter()
    ranges = {}
    changed = False

    def log_message(self, *_):
        pass

    def name(self):
        return unquote(self.path.rsplit("/", 1)[-1])

    def folder(self):
        return self.path.split("/")[2] if self.path.startswith("/source/") else None

    def reply(self, code, size=None, tag=None, content_range=None, chunked=False):
        self.send_response(code)
        if size is not None:
            self.send_header("Content-Length", str(size))
        elif chunked:
            self.send_header("Transfer-Encoding", "chunked")
        else:
            self.send_header("Connection", "close")
            self.close_connection = True
        if tag is not None:
            self.send_header("ETag", tag)
        if content_range is not None:
            self.send_header("Content-Range", content_range)
        self.end_headers()

    def tag(self):
        if self.folder() == "changed-recovery" and self.name() == "payload.bin" and self.changed:
            return '"updated-representation"'
        return None if self.name() in ("empty.bin", "weak.bin") else TAG

    def do_HEAD(self):
        name = self.name()
        if self.folder() in LISTED_DOWNLOADS and name == "check.exe":
            self.reply(405, 0)
        elif self.folder() in RECOVERY_FOLDERS and name in RECOVERY_FILES:
            data = RECOVERY_FILES[name]
            self.reply(200, len(data) if data is not None else TRANSFER_SIZE, self.tag())
        elif name == "weak.bin":
            self.reply(405, 0)
        elif name not in FILES:
            self.reply(404, 0)
        else:
            self.reply(200, len(FILES[name]), self.tag())

    def recovery_body(self, folder, name):
        key = (folder, name)
        self.reads[key] += 1
        data = RECOVERY_FILES[name]
        if data is not None:
            self.reply(200, len(data), self.tag())
            self.wfile.write(data)
            return
        raw = self.headers.get("Range")
        if raw:
            assert self.headers.get("If-Match") == TAG
            start = int(raw.removeprefix("bytes=").removesuffix("-"))
            self.ranges[folder] = start
            if folder == "changed-recovery":
                self.__class__.changed = True
                self.reply(412, 12)
                time.sleep(8)
                return
            self.reply(206, TRANSFER_SIZE - start, self.tag(), f"bytes {start}-{TRANSFER_SIZE - 1}/{TRANSFER_SIZE}")
        else:
            start = 0
            self.reply(200, TRANSFER_SIZE, self.tag())
        interrupted = self.reads[key] == 1
        end = 36 * 1024 * 1024 if interrupted else TRANSFER_SIZE
        block = (b"Z" if self.tag() != TAG else b"W") * (256 * 1024)
        for offset in range(start, end, len(block)):
            self.wfile.write(block[:min(len(block), end - offset)])
        if interrupted:
            self.close_connection = True
            self.connection.settimeout(2)
            try:
                with self.connection.unwrap() as plain:
                    plain.shutdown(socket.SHUT_RDWR)
            except (OSError, ssl.SSLError):
                pass

    def do_GET(self):
        name = self.name()
        if self.folder() in RECOVERY_FOLDERS and name in RECOVERY_FILES:
            self.recovery_body(self.folder(), name)
            return
        if self.folder() in LISTED_DOWNLOADS and name == "check.exe":
            size, data, tag = LISTED_DOWNLOADS[self.folder()]
            if size == 0 and self.headers.get("Range"):
                self.reply(416, 0, content_range="bytes */0")
                return
            if tag and not self.headers.get("Range"):
                assert self.headers.get("If-Match") == tag
            self.reply(200, tag=tag, chunked=True)
            try:
                if data:
                    self.wfile.write(f"{len(data):X}\r\n".encode() + data + b"\r\n")
                self.wfile.write(b"0\r\n\r\n")
            except (BrokenPipeError, ssl.SSLError, ConnectionResetError):
                pass
            return
        if name not in FILES:
            self.reply(404, 0)
            return
        data = FILES[name]
        if name == "changed.bin" and self.headers_in().get("If-Match"):
            self.reply(412, 12)
            time.sleep(8)
            return
        if name == "changed-header.bin" and self.headers_in().get("If-Match"):
            self.reply(206, 60, '"changed"', "bytes 4-63/64")
            time.sleep(8)
            return
        if name == "short.bin":
            self.reply(200, tag=self.tag(), chunked=True)
            self.wfile.write(b"4\r\nbyte" + b"\r\n0\r\n\r\n")
            return
        raw = self.headers_in().get("Range")
        if raw and name not in ("ignore.bin", "weak.bin"):
            first, _, last = raw.removeprefix("bytes=").partition("-")
            first = int(first)
            if first >= len(data):
                self.reply(416, 0, content_range=f"bytes */{len(data)}")
                return
            last = min(int(last), len(data) - 1) if last else len(data) - 1
            window = data[first:last + 1]
            self.reply(206, len(window), self.tag(), f"bytes {first}-{last}/{len(data)}")
            self.wfile.write(window)
        else:
            chunked = name == "weak.bin"
            self.reply(200, None if chunked else len(data), self.tag(), chunked=chunked)
            try:
                if chunked:
                    self.wfile.write(f"{len(data):X}\r\n".encode() + data + b"\r\n0\r\n\r\n")
                else:
                    self.wfile.write(data)
            except (BrokenPipeError, ssl.SSLEOFError, ConnectionResetError):
                pass

    def do_PROPFIND(self):
        incoming = self.headers_in()
        self.rfile.read(int(incoming.get("Content-Length", "0")))
        if incoming.get("Depth") != "1":
            self.reply(400, 0)
            return
        resources = [response(self.path, "<d:resourcetype><d:collection/></d:resourcetype>")]
        if self.path == "/source/":
            for name, data in FILES.items():
                fields = "<d:resourcetype/>"
                if name != "weak.bin":
                    fields += f"<d:getcontentlength>{len(data)}</d:getcontentlength>"
                if name not in ("empty.bin", "weak.bin"):
                    fields += f"<d:getetag>{TAG}</d:getetag>"
                resources.append(response(f"/source/{name}", fields))
            resources.append(response("/source/unsafe/", "<d:resourcetype><d:collection/></d:resourcetype>"))
            for folder in (*RECOVERY_FOLDERS, *LISTED_DOWNLOADS):
                resources.append(response(f"/source/{folder}/", "<d:resourcetype><d:collection/></d:resourcetype>"))
        elif self.folder() in RECOVERY_FOLDERS:
            if self.folder() == "missing-recovery" and self.reads["missing-recovery", "payload.bin"]:
                self.reply(404, 0)
                return
            for name, data in RECOVERY_FILES.items():
                tag = '"updated-representation"' if self.folder() == "changed-recovery" and self.changed and name == "payload.bin" else TAG
                size = len(data) if data is not None else TRANSFER_SIZE
                fields = f"<d:resourcetype/><d:getcontentlength>{size}</d:getcontentlength><d:getetag>{tag}</d:getetag>"
                resources.append(response(self.path + name, fields))
        elif self.folder() in LISTED_DOWNLOADS:
            size, _, tag = LISTED_DOWNLOADS[self.folder()]
            fields = "<d:resourcetype/>"
            if size is not None:
                fields += f"<d:getcontentlength>{size}</d:getcontentlength>"
            if tag:
                fields += f"<d:getetag>{tag}</d:getetag>"
            resources.append(response(self.path + "check.exe", fields))
        elif self.path == "/source/unsafe/":
            resources.append(response("/source/unsafe/%2e%2e/escape", "<d:resourcetype/>"))
        html = ("<d:multistatus xmlns:d='DAV:'>" + "".join(resources) + "</d:multistatus>").encode()
        self.reply(207, len(html))
        self.wfile.write(html)

    def headers_in(self):
        return self.headers


def response(path, fields):
    return (f"<d:response><d:href>{escape(path)}</d:href>"
            f"<d:propstat><d:prop>{fields}</d:prop><d:status>HTTP/1.1 200 OK</d:status>"
            "</d:propstat></d:response>")


class CountListings:
    def ftp_MLST(self, _):
        self.respond("502 Fixture intentionally omitted MLST")

    def ftp_MLSD(self, path):
        if Path(path).name == "batch":
            type(self).batch_lists += 1
        if Path(path).name == "unsupported":
            self.respond("502 Fixture intentionally omitted MLSD")
        else:
            return super().ftp_MLSD(path)


class PassiveFtp(CountListings, FTPHandler):
    batch_lists = 0
    masquerade_address = "127.0.0.2"

    def ftp_EPSV(self, _):
        self.respond("502 Testing PASV peer validation")

    def ftp_RETR(self, file):
        self.fail_completion = Path(file).name == "broken.bin"
        return super().ftp_RETR(file)

    def respond(self, message, *args, **kwargs):
        if message.startswith("226 ") and getattr(self, "fail_completion", False):
            self.fail_completion = False
            message = "426 Fixture intentionally rejected the completed data connection"
        return super().respond(message, *args, **kwargs)


class VerifiedFtps(CountListings, TLS_FTPHandler):
    batch_lists = 0


class ControlOnlyTls(TLS_FTPHandler):
    def ftp_PROT(self, arg):
        if arg.upper() == "P":
            self.respond("534 Fixture refused to encrypt the data connection")
        else:
            return super().ftp_PROT(arg)


def serve_ftp(handler):
    loop = IOLoop()
    server = FTPServer(("127.0.0.1", 0), handler, ioloop=loop)
    thread = threading.Thread(target=server.serve_forever, kwargs={"timeout": 0.1, "handle_exit": False}, daemon=True)
    thread.start()
    return server, thread


def main(executable):
    executable = Path(executable).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-remote-") as name:
        root = Path(name)
        share = root / "source"
        share.mkdir()
        (share / "unsupported").mkdir()
        batch = share / "batch"
        batch.mkdir()
        for number in range(24):
            (batch / f"file{number}.bin").write_bytes(bytes([number]) * 31)
        (batch / "early.exe").write_bytes(b"MZfixture")
        (share / "game.exe").write_bytes(b"MZfixture")
        (share / "遊 戯;type=i.bin").write_bytes(b"binary bytes")
        (share / "broken.bin").write_bytes(b"sent before rejecting completion")
        cert, key = root / "cert.pem", root / "key.pem"
        subprocess.run([
            "openssl", "req", "-x509", "-nodes", "-newkey", "rsa:2048", "-sha256", "-days", "1",
            "-subj", "/CN=fixture-only", "-addext", "subjectAltName=IP:127.0.0.1",
            "-keyout", key, "-out", cert,
        ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ca = root / "trust.pem"
        ca.write_bytes(CA_FILE.read_bytes() + b"\n" + cert.read_bytes())
        http = ThreadingHTTPServer(("127.0.0.1", 0), Dav)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.load_cert_chain(cert, key)
        http.socket = context.wrap_socket(http.socket, server_side=True)
        web_thread = threading.Thread(target=http.serve_forever, daemon=True)
        web_thread.start()

        auth = DummyAuthorizer()
        auth.add_anonymous(str(root), perm="elr")
        PassiveFtp.authorizer = auth
        TLS_FTPHandler.authorizer = auth
        TLS_FTPHandler.certfile = str(cert)
        TLS_FTPHandler.keyfile = str(key)
        TLS_FTPHandler.tls_control_required = True
        TLS_FTPHandler.tls_data_required = True
        plain, plain_thread = serve_ftp(PassiveFtp)
        secure, secure_thread = serve_ftp(VerifiedFtps)
        control_only, control_thread = serve_ftp(ControlOnlyTls)
        try:
            env = dict(
                os.environ,
                WD_DAV_PORT=str(http.server_port),
                WD_FTP_PORT=str(plain.socket.getsockname()[1]),
                WD_FTPS_PORT=str(secure.socket.getsockname()[1]),
                WD_BAD_FTPS_PORT=str(control_only.socket.getsockname()[1]),
            )
            subprocess.run([
                "unshare", "--mount", "--propagation", "private", "sh", "-ec",
                'mount --bind "$1" "$2"\nexec "$3"', "fixture-trust", ca, CA_FILE, executable,
            ], check=True, timeout=90, env=env)
            assert Dav.reads["recovery", "early.exe"] == 1, Dav.reads
            assert Dav.reads["recovery", "payload.bin"] == 2, Dav.reads
            assert Dav.reads["changed-recovery", "early.exe"] == 2, Dav.reads
            assert Dav.reads["changed-recovery", "payload.bin"] == 3, Dav.reads
            for start in Dav.ranges.values():
                assert 31 * 1024 * 1024 < start < 36 * 1024 * 1024, Dav.ranges
            assert Dav.reads["missing-recovery", "payload.bin"] == 1, Dav.reads
            assert Dav.reads["missing-recovery", "early.exe"] == 1, Dav.reads
            assert set(Dav.ranges) == {"recovery", "changed-recovery"}, Dav.ranges
            assert PassiveFtp.batch_lists == VerifiedFtps.batch_lists == 2
        finally:
            http.shutdown()
            http.server_close()
            plain.close_all()
            secure.close_all()
            control_only.close_all()
            control_thread.join(timeout=2)
            web_thread.join(timeout=2)
            plain_thread.join(timeout=2)
            secure_thread.join(timeout=2)


if __name__ == "__main__":
    main(sys.argv[1])
