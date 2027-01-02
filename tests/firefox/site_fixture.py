"""Two disposable local HTTP origins with byte accounting on both sides."""

import hashlib
import http.server
import json
import secrets
import threading
import time
from collections import Counter

ATTACHMENTS = ("direct.zip", "tiny", "noext", "unknown", "delay", "close", "lost",
               "background", "ask", "slow", "disconnect", "safe", "html.zip")
BROWSER = ("once", "post", "blob", "pair", "redirect", "script")
DOCUMENTS = ("page", "preview", "login")


def body(name):
    if name == "tiny":
        return b"abc"
    if name == "blob":
        return b"local blob"
    return hashlib.sha256(name.encode()).digest() * (65536 if name in ("slow", "direct.zip") else 1024)


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def respond(self, data, kind="text/plain", status=200, **headers):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(data)))
        for key, value in headers.items():
            self.send_header(key.replace("_", "-"), value)
        self.end_headers()
        self.wfile.write(data)
        return len(data)

    def do_CONNECT(self):
        self.respond(b"", status=403)

    def do_POST(self):
        if not self.valid():
            return
        size = int(self.headers.get("Content-Length", 0))
        if not 0 < size <= 2048:
            return self.respond(b"", status=400)
        data = self.rfile.read(size)
        if self.path == self.server.prefix + "trace":
            event = json.loads(data)
            with self.server.lock:
                if len(self.server.events) < 1024:
                    self.server.events.append(event)
            return self.respond(b"", status=204)
        if self.path != self.server.prefix + "post" or data != b"action=save":
            return self.respond(b"", status=400)
        self.download("post")

    def valid(self):
        if self.headers.get("Host") == self.server.authority and self.path.startswith(self.server.prefix):
            return True
        self.respond(b"", status=403)
        return False

    def do_GET(self):
        if not self.valid():
            return
        name = self.path[len(self.server.prefix):]
        if not name:
            return self.respond(self.server.html, "text/html; charset=utf-8")
        if name == "once?token=discard":
            name = "once"
        elif name == "safe?download=1&lang=en":
            name = "safe"
        if name not in ATTACHMENTS + BROWSER + DOCUMENTS + ("cdn",):
            return self.respond(b"", status=404)
        self.download(name)

    def download(self, name):
        s = self.server
        # Controlled clients only. Cross-check with onBeforeRequest and output files.
        owner = "browser" if "Firefox/" in self.headers.get("User-Agent", "") else "engine"
        record = {"name": name, "owner": owner, "sent": 0, "start": time.time_ns() // 1000000,
                  "range": "Range" in self.headers, "done": False}
        with s.lock:
            s.records.append(record)
            number = sum(x["name"] == name for x in s.records)
        try:
            if name == "redirect":
                return self.respond(b"", status=302, Location=s.cdn + "cdn")
            if name in DOCUMENTS:
                if name == "preview":
                    record["sent"] = self.respond(b"inline preview", Content_Disposition="inline")
                else:
                    data = b"<title>Fixture document</title>" + (
                        b"<form>Login</form>" if name == "login" else b"Hello")
                    record["sent"] = self.respond(data, "text/html")
                return
            if name == "html.zip":
                record["sent"] = self.respond(body(name), "text/html", Content_Disposition="attachment")
                return
            if name == "once" and number > 1:
                return self.respond(b"", status=410)
            if name == "pair" and number == 2:
                s.second.set()
            data = body(name + str(number) if name == "pair" else name)
            size = len(data)
            byte_range = self.headers.get("Range")
            if byte_range and name != "unknown":
                first, end = byte_range.removeprefix("bytes=").split("-")
                lower, upper = int(first), (int(end) + 1 if end else size)
                if not 0 <= lower < upper <= size:
                    return self.respond(b"", status=416)
                self.send_response(206)
                self.send_header("Content-Range", f"bytes {lower}-{upper - 1}/{size}")
                data = data[lower:upper]
            else:
                self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Cache-Control", "no-store")
            filename = name if name == "noext" else name + ".bin"
            self.send_header("Content-Disposition", f'attachment; filename="{filename}"')
            if name != "unknown":
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("ETag", f'"{name}-fixture"')
            self.end_headers()
            for start in range(0, len(data), 8192):
                chunk = data[start:start + 8192]
                self.wfile.write(chunk)
                record["sent"] += len(chunk)
                if name == "pair" and number == 1 and not start:
                    s.overlap = s.second.wait(5)
                if name == "slow":
                    time.sleep(.023)
        except OSError:
            record["reset"] = True
        finally:
            record["done"] = True


def site(stack):
    prefix = "/" + secrets.token_hex(10) + "/"
    records, events = [], []
    lock = threading.Lock()
    for i in range(2):
        s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        s.prefix = prefix
        s.authority = f"127.0.0.1:{s.server_port}"
        s.base = f"http://{s.authority}{prefix}"
        s.records, s.events, s.lock = records, events, lock
        if not i:
            alternate = s
        thread = threading.Thread(target=s.serve_forever, args=(.1,), daemon=True)
        thread.start()
        stack.callback(s.server_close)
        stack.callback(thread.join, 2)
        stack.callback(s.shutdown)
    s.cdn = alternate.base
    s.second = threading.Event()
    s.overlap = False
    paths = {"safe": "safe?download=1&lang=en", "once": "once?token=discard"}
    s.html = ("""<!doctype html><meta charset="utf-8"><title>Fixture links</title>
<style>body{display:grid;grid-template-columns:repeat(4,1fr)}a,button{padding:12px}</style>"""
              + "".join(f'<a id="{name}" href="{paths.get(name, name)}">{name}</a>'
                        for name in ATTACHMENTS + BROWSER + DOCUMENTS if name not in ("blob", "post", "script", "pair"))
              + """<a id="pair1" href="pair" target="_blank">first</a>
<a id="pair2" href="pair" target="_blank">second</a>
<form method="post" action="post"><input name="action" value="save" type="hidden">
<button id="post">POST</button></form><a id="blob" download="blob.bin">blob</a>
<button id="script" onclick="fetch('script')">Fetch</button>
<script>document.getElementById("blob").href=URL.createObjectURL(new Blob(["local blob"]));</script>""").encode()
    return s


def counts(records):
    requests, sent, ranges = Counter(), Counter(), Counter()
    for record in records:
        requests[record["owner"]] += 1
        sent[record["owner"]] += record["sent"]
        if record["range"]:
            ranges[record["owner"]] += 1
    return {"requests": requests, "range_requests": ranges, "body_bytes_written": sent}
