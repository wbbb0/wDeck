"""Run as root on Linux. Only loopback, disposable Samba and TLS fixtures."""
import base64
import os
from pathlib import Path
import secrets
import shutil
import socket
import ssl
import subprocess as sp
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import quote, unquote, urlsplit

CA = Path("/etc/ssl/certs/ca-certificates.crt")
SYNC = Path("test #1/wdeck-saves-v1")


class Dav(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    guard = threading.Lock()
    disable_nagle_algorithm = True

    def log_message(self, *args):
        pass

    def reply(self, status, body=b"", etag=None):
        self.send_response(status)
        if etag:
            self.send_header("ETag", etag)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ssl.SSLEOFError, ConnectionResetError):
            # The oversized read is rejected as soon as the headers arrive.
            if self.command != "GET" or len(body) != 300_001:
                raise
            self.close_connection = True

    def path_for(self, raw):
        rel = Path(unquote(urlsplit(raw).path).lstrip("/"))
        assert not rel.is_absolute() and ".." not in rel.parts
        return self.server.root / rel

    def handle_dav(self):
        size = int(self.headers.get("Content-Length", 0))
        assert 0 <= size <= 1024 * 1024
        data = self.rfile.read(size)
        if self.headers.get("Authorization") != self.server.auth:
            return self.reply(401)
        path = self.path_for(self.path)
        batch = (self.server.root / "batch") in path.parents
        if self.command == "PROPFIND":
            assert self.headers["Depth"] == "1"
            if not path.is_dir():
                return self.reply(404)
            if batch:
                self.server.batch_lists += 1
            if batch and path.name in self.server.list_counts:
                self.server.list_counts[path.name] += 1
                if self.server.list_counts[path.name] > 2:
                    return self.reply(409)
            xml = ['<d:multistatus xmlns:d="DAV:">']
            for item in [path, *path.iterdir()]:
                name = quote("/" + str(item.relative_to(self.server.root)))
                if item == self.server.root:
                    name = "/"
                kind = "<d:collection/>" if item.is_dir() else ""
                version = ""
                if batch and item.is_file():
                    version = f'<d:getetag>"{item.read_text()}"</d:getetag>'
                xml.append(f"<d:response><d:href>{name}</d:href><d:propstat><d:prop>"
                           f"<d:resourcetype>{kind}</d:resourcetype>{version}</d:prop>"
                           "<d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>")
            return self.reply(207, ("".join(xml) + "</d:multistatus>").encode())
        if self.command == "GET":
            if batch:
                if path.parent.name == "versions":
                    if int(path.name, 16) == 128:
                        (path.parent / f"{129:064x}").write_text("versions-129")
                    if self.server.list_counts["versions"] == 2 and int(path.name, 16) == 0:
                        path.write_text("replacement")
                tag = f'"{path.read_text()}"'
                if self.headers.get("If-Match", tag) != tag:
                    return self.reply(412)
                return self.reply(200, path.read_bytes(), tag)
            if path.name == "stalled":
                time.sleep(4)
                self.close_connection = True
                return
            if "corrupt" in path.parts:
                return self.reply(200, b"corrupt")
            return self.reply(200, path.read_bytes()) if path.is_file() else self.reply(404)
        if (self.server.root / "denied") in path.parents:
            return self.reply(403)
        assert (path.is_relative_to(self.server.root / SYNC)
                or path.is_relative_to(self.server.root / "corrupt/wdeck-saves-v1"))
        if self.command == "MKCOL":
            try:
                path.mkdir()
            except FileExistsError:
                return self.reply(405)
            return self.reply(201)
        if self.command == "PUT":
            assert path.name.startswith(".wdeck-tmp-") and self.headers["If-None-Match"] == "*"
            with path.open("xb") as stream:
                stream.write(data)
            if path.parent.name == "objects" and size == 256 * 1024:
                self.server.contenders.wait(timeout=5)
            if path.parent.name == "pause":
                self.server.signal.touch()
                time.sleep(3)
                self.close_connection = True
                return
            return self.reply(201)
        if self.command == "MOVE":
            url = self.headers["Destination"]
            assert url.startswith(f"https://127.0.0.1:{self.server.server_port}/")
            dest = self.path_for(url)
            assert dest.parent == path.parent and path.name.startswith(".wdeck-tmp-")
            replace = dest.parent.name == "leases"
            assert self.headers["Overwrite"] == ("T" if replace else "F")
            if dest.parent.name == "refused":
                return self.reply(403)
            existing = dest.exists()
            if existing and not replace:
                self.server.conflicts += 1
                return self.reply(412)
            path.replace(dest)
            return self.reply(204 if existing else 201)
        assert self.command == "DELETE" and path.name.startswith((".wdeck-probe-", ".wdeck-tmp-"))
        path.unlink()
        self.reply(204)

    def dispatch(self):
        # Serialize MOVE's conditional namespace update, including racing clients.
        if self.command == "PUT" or self.path.endswith("/stalled"):
            self.handle_dav()
        else:
            with self.guard:
                self.handle_dav()

    do_PROPFIND = do_MKCOL = do_PUT = do_MOVE = do_GET = do_DELETE = dispatch


def samba(root, share):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    for sub in ("private", "lock", "state", "cache", "pid", "ncalrpc"):
        (root / sub).mkdir()
    conf = root / "smb.conf"
    conf.write_text(f"""[global]
server role = standalone server
interfaces = 127.0.0.1
bind interfaces only = yes
smb ports = {port}
hosts allow = 127.0.0.1
hosts deny = ALL
disable netbios = yes
load printers = no
printing = bsd
printcap name = /dev/null
map to guest = Bad User
private dir = {root}/private
lock directory = {root}/lock
state directory = {root}/state
cache directory = {root}/cache
pid directory = {root}/pid
ncalrpc dir = {root}/ncalrpc
passdb backend = tdbsam:{root}/private/passdb.tdb
log file = {root}/smb.log
[fixture]
path = {share}
read only = no
guest ok = yes
force user = nobody
force directory mode = 0777
force create mode = 0666
""")
    daemon = sp.Popen(["smbd", "-F", "--no-process-group", "-l", root, "-s", conf],
                      start_new_session=True, stdin=sp.PIPE)
    return daemon, port


def loopback(root, executable, transfer, handler, prepare):
    (root / "bin").mkdir()
    runner = root / "bin" / Path(executable).name
    shutil.copy(executable, runner)
    shutil.copy(transfer, runner.with_name("wdeck-network-transfer"))
    root.chmod(0o755)
    smb, dav = root / "smb", root / "dav"
    cert, key = root / "trust.pem", root / "key.pem"
    sp.run(["openssl", "req", "-x509", "-nodes", "-newkey", "rsa:2048", "-days", "1",
            "-subj", "/CN=fixture-only", "-addext", "subjectAltName=IP:127.0.0.1",
            "-keyout", key, "-out", cert], check=True, stderr=sp.DEVNULL)
    secret = secrets.token_hex(16)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        server.root = dav
        server.auth = "Basic " + base64.b64encode(f"fixture:{secret}".encode()).decode()
        server.signal = root / "cancel"
        prepare(server, smb, dav)
        daemon, port = samba(root, smb)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for _ in range(80):
                if daemon.poll() is not None:
                    raise RuntimeError((root / "smb.log").read_text()[-1200:])
                if (root / "pid/smbd.pid").exists():
                    break
                time.sleep(0.05)
            time.sleep(0.2)
            sp.run(["unshare", "--mount", "--propagation", "private", "sh", "-ec",
                    'mount --bind "$1" "$2"\nexec "$3"', "test-trust", cert, CA, runner],
                   input=f"{port}\n{server.server_port}\n{secret}\n", text=True,
                   env=dict(os.environ, WD_SAVE_STOP=str(server.signal)), timeout=60, check=True)
            return server
        finally:
            daemon.terminate()
            daemon.wait(timeout=5)
            server.shutdown()
            thread.join(timeout=2)


def prepare_saves(server, smb, dav):
    for share in (smb, dav):
        share.mkdir()
        for kind in ("versions", "trees", "chunks"):
            folder = share / "batch/wdeck-saves-v1/sync-v1" / ("a" * 32) / kind
            folder.mkdir(parents=True)
            for i in range(129 if kind == "versions" else 2):
                (folder / f"{i:064x}").write_text(f"{kind}-{i}")
        (share / "test #1").mkdir()
        (share / "denied").mkdir()
        (share / "test #1/control").write_bytes(b"keep")
    (dav / "corrupt").mkdir()
    (smb / "test #1").chmod(0o777)
    server.contenders = threading.Barrier(2)
    server.batch_lists = 0
    server.list_counts = dict(versions=0, chunks=0, trees=0)
    server.conflicts = 0


def main(root, executable, transfer):
    server = loopback(root, executable, transfer, Dav, prepare_saves)
    smb, dav = root / "smb", root / "dav"
    for share in (smb, dav):
        assert (share / "test #1/control").read_bytes() == b"keep"
        assert not (share / "missing").exists()
        assert not any((share / "denied").iterdir())
        assert not list((share / SYNC).rglob(".wdeck-probe-*"))
        assert not [p for p in (share / SYNC).rglob(".wdeck-tmp-*") if p.parent.name != "pause"]
        assert not (share / SYNC / "pause/cancelled").exists()
    assert server.list_counts == dict(versions=2, chunks=1, trees=1), server.list_counts
    # Each walk lists the reserved root, sync-v1, the game, and
    # its leaf exactly once. No extra ancestor walk per object.
    assert server.batch_lists == 16, server.batch_lists
    print("WebDAV immutable directory lists", server.list_counts)
    assert server.conflicts == 4
    assert not any((dav / "corrupt/wdeck-saves-v1").iterdir())


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="save-wire-") as folder:
        main(Path(folder), *sys.argv[1:])
