#!/usr/bin/python3
"""wDeck signed release relay. Run the installed copy with python3 -I -B."""
import argparse
import ctypes
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import runpy
import secrets
import select
import shutil
import signal
import stat
import subprocess
import sys
import time
import urllib.parse
from contextlib import contextmanager
from datetime import timezone
from email.utils import parsedate_to_datetime

HERE = Path(__file__).resolve().parent
INSTALL = runpy.run_path(str(HERE / "install-armada.py"))
SCHEMA = INSTALL["LIBRARY_VERSION"]
MACHINE = os.uname().machine
TARGETS = INSTALL["TARGETS"]
TARGET = TARGETS.get(MACHINE)
MAX_BYTES = 256 * 1024**2
MAX_MANIFEST = 16 * 1024
MAX_RELEASE = 256 * 1024
MAX_LINE = 2048
GITHUB_RELEASES = "https://api.github.com/repos/wbbb0/wDeck/releases"
GITHUB_LATEST = GITHUB_RELEASES + "/latest"
GITHUB_ASSETS = {"release-assets.githubusercontent.com", "objects.githubusercontent.com",
                 "objects-origin.githubusercontent.com", "github-releases.githubusercontent.com"}
MAX_SERIAL = 2**63 - 1
RESERVE = 64 * 1024**2
TAG = re.compile("[a-zA-Z0-9][a-zA-Z0-9_.-]{0,79}")
HEX = re.compile("[0-9a-f]{64}")
ED25519 = bytes.fromhex("302a300506032b6570032100")
SYS = {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}
# OPTIONAL exists for manual rollback to older releases only.
NEEDED = INSTALL["required_files"](TARGET) if TARGET else set()
RELEASE = {"tag", "serial", "tree"}
MANIFEST = {"kind", "channel", "target", "schema", "issued", "expires",
            "tag", "serial", "sha256", "tree", "size"}
STATE = {"version", "trust", "high", "seen", "current", "active", "previous", "pending", "prepared"}
TRUST = {"source", "channel", "key", "target"}


class Failure(Exception):
    pass


class Transient(Failure):
    pass


class RateLimit(Failure):
    def __init__(self, seconds):
        super().__init__("rate-limit")
        self.seconds = seconds


def require(ok, reason="state"):
    if not ok:
        raise Failure(reason)


def valid_number(value, limit=MAX_SERIAL):
    return type(value) is int and 0 < value <= limit


def valid_name(value):
    return isinstance(value, str) and TAG.fullmatch(value)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encode(document):
    return json.dumps(document, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("ascii")


def decode(data):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), "malformed")
        return obj

    try:
        doc = json.loads(data.decode("utf-8"), object_pairs_hook=unique)
    except (ValueError, RecursionError):
        raise Failure("malformed") from None
    require(type(doc) is dict, "malformed")
    return doc


def read_regular(path, maximum, *, private=False):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= maximum)
        if private:
            require(info.st_uid == os.getuid() and info.st_nlink == 1 and info.st_mode & 0o077 == 0)
        data = stream.read(maximum + 1)
        require(len(data) == info.st_size)
        return data


def key_bytes(pem):
    public = subprocess.run(["/usr/bin/openssl", "pkey", "-pubin", "-outform", "DER"],
                            input=pem, capture_output=True, env=SYS, timeout=5)
    require(public.returncode == 0 and public.stdout.startswith(ED25519)
            and len(public.stdout) == len(ED25519) + 32, "signature")
    return public.stdout.hex()


def valid_location(source):
    if not isinstance(source, str) or not source or len(source) > 2048:
        return False
    if any(ord(c) < 32 or ord(c) == 127 for c in source) or "\\" in source:
        return False
    if source.startswith("/"):
        path = Path(source)
        return ".." not in path.parts and source == str(path) and path != Path("/")
    try:
        parsed = urllib.parse.urlsplit(source)
        return (source.startswith("https://") and parsed.hostname and parsed.username is None
                and parsed.password is None and not parsed.query and not parsed.fragment
                and not source.endswith("/") and not any(c.isspace() for c in source)
                and parsed.port != 0 and parsed.netloc.isascii())
    except ValueError:
        return False


def emit(**message):
    print(encode(message).decode("ascii"), flush=True)


def local_file(source, file, destination, maximum, progress):
    root = Path(source)
    try:
        require(root.resolve(strict=True) == root, "source")
        fd = os.open(root / file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= maximum, "size")
            length = copy_limited(stream, destination, maximum, progress)
            require(length == info.st_size, "changed")
    except OSError:
        raise Failure("source") from None


def copy_limited(stream, destination, maximum, progress):
    length = 0
    last = 0
    with destination.open("xb") as output:
        while chunk := stream.read(256 * 1024):
            length += len(chunk)
            require(length <= maximum, "size")
            output.write(chunk)
            if progress and time.monotonic() - last >= 0.25:
                last = time.monotonic()
                emit(event="progress", bytes=length)
    return length


def limited_response(stream):
    status = stream.readline(512)
    if not status:
        return None
    match = re.fullmatch(rb"HTTP/\d(?:\.\d)? (\d{3})(?: [^\r\n]*)?\r\n", status)
    require(match, "source")
    pending = 16 * 1024
    headers = {}
    while pending > 0:
        line = stream.readline(pending)
        if line == b"\r\n":
            return int(match[1]), headers
        require(line.endswith(b"\r\n") and b":" in line, "source")
        pending -= len(line)
        key, value = line[:-2].split(b":", 1)
        key = key.lower()
        if key in (b"location", b"retry-after", b"x-ratelimit-remaining", b"x-ratelimit-reset"):
            require(key not in headers, "source")
            headers[key] = value.strip()
    raise Failure("source")


def rate_delay(headers):
    retry = headers.get(b"retry-after", b"")
    reset = headers.get(b"x-ratelimit-reset", b"")
    now = int(time.time())
    if re.fullmatch(rb"\d{1,12}", retry):
        seconds = int(retry)
    elif retry:
        try:
            stamp = parsedate_to_datetime(retry.decode("ascii"))
            seconds = int(stamp.replace(tzinfo=stamp.tzinfo or timezone.utc).timestamp()) - now + 1
        except (ValueError, TypeError, OverflowError):
            seconds = 60
    elif headers.get(b"x-ratelimit-remaining") == b"0" and re.fullmatch(rb"\d{1,12}", reset):
        seconds = int(reset) - now + 1
    else:
        seconds = 60  # Secondary limit without an explicit delay.
    return max(1, min(86400, seconds))


def redirect_url(raw):
    require(raw and len(raw) <= 8192 and all(33 <= c < 127 for c in raw) and b"\\" not in raw, "source")
    url = raw.decode("ascii")
    try:
        parsed = urllib.parse.urlsplit(url)
        require(parsed.scheme == "https" and parsed.netloc in GITHUB_ASSETS
                and parsed.path.startswith("/") and not parsed.fragment, "source")
    except ValueError:
        raise Failure("source") from None
    return url


def curl_exit(code):
    if code == 63:
        raise Failure("size")
    if code in (5, 6, 7, 16, 18, 28, 52, 55, 56, 92):
        raise Transient("source")
    require(code == 0, "source")


def http_request(url, destination, maximum, deadline, *, progress, accept=None, api=False,
                 redirect=False):
    # No ambient curl configs, credentials, cookies, or automatic redirects.
    env = dict(SYS)
    if os.environ.get("WDECK_UPDATE_ROUTE_PIPE") == "1":
        emit(event="route")
        require(select.select([sys.stdin], [], [], 6)[0], "cancelled")
        route = read_command(16384)
        require(isinstance(route, dict) and set(route) == {"https_proxy", "no_proxy"}
                and all(isinstance(value, str) and "\x00" not in value
                        for value in route.values()), "cancelled")
        env.update(route)
    else:
        for name in ("https_proxy", "HTTPS_PROXY", "no_proxy", "NO_PROXY"):
            if name in os.environ:
                env[name] = os.environ[name]
    remaining = deadline - time.monotonic()
    require(remaining >= 0.1, "source")
    command = ["/usr/bin/curl", "-q", "--proto", "=https", "--globoff", "--silent", "--include",
               "--suppress-connect-headers", "--connect-timeout", "8",
               "--speed-time", "25", "--speed-limit", "256",
               "--max-time", f"{remaining:.3f}", "--max-filesize", str(maximum),
               "--user-agent", "wDeck-updater", "--config", "-"]
    if api:
        command += ["--header", "X-GitHub-Api-Version: 2022-11-28"]
    if accept:
        command += ["--header", "Accept: " + accept]
    with subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as curl:
        try:
            try:
                # CDN URLs can contain a short-lived access grant. Pass it through the pipe.
                curl.stdin.write(("url = " + json.dumps(url, ensure_ascii=False) + "\n").encode("utf-8"))
                curl.stdin.close()
            except BrokenPipeError:
                curl_exit(curl.wait(timeout=2))
                raise Failure("source") from None
            response = limited_response(curl.stdout)
            if response is None:
                curl_exit(curl.wait(timeout=2))
                raise Failure("source")
            status, headers = response
            if status == 302 and redirect:
                return redirect_url(headers.get(b"location"))
            if api and status in (403, 429):
                if (status == 429 or b"retry-after" in headers or headers.get(b"x-ratelimit-remaining") == b"0"
                        or b"rate limit" in curl.stdout.read(4096).lower()):
                    raise RateLimit(rate_delay(headers))
            if status in (408, 500, 502, 503, 504):
                raise Transient("source")
            require(status == 200, "source")
            length = copy_limited(curl.stdout, destination, maximum, progress)
            curl_exit(curl.wait(timeout=2))
            require(length > 0, "source")
            return None
        finally:
            if curl.poll() is None:
                curl.kill()


def fetch_http(url, destination, maximum, deadline, *, progress=False, api=False, asset=False):
    accept = "application/octet-stream" if asset else "application/vnd.github+json" if api else None
    try:
        for attempt in range(3):
            try:
                location = http_request(url, destination, maximum, deadline, progress=progress,
                                        accept=accept, api=api, redirect=asset)
                if location:
                    http_request(location, destination, maximum, deadline, progress=progress)
                return
            except Transient:
                if attempt == 2 or deadline - time.monotonic() < 2:
                    raise
                destination.unlink(missing_ok=True)
                if progress:
                    emit(event="phase", phase="retrying")
                time.sleep(0.5 * (attempt + 1))
    except (OSError, subprocess.TimeoutExpired):
        raise Failure("source") from None


def fetch(source, file, destination, maximum, *, progress=False, deadline=None):
    """Read a fixed child of a local or direct HTTPS source."""
    require(valid_name(file) or TAG.fullmatch(file.removesuffix(".tar.xz")), "source")
    if source.startswith("/"):
        local_file(source, file, destination, maximum, progress)
    else:
        fetch_http(source + "/" + file, destination, maximum,
                   deadline or time.monotonic() + (1200 if progress else 16), progress=progress)


def release_notes(raw):
    if not isinstance(raw, str):
        return None
    # Output is plain text. Drop formatting controls, including direction
    # overrides, and collapse lines and whitespace into a short summary.
    return " ".join("".join(c if c.isprintable() else " " for c in raw[:4096]).split()) or None


class Github:
    def __init__(self, scratch, deadline):
        metadata = scratch / "github.json"
        fetch_http(GITHUB_LATEST, metadata, MAX_RELEASE, deadline, api=True)
        doc = decode(read_regular(metadata, MAX_RELEASE))
        self.tag = doc.get("tag_name")
        self.id = doc.get("id")
        require(valid_name(self.tag) and valid_number(self.id) and doc.get("draft") is False
                and doc.get("prerelease") is False and doc.get("published_at")
                and doc.get("url") == f"{GITHUB_RELEASES}/{self.id}", "source")
        listing = doc.get("assets")
        require(type(listing) is list and 3 <= len(listing) <= 32, "source")
        limits = {"release.json": MAX_MANIFEST, "release.sig": 64, self.tag + ".tar.xz": MAX_BYTES}
        self.assets = {}
        names, ids = set(), set()
        for asset in listing:
            require(type(asset) is dict, "source")
            name, asset_id, size = asset.get("name"), asset.get("id"), asset.get("size")
            require(isinstance(name, str) and 0 < len(name) <= 160 and name not in names
                    and all(c.isprintable() for c in name) and "/" not in name and "\\" not in name
                    and valid_number(asset_id) and asset_id not in ids
                    and (valid_number(size, limits[name]) if name in limits
                         else type(size) is int and 0 <= size <= MAX_BYTES)
                    and asset.get("state") == "uploaded"
                    and asset.get("url") == f"{GITHUB_RELEASES}/assets/{asset_id}", "source")
            names.add(name)
            ids.add(asset_id)
            if name in limits:
                self.assets[name] = (asset_id, size)
        require(self.assets.keys() == limits.keys()
                and self.assets["release.sig"][1] == 64, "source")
        self.notes = release_notes(doc.get("body"))

    def identity(self):
        return [self.id, self.tag, self.assets, self.notes]

    def download(self, file, destination, maximum, *, progress=False, deadline=None):
        asset, size = self.assets[file]
        require(size <= maximum, "size")
        fetch_http(f"{GITHUB_RELEASES}/assets/{asset}", destination, size,
                   deadline or time.monotonic() + 1200, progress=progress, api=True, asset=True)
        require(destination.stat().st_size == size, "size")


def validity(doc):
    now = int(time.time())
    require(valid_number(doc["issued"]) and valid_number(doc["expires"])
            and doc["issued"] <= now + 300 and now < doc["expires"]
            and 0 < doc["expires"] - doc["issued"] <= 90 * 86400, "expired")


def manifest(trust, scratch, source=None, github=None, deadline=None, *, expected_target=None):
    payload = scratch / "release.json"
    sig = scratch / "release.sig"
    key = scratch / "pinned.der"
    if github is None:
        fetch(source or trust["source"], payload.name, payload, MAX_MANIFEST, deadline=deadline)
        fetch(source or trust["source"], sig.name, sig, 64, deadline=deadline)
    else:
        github.download(payload.name, payload, MAX_MANIFEST, deadline=deadline)
        github.download(sig.name, sig, 64, deadline=deadline)
    require(sig.stat().st_size == 64, "signature")
    key.write_bytes(bytes.fromhex(trust["key"]))
    verified = subprocess.run(["/usr/bin/openssl", "pkeyutl", "-verify", "-rawin", "-pubin",
                               "-keyform", "DER", "-inkey", key, "-in", payload, "-sigfile", sig],
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=5, env=SYS)
    require(verified.returncode == 0, "signature")
    raw = read_regular(payload, MAX_MANIFEST)
    doc = decode(raw)
    version = doc.get("kind")
    require((version == "wdeck-release-1" and set(doc) == MANIFEST
             or version == "wdeck-release-2" and set(doc) == MANIFEST | {"min_updater"}
             and type(doc["min_updater"]) is int and doc["min_updater"] == INSTALL["UPDATER_VERSION"])
            and valid_name(doc["tag"])
            and valid_number(doc["serial"]) and valid_number(doc["size"], MAX_BYTES)
            and type(doc["sha256"]) is str and HEX.fullmatch(doc["sha256"])
            and type(doc["tree"]) is str and HEX.fullmatch(doc["tree"]), "malformed")
    require(doc["channel"] == trust["channel"] and doc["target"] == (expected_target or TARGET)
            and doc["schema"] == SCHEMA and type(doc["schema"]) is int, "incompatible")
    validity(doc)
    return doc, digest(raw)


def release(doc):
    return {name: doc[name] for name in RELEASE}


def validate_release(item):
    require(type(item) is dict and set(item) == RELEASE and valid_name(item["tag"])
            and valid_number(item["serial"]) and HEX.fullmatch(item["tree"]))

def component_compatibility(layouts, installed):
    """Pure U5 check; installed is independently verified system-side state.

    layouts contains verified current/target/rollback metadata (None for v1).
    Only enabled components belong in installed: {id: {digest, protocol}}.
    A compatible installed helper need not have the target material's digest.
    This does not grant permission to install or attest the actual services.
    """
    require(type(layouts) in (list, tuple) and 1 <= len(layouts) <= 3
            and type(installed) is dict and installed.keys() <= INSTALL["SYSTEM_COMPONENTS"].keys(), "incompatible")
    ranges = []
    for layout in layouts:
        protocol = {"min": 1, "max": 1} if layout is None else layout["protocol"]
        ranges.append(protocol)
    incompatible = []
    for identity, state in sorted(installed.items()):
        require(type(state) is dict and set(state) == {"digest", "protocol"}
                and type(state["digest"]) is str and HEX.fullmatch(state["digest"])
                and type(state["protocol"]) is int and state["protocol"] > 0, "incompatible")
        if any(not span["min"] <= state["protocol"] <= span["max"] for span in ranges):
            incompatible.append(identity)
    return {"compatible": not incompatible, "incompatible": incompatible}


def verify(directory, item):
    require(directory.is_dir() and directory.resolve(strict=True) == directory, "changed")
    INSTALL["private"](directory)
    # File digests and their independently trusted tree digest are checked
    # before running any dependency or syntax inspection in the installer.
    try:
        INSTALL["verify"](directory, expected_tree=item["tree"], machine=MACHINE)
    except (SystemExit, subprocess.SubprocessError):
        raise Failure("incompatible") from None
    require(all((directory / entry).is_file() for entry in NEEDED), "incompatible")
    for name, value in [("library-version", SCHEMA), ("build-target", TARGET)]:
        require(read_regular(directory / "platform/armada" / name, 64) == f"{value}\n".encode(),
                "incompatible")


def evidence(directory):
    # Reuse the exact file set the installer verified. Check every file again
    # on the far side of the authorization barrier without launching tools.
    snapshot = {}
    # Include every bounded file/directory, including optional signed materials.
    paths = set()
    for path in directory.rglob("*"):
        name = path.relative_to(directory).as_posix()
        require(name in INSTALL["ALLOWED"] | INSTALL["TREE_DIRS"], "incompatible")
        paths.add(name)
        require(len(paths) <= INSTALL["MAX_FILES"] + len(INSTALL["TREE_DIRS"]), "incompatible")
    for name in paths | {""}:
        meta = (directory / name).lstat()
        snapshot[name] = (meta.st_dev, meta.st_ino, meta.st_ctime_ns, meta.st_mtime_ns,
                          meta.st_size, meta.st_mode, meta.st_nlink)
    return snapshot


def validated(directory, item):
    try:
        before = evidence(directory)
        verify(directory, item)
        require(before == evidence(directory), "changed")
        return before
    except OSError:
        raise Failure("incompatible") from None


def sync_tree(root):
    for directory, _, files in os.walk(root, topdown=False):
        for name in files:
            with (Path(directory) / name).open("rb") as item:
                os.fsync(item.fileno())
        INSTALL["sync_dir"](directory)


def read_command(limit=1024):
    line = sys.stdin.buffer.readline(limit + 1)
    require(0 < len(line) <= limit and line.endswith(b"\n"), "cancelled")
    return decode(line)


def approve(token):
    emit(event="ready", proof=token)
    require(select.select([sys.stdin], [], [], 5)[0], "cancelled")
    require(read_command() == {"commit": token}, "cancelled")


def check_space(path, size):
    require(shutil.disk_usage(path).free >= size + MAX_BYTES + RESERVE, "space")


def library_path(base):
    value = os.environ.get("XDG_DATA_HOME", "")
    return (Path(value) / "wdeck" if os.path.isabs(value) else base) / "library.sqlite"


def database_identity(base):
    info = library_path(base).lstat()
    return [info.st_dev, info.st_ino]


def database_ready(base, identity):
    import sqlite3
    from contextlib import closing
    library = library_path(base)
    try:
        require(library.parent.resolve(strict=True) == library.parent, "incompatible")
        INSTALL["owned_file"](library)
        meta = library.lstat()
        require(identity == [meta.st_dev, meta.st_ino] and meta.st_nlink == 1, "incompatible")
        with closing(sqlite3.connect(library.as_uri() + "?mode=ro", uri=True, timeout=0.3)) as db:
            require(INSTALL["version"](db) == SCHEMA and
                    os.path.samestat(meta, library.lstat()), "incompatible")
    except (OSError, SystemExit, sqlite3.Error):
        raise Failure("incompatible") from None


def save(path, state):
    temporary = path.with_name(".update-" + secrets.token_hex(12))
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(encode(state))
            output.flush()
            os.fsync(output.fileno())
        temporary.replace(path)
        INSTALL["sync_dir"](path.parent)
    finally:
        temporary.unlink(missing_ok=True)


@contextmanager
def installation(*, recovery=False):
    base = Path.home().resolve() / ".local/share/wdeck"
    require(TARGET, "unmanaged")
    if recovery:
        # Recovery runs from the independently verified distribution tools.
        # Never ask a failed or only partially installed release to repair itself.
        require(not HERE.is_relative_to(base / "releases")
                and os.environ.get("WDECK_TRIAL") != "1", "unmanaged")
    else:
        require(HERE.parent.parent.parent == base / "releases"
                and HERE.parent.name == "platform" and HERE.name == "armada"
                and valid_name(HERE.parent.parent.name), "unmanaged")
    for root in (base, base / "releases"):
        require(root.resolve(strict=True) == root, "unmanaged")
        INSTALL["private"](root)
    fd = os.open(base / "install.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "r+b") as lock:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.getuid())
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Failure("busy") from None
        require(os.path.samestat(info, (base / "install.lock").lstat()), "changed")
        yield base


def compatible_record(first, second):
    return (not first or not second or first == second or
            (first["serial"] != second["serial"] and first["tag"] != second["tag"]))


def system_registration_present():
    # A protected root marker is only evidence of possible management, never
    # proof of disabled components. Do not inspect its private state contents.
    for path in (Path("/var/lib/wdeck-system"), Path("/etc/wdeck-system")):
        try:
            path.lstat()
        except FileNotFoundError:
            continue
        except OSError:
            return True
        return True
    return False


def system_fallback_allowed(managed):
    """An explicit administrator retirement can supersede remembered inventory."""
    if TARGET != TARGETS["aarch64"]:
        return not managed
    import pwd

    marker = Path("/var/lib/wdeck-system-retired")
    admin = Path("/var/lib/wdeck-admin")
    pending = Path("/var/lib/wdeck-admin-transaction")
    system = Path("/var/usrlocal/libexec/wdeck-system")

    def absent(path):
        try:
            path.lstat()
        except FileNotFoundError:
            return True
        return False

    try:
        if not absent(pending) or not absent(system):
            return False
        if absent(marker):
            return not managed
        # The administrator already checked the physical model and signed
        # materials. Never import code from a recovered user installation.
        compatible = Path("/sys/firmware/devicetree/base/compatible")

        def expected_receipt():
            uid = pwd.getpwnam("armada").pw_uid
            require(uid > 0 and uid == os.getuid() == os.geteuid())
            board = read_regular(compatible, 1024).split(b"\0", 1)[0]
            require(re.fullmatch(rb"[a-z0-9._+-]+,[a-z0-9._+-]+", board))
            return f"wdeck-system-retired-v1 {uid} ".encode("ascii") + board + b"\n"

        # Shared parent directories may remain. Check public service entries,
        # not the contents of private state or the restricted polkit directory.
        entries = (system, pending, Path("/etc/systemd/system/wdeck-system.service"),
                   Path("/etc/dbus-1/system.d/org.wdeck.System1.conf"),
                   Path("/var/usrlocal/share/dbus-1/system-services/org.wdeck.System1.service"),
                   Path("/var/usrlocal/libexec/wdeck-power-session"),
                   Path("/var/usrlocal/libexec/wdeck-armada-power/fan-service"),
                   Path("/etc/systemd/system/armada-powerd.service.d/50-wdeck-fan.conf"),
                   Path("/var/usrlocal/libexec/wdeck-update"),
                   Path("/etc/systemd/system/wdeck-armada-update.service"))
        parents = {parent for path in (*entries, compatible, Path("/etc/wdeck-system"))
                   for parent in path.parents}

        def evidence(info):
            require(stat.S_ISREG(info.st_mode) and info.st_uid == info.st_gid == 0
                    and stat.S_IMODE(info.st_mode) == 0o644 and info.st_nlink == 1
                    and info.st_size == len(expected))
            return info.st_dev, info.st_ino, info.st_mtime_ns, info.st_ctime_ns

        def snapshot():
            roots = []
            for parent in (*parents, admin):
                info = parent.lstat()
                require(stat.S_ISDIR(info.st_mode) and info.st_uid == info.st_gid == 0
                        and not info.st_mode & 0o022)
                if parent == admin:
                    require(stat.S_IMODE(info.st_mode) == 0o700)
                roots.append((info.st_dev, info.st_ino))
            require(not system_registration_present() and all(absent(path) for path in entries))
            return roots, evidence(marker.lstat())

        expected = expected_receipt()
        before = snapshot()
        fd = os.open(marker, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            require(evidence(os.fstat(fd)) == before[1] and stream.read(len(expected) + 1) == expected)
            return expected_receipt() == expected and snapshot() == before and evidence(os.fstat(fd)) == before[1]
    except (Failure, OSError, KeyError, ValueError):
        return False


def validate_inventory(raw):
    """Validate one bounded Inventory reply from a verified service owner."""
    require(len(raw) <= 8192, "system-state")
    result = decode(bytes(raw))
    require(set(result) == {"version", "components", "pending"} and type(result["version"]) is int
            and result["version"] == 1 and type(result["components"]) is dict
            and result["components"].keys() == INSTALL["SYSTEM_COMPONENTS"].keys(), "system-state")
    for state in result["components"].values():
        require(type(state) is dict and set(state) == {"status", "version", "digest", "protocol", "rollback"}
                and type(state["rollback"]) is bool, "system-state")
        if state["status"] == "enabled":
            require(type(state["digest"]) is str and HEX.fullmatch(state["digest"])
                    and state["version"] == state["digest"] and valid_number(state["protocol"]), "system-state")
        else:
            require(state["status"] in ("absent", "unavailable", "missing", "conflict", "recovering")
                    and all(state[key] is None for key in ("digest", "version", "protocol")), "system-state")
    pending = result["pending"]
    require(pending is None or type(pending) is dict and set(pending) == {"operation", "target", "component"}
            and type(pending["operation"]) is str and re.fullmatch("[0-9a-f]{32}", pending["operation"])
            and type(pending["target"]) is str and HEX.fullmatch(pending["target"])
            and pending["component"] in INSTALL["SYSTEM_COMPONENTS"], "system-state")
    return result


def desktop_kit(record, key):
    """Discovery only. Never execute this user-owned path or treat it as trust."""
    data = Path(os.environ.get("XDG_DATA_HOME", ""))
    if not data.is_absolute():
        data = Path.home() / ".local/share"
    target = record["release"]
    kit = data / "applications" / ("wdeck-migrate-" + target["tag"])
    try:
        info = kit.lstat()
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
                or stat.S_IMODE(info.st_mode) != 0o700 or kit.resolve(strict=True) != kit):
            return False
        identity = decode(read_regular(kit / "identity.json", 1024, private=True))
        if (identity != dict(version=1, serial=target["serial"], manifest=record["manifest"],
                             key=digest(bytes.fromhex(key)))
                or decode(read_regular(kit / "target.json", 1024, private=True)) != target):
            return False
        for name in ("wdeck-migrate.desktop", "wdeck-migrate.py", "migration-system.py"):
            read_regular(kit / name, 512 * 1024, private=True)
        return True
    except (Failure, OSError, ValueError, SystemExit):
        return False


def service_advice(components, inventory, registered):
    """A display hint only. The desktop tool verifies sources and live state again."""
    hints = {}
    for component in components:
        group = component["id"]
        if inventory is None:
            hints[group] = "review" if registered else "setup"
            continue
        actual = inventory["components"][group]
        state = actual["status"]
        if inventory["pending"] or state in ("recovering", "unavailable", "conflict"):
            hints[group] = "review"
        elif state == "missing":
            hints[group] = "repair"
        elif state == "absent":
            hints[group] = "setup"
        elif state == "enabled" and actual["digest"] != component["digest"]:
            hints[group] = "update"
    return hints


def system_inventory():
    """Read-only root service query. Never Reserve, Apply or request auth."""
    bus = None
    try:
        import dbus
        bus = dbus.SystemBus(private=True)
        if not bus.name_has_owner("org.wdeck.System1"):
            bus.start_service_by_name("org.wdeck.System1", 0)
        owner = bus.get_name_owner("org.wdeck.System1")
        require(bus.get_unix_user(owner) == 0, "system-state")
        remote = bus.get_object(owner, "/org/wdeck/System1", introspect=False)
        raw = remote.get_dbus_method("Inventory", "org.wdeck.System1")(timeout=5, byte_arrays=True)
        require(bus.get_name_owner("org.wdeck.System1") == owner, "system-state")
        require(len(raw) <= 8192, "system-state")
        return validate_inventory(bytes(raw))
    except ImportError:
        return None
    except Exception as error:
        # An invalid reply is unknown as well; never infer disabled components.
        if isinstance(error, Failure):
            raise
        return None
    finally:
        if bus is not None:
            bus.close()


def remove_owned_tree(root, names):
    """Bounded cleanup after a caller has checked ownership and its full shape."""
    snapshot = {}
    for path in root.rglob("*"):
        name = path.relative_to(root).as_posix()
        info = path.lstat()
        require(name in names and info.st_uid == os.getuid() and not info.st_mode & 0o077
                and (stat.S_ISDIR(info.st_mode) or stat.S_ISREG(info.st_mode) and info.st_nlink == 1), "materials")
        snapshot[path] = info
        require(len(snapshot) <= INSTALL["MAX_FILES"] + len(INSTALL["TREE_DIRS"]), "materials")
    for path in sorted(snapshot, key=lambda item: len(item.parts), reverse=True):
        info = snapshot[path]
        require(os.path.samestat(info, path.lstat()), "changed")
        path.rmdir() if stat.S_ISDIR(info.st_mode) else path.unlink()
    root.rmdir()
    INSTALL["sync_dir"](root.parent)


class Journal:
    def __init__(self, base):
        self.base = base
        self.file = base / "update-state.json"
        self.config = base / "update-trust.json"
        self.running = HERE.parent.parent.name
        self.releases = base / "releases"
        self.library = None

    @property
    def materials(self):
        return self.base / "update-materials"

    def installable_prepared(self):
        state = self.data
        item = state["prepared"]
        if (state["active"] != state["current"] or state["pending"] not in (None, item)
                or item in (state["current"], state["previous"])):
            return None
        return item

    def advisory_record(self):
        try:
            return self.material_record()
        except (Failure, OSError, ValueError):
            if self.installable_prepared() is not None:
                raise
            # A damaged optional copy must not conceal the running version.
            # Mutations continue to require the full material inventory.
            return None

    def material_record(self, *, allow_incomplete=False):
        if not os.path.lexists(self.materials):
            return None
        INSTALL["private"](self.materials)
        names = set()
        for path in self.materials.iterdir():
            require(path.name in {"record.json", "release.json", "release.sig", "bundle"}
                    and len(names) < 4, "materials")
            info = path.lstat()
            require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid()
                    and info.st_nlink == 1 and not info.st_mode & 0o077, "materials")
            names.add(path.name)
        require("record.json" in names, "materials")
        record = decode(read_regular(self.materials / "record.json", INSTALL["MAX_LAYOUT"], private=True))
        require(set(record) in ({"version", "trust", "manifest", "release", "size"},
                               {"version", "trust", "manifest", "release", "size", "cleanup"})
                and valid_number(record["size"], MAX_BYTES) and type(record["version"]) is int
                and record["version"] == 1 and record["trust"] == digest(encode(self.trust))
                and type(record["manifest"]) is str and HEX.fullmatch(record["manifest"]), "materials")
        validate_release(record["release"])
        if "cleanup" not in record:
            if len(names) != 4:
                # Obsolete originals are optional. Never discard the identity
                # needed to exchange the set after a new verified download.
                require(record["release"] in (self.data["current"], self.data["active"],
                                              self.data["previous"]), "materials")
                if not allow_incomplete:
                    return None
        else:
            cleanup = record["cleanup"]
            require(type(cleanup) is dict and "" in cleanup and len(cleanup) <= INSTALL["MAX_FILES"] + len(INSTALL["TREE_DIRS"]) + 1
                    and cleanup.keys() <= INSTALL["ALLOWED"] | INSTALL["TREE_DIRS"] | {""}
                    and all(type(meta) is list and len(meta) == 7 and all(type(n) is int for n in meta)
                            for meta in cleanup.values()), "materials")
        return record

    def matches_originals(self, doc, scratch):
        # Compare against the freshly authenticated manifest and signature.
        try:
            for name, limit in (("release.json", MAX_MANIFEST), ("release.sig", 64)):
                if read_regular(self.materials / name, limit, private=True) != read_regular(scratch / name, limit):
                    return False
            fd = os.open(self.materials / "bundle", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(fd)
                return (stat.S_ISREG(info.st_mode) and info.st_size == doc["size"]
                        and hashlib.file_digest(stream, "sha256").hexdigest() == doc["sha256"])
        except (OSError, Failure):
            return False

    def retain(self, doc, scratch, source, github):
        record = {"version": 1, "size": doc["size"], "trust": digest(encode(self.trust)),
                  "manifest": digest(read_regular(scratch / "release.json", MAX_MANIFEST)), "release": release(doc)}
        before = self.material_record(allow_incomplete=True)
        if before is not None:
            if before == record and self.matches_originals(doc, scratch):
                return
            require(before == record or before["release"] in (
                self.data["current"], self.data["active"], self.data["previous"]), "materials-conflict")
        if not (scratch / "bundle").exists():
            if github:
                github.download(doc["tag"] + ".tar.xz", scratch / "bundle", doc["size"], progress=True)
            else:
                fetch(source, doc["tag"] + ".tar.xz", scratch / "bundle", doc["size"], progress=True)
        with (scratch / "bundle").open("rb") as stream:
            require(os.fstat(stream.fileno()).st_size == doc["size"]
                    and hashlib.file_digest(stream, "sha256").hexdigest() == doc["sha256"], "checksum")
        require(shutil.disk_usage(self.base).free >= doc["size"] + RESERVE, "space")
        stage = scratch / "retained"
        stage.mkdir(mode=0o700)
        for name in ("release.json", "release.sig", "bundle"):
            with (scratch / name).open("rb") as source, (stage / name).open("xb") as out:
                shutil.copyfileobj(source, out, 512 * 1024)
        save(stage / "record.json", record)
        sync_tree(stage)
        rename = ctypes.CDLL(None, use_errno=True).renameat2
        rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
        # Replace a previous handoff only after verifying the new materials.
        # The old set is now under the registered scratch tree for recovery.
        require(self.material_record(allow_incomplete=True) == before, "materials-conflict")
        flag = 2 if before else 1  # RENAME_EXCHANGE or RENAME_NOREPLACE
        require(rename(-100, os.fsencode(stage), -100, os.fsencode(self.materials), flag) == 0,
                "materials-conflict")
        INSTALL["sync_dir"](self.base)

    def resumed(self, scratch):
        record = self.material_record()
        require(record is not None and "cleanup" not in record, "materials")
        doc, stamp = manifest(self.trust, scratch, str(self.materials))
        require(stamp == record["manifest"] and release(doc) == record["release"], "materials")
        self.accept(doc, stamp)
        require(doc["size"] == record["size"], "materials")
        emit(event="verifying")
        with (self.materials / "bundle").open("rb") as stream:
            info = os.fstat(stream.fileno())
            require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and info.st_nlink == 1
                    and not info.st_mode & 0o077 and info.st_size == doc["size"], "materials")
            checksum, count, last = hashlib.sha256(), 0, time.monotonic()
            while chunk := stream.read(512 * 1024):
                count += len(chunk)
                require(count <= doc["size"], "size")
                checksum.update(chunk)
                now = time.monotonic()
                if now - last >= 0.25 or count == doc["size"]:
                    emit(event="verify_progress", bytes=count, total=doc["size"])
                    last = now
            require(count == doc["size"] and checksum.hexdigest() == doc["sha256"], "checksum")
            stream.seek(0)
            try:
                INSTALL["inspect_archive"](stream)
            except SystemExit:
                raise Failure("incompatible") from None
        return doc

    def component_gate(self, target, *, recovery=False, inventory=...):
        layouts = []
        for item in (self.data["active"], target, self.fallback()):
            if item is not None:
                directory = self.releases / item["tag"]
                try:
                    validated(directory, item)
                except (Failure, OSError):
                    if recovery and item != target:
                        continue
                    raise
                layouts.append(INSTALL["release_layout"](directory))
        if inventory is Ellipsis:
            inventory = system_inventory()
        remembered = self.base / "update-components.json"
        managed = set()
        if os.path.lexists(remembered):
            data = decode(read_regular(remembered, 512, private=True))
            require(set(data) == {"version", "managed"} and data["version"] == 1
                    and type(data["managed"]) is list and all(type(x) is str for x in data["managed"])
                    and set(data["managed"]) <= INSTALL["SYSTEM_COMPONENTS"].keys(), "system-state")
            managed = set(data["managed"])
        if inventory is not None:
            enabled = {key: {"digest": value["digest"], "protocol": value["protocol"]}
                       for key, value in inventory["components"].items() if value["status"] == "enabled"}
            observed = set(enabled) | {key for key, value in inventory["components"].items()
                                       if value["status"] in ("missing", "conflict", "recovering")}
            if observed - managed:
                managed.update(observed)
                save(remembered, {"version": 1, "managed": sorted(managed)})
            if inventory["pending"] is not None or any(value["status"] in ("missing", "conflict", "recovering")
                                                      for value in inventory["components"].values()):
                return "system-recovery"
            if not component_compatibility(layouts, enabled)["compatible"]:
                return "system-incompatible"
            unknown = {key for key, value in inventory["components"].items() if value["status"] == "unavailable"}
            if managed & unknown:
                return "system-unavailable"
            if not unknown:
                return None
        elif system_registration_present() or not system_fallback_allowed(managed):
            return "system-unavailable"
        # No current managed installation. Preserve legacy protocol 1;
        # optional new materials do not install or replace any system files.
        for layout in layouts:
            if layout is not None and (not layout["protocol"]["min"] <= 1 <= layout["protocol"]["max"]
                    or any(not component["optional"] for component in layout["components"])):
                return "system-required"
        return None

    def discard_materials(self, request, scratch):
        record = self.material_record()
        require(record is not None and request.get("proof") == self.token("discard", record), "changed")
        item = record["release"]
        require(self.data["current"] == self.data["active"] and self.running == self.data["current"]["tag"]
                and (item == self.data["prepared"] or "cleanup" in record and self.data["prepared"] is None)
                and item not in (self.data["current"], self.data["active"], self.data["previous"]), "changed")
        self.library = request.get("library")
        link = self.selection_link()
        final = self.releases / item["tag"]
        snapshot = None if "cleanup" in record else validated(final, item)
        self.consistent(None, link)
        approve(request["proof"])
        self.consistent(None, link)
        require(self.material_record() == record, "changed")
        if snapshot is not None:
            require(evidence(final) == snapshot, "changed")
            record = dict(record, cleanup={name: list(meta) for name, meta in snapshot.items()})
            save(self.materials / "record.json", record)
        if os.path.lexists(final):
            cleanup = record["cleanup"]
            info = final.lstat()
            require(stat.S_ISDIR(info.st_mode) and [info.st_dev, info.st_ino] == cleanup[""][:2], "changed")
            paths = []
            for path in final.rglob("*"):
                name, info = path.relative_to(final).as_posix(), path.lstat()
                require(name in cleanup and info.st_uid == os.getuid() and not info.st_mode & 0o077, "materials")
                expected = cleanup[name]
                current = [info.st_dev, info.st_ino, info.st_ctime_ns, info.st_mtime_ns,
                           info.st_size, info.st_mode, info.st_nlink]
                require(stat.S_ISDIR(info.st_mode) and current[:2] == expected[:2]
                        or stat.S_ISREG(info.st_mode) and current == expected, "changed")
                paths.append((path, info))
            for path, info in sorted(paths, key=lambda pair: len(pair[0].parts), reverse=True):
                require(os.path.samestat(info, path.lstat()), "changed")
                path.rmdir() if stat.S_ISDIR(info.st_mode) else path.unlink()
            final.rmdir()
            INSTALL["sync_dir"](final.parent)
        self.data["prepared"] = None
        if self.data["pending"] == item:
            self.data["pending"] = None
        save(self.file, self.data)
        self.materials.rename(scratch / "retired")
        INSTALL["sync_dir"](self.base)
        self.report(discarded=item["tag"])

    def selected(self):
        tag = self.selection_link()[0]
        require((self.releases / tag).is_dir(), "changed")
        return tag

    def bootstrap(self, args):
        require(not os.path.lexists(self.config), "enrolled")
        link = self.selection_link()
        require(link[0] == self.running and valid_number(args.serial)
                and valid_name(args.channel) and HEX.fullmatch(args.tree)
                and valid_location(args.source), "unmanaged")
        require(args.source != GITHUB_LATEST or args.channel == "stable" and TARGET == "armada-aarch64",
                "incompatible")
        item = {"tag": self.running, "tree": args.tree, "serial": args.serial}
        trust = {"key": key_bytes(read_regular(args.public, 1024)), "source": args.source,
                 "target": TARGET, "channel": args.channel}
        initial = {"version": 1, "trust": digest(encode(trust)), "high": args.serial, "seen": None,
                   "current": item, "active": item, "previous": None, "pending": None, "prepared": None}
        interrupted = os.path.lexists(self.file)
        if interrupted:
            # The first save can survive a failed trust write. Complete only
            # that exact initial enrollment and leave the journal intact.
            require(self.state() == initial, "enrolled")
        directory = self.releases / self.running
        tree = validated(directory, item)
        if not interrupted:
            require(not os.path.lexists(self.file) and self.selection_link() == link, "changed")
            save(self.file, initial)
        require(self.state() == initial and self.selection_link() == link and evidence(directory) == tree
                and not os.path.lexists(self.config), "changed")
        save(self.config, trust)
        emit(event="enrolled", tag=self.running)

    def state(self):
        state = decode(read_regular(self.file, 8192, private=True))
        require(set(state) == STATE and valid_number(state["version"], 1) and valid_number(state["high"])
                and HEX.fullmatch(state["trust"])
                and (state["seen"] is None or HEX.fullmatch(state["seen"])))
        validate_release(state["current"])
        validate_release(state["active"])
        records = []
        for record in ("current", "active", "previous", "pending", "prepared"):
            item = state[record]
            if item is not None:
                validate_release(item)
                require(item["serial"] <= state["high"]
                        and all(compatible_record(item, other) for other in records))
                records.append(item)
        return state

    def read_trusted(self):
        if not os.path.lexists(self.file) and not os.path.lexists(self.config):
            raise Failure("unconfigured")
        trust = decode(read_regular(self.config, 8192, private=True))
        state = self.state()
        require(set(trust) == TRUST and digest(encode(trust)) == state["trust"]
                and valid_name(trust["channel"]) and trust["target"] == TARGET
                and valid_location(trust["source"]))
        key = bytes.fromhex(trust["key"])
        require(key.startswith(ED25519) and len(key) == len(ED25519) + 32)
        self.trust, self.data = trust, state

    def load(self):
        self.read_trusted()
        state = self.data
        chosen = self.selected()
        pending = state["pending"]
        if pending and pending["tag"] == chosen:
            # Crash after the selection but before the final journal write.
            verify(self.releases / chosen, pending)
            self.finish()
        require(chosen == state["current"]["tag"], "changed")
        require(self.running in (chosen, state["active"]["tag"]), "changed")
        for record in ("current", "active"):
            item = state[record]
            if item and item["tag"] in (chosen, self.running):
                require(digest(read_regular(self.releases / item["tag"] / "SHA256SUMS", 16384))
                        == item["tree"], "changed")

    def activate(self, library, require_selected=False):
        # Only the ready session requests activation. Inspect and recovery
        # can open the journal without treating the selected tree as booted.
        state = self.data
        link = self.selection_link()
        current, active = state["current"], state["active"]
        require(link[0] == current["tag"] and (not require_selected or self.running == link[0]), "changed")
        item = current if self.running == link[0] else active
        require(item["tag"] == self.running, "changed")
        self.library = library
        self.consistent(None, link)
        directory = self.releases / self.running
        tree = validated(directory, item)
        if require_selected or item != active:
            # Ask the ready core again after the slow file checks. The reply
            # is private to this invocation and cannot authorize an install.
            approve(self.running)
        self.consistent(None, link)
        require(evidence(directory) == tree, "changed")
        if item != active:
            require(self.component_gate(item, recovery=item["serial"] < active["serial"]) is None, "system-required")
            state["previous"] = active
            state["active"] = item
            save(self.file, state)
        self.report()

    def selection_link(self):
        # A failed release may have disappeared. Inspect the exact symlink made
        # by the installer without reading any code through that link.
        path = self.base / "current"
        info = path.lstat()
        require(stat.S_ISLNK(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.getuid(),
                "changed")
        raw = os.readlink(path)
        tag = raw.removeprefix("releases/")
        require(valid_name(tag) and raw == "releases/" + tag, "changed")
        directory = self.releases / tag
        if os.path.lexists(directory):
            require(stat.S_ISDIR(directory.lstat().st_mode), "changed")
        return tag, info.st_dev, info.st_ino, info.st_ctime_ns

    def recovery_options(self, chosen, requested):
        state = self.data
        active, current = state["active"], state["current"]
        prior, pending = state["previous"], state["pending"]
        if prior is not None and prior["serial"] >= active["serial"]:
            prior = None

        # A selection can be ahead of its journal write, or already point to
        # a known rollback after a manual repair. A download is not history.
        switched = pending is not None and chosen == pending["tag"] and pending != current
        if switched:
            require(pending in (active, prior, state["prepared"]), "changed")
        was_prior = prior is not None and chosen == prior["tag"]
        require(switched or was_prior or chosen in (active["tag"], current["tag"]), "changed")

        # Always describe the actual selection. Retrying a recovery, including
        # after the rename but before finish(), must not undo it by default.
        if was_prior:
            options = {"target": prior, "withdraw": active}
        elif chosen == active["tag"] and current in (active, prior):
            if prior is not None:
                options = {"target": prior}
            else:
                require(pending or requested == chosen, "no-fallback")
                options = {"target": active}
        else:
            # The newer copy was selected but never booted. This also covers
            # a manual return to the active copy that has not been recorded.
            options = {"target": active}
            if prior is not None:
                options["alternative"] = prior
        return options, switched

    def recover(self, requested, *, expected_library=None):
        """Explicit offline rollback. Never adopt a version or rotate trust here."""
        self.read_trusted()
        link = self.selection_link()
        options, switched = self.recovery_options(link[0], requested)
        if requested is None:
            emit(event="recovery", selected=link[0],
                 **{kind: record["tag"] for kind, record in options.items()})
            return
        if requested == link[0] == self.data["active"]["tag"]:
            item = self.data["active"]  # retry or withdraw an unselected intent
        else:
            item = next((r for r in options.values() if r["tag"] == requested), None)
            require(item is not None, "changed")

        self.library = database_identity(self.base)
        require(expected_library is None or self.library == expected_library, "incompatible")
        final = self.releases / item["tag"]
        tree = validated(final, item)
        require(self.component_gate(item, recovery=True) is None, "system-required")

        def recheck():
            require(self.selection_link() == link and self.state() == self.data
                    and decode(read_regular(self.config, 8192, private=True)) == self.trust, "changed")
            database_ready(self.base, self.library)
            require(final.resolve(strict=True) == final and evidence(final) == tree, "changed")

        recheck()
        if switched:
            # Commit the observed pointer before replacing its only intent.
            # Another interruption here must still leave a known selection.
            self.finish()
            recheck()
        if link[0] != requested or self.data["current"] != item or self.data["pending"] is not None:
            self.intent(item)
            recheck()
            if link[0] != requested:
                INSTALL["select_release"](final, self.base, False, before_switch=recheck)
                link = self.selection_link()
            require(link[0] == requested, "changed")
            recheck()
            self.finish()
        emit(event="recovered", selected=requested)

    def fallback(self):
        if self.data["current"] != self.data["active"]:
            return self.data["active"]
        prior = self.data["previous"]
        if prior and prior["serial"] < self.data["current"]["serial"]:
            return prior
        return None

    def finish(self):
        state = self.data
        state["current"] = state["pending"]
        state["pending"] = None
        save(self.file, state)

    def accept(self, doc, stamp):
        high = self.data["high"]
        item = release(doc)
        require(doc["serial"] >= high, "older")
        if doc["serial"] == high:
            require(self.data["seen"] == stamp or
                    (self.data["seen"] is None and item == self.data["current"]), "older")
        # Only the running tree can be renewed without installation. After
        # rollback, a freshly signed version of the old tree is an upgrade.
        active = self.data["active"]
        renewed = item != active and item["tree"] == active["tree"]
        for name in ("current", "active", "previous", "pending", "prepared"):
            record = self.data[name]
            require(compatible_record(record, item) or
                    renewed and record == active and item["serial"] > active["serial"], "changed")
        if self.data["seen"] != stamp:
            self.data.update(high=doc["serial"], seen=stamp)
            save(self.file, self.data)
        return renewed

    def token(self, operation, target):
        return digest(encode([operation, self.running, self.data, target]))

    def relogin_required(self):
        try:
            current = self.data["current"]
            running = next(item for item in (self.data["active"], self.data["previous"], current)
                           if item is not None and item["tag"] == self.running)
            source, target = self.releases / self.running, self.releases / current["tag"]
            before = validated(source, running)
            after = validated(target, current)
            guard = source / "platform/armada/core-handoff.py"
            if not guard.is_file():
                return True
            resident = runpy.run_path(str(guard))["RESIDENT"]
            hashes = []
            for root in (source, target):
                lines = read_regular(root / "SHA256SUMS", 16384).decode("ascii").splitlines()
                manifest = {name: checksum for checksum, name in (line.split("  ", 1) for line in lines)}
                require(resident <= manifest.keys(), "incompatible")
                hashes.append({name: manifest[name] for name in resident})
            require(evidence(source) == before and evidence(target) == after, "changed")
            return hashes[0] != hashes[1]
        except (Exception, SystemExit):
            return True

    def maintenance_candidate(self, item):
        # The protected service can still reject this candidate. An earlier
        # release already fails the local signed manifest high-water mark.
        return item["serial"] >= self.data["high"]

    def maintenance(self, record):
        # Older installers did not retain the signed bundle. The current
        # verified layout can still identify optional groups for the UI.
        current = self.data["current"]
        if (current["tag"] != self.running or current != self.data["active"]
                or self.data["pending"] not in (None, self.installable_prepared()) or record and "cleanup" in record):
            return None
        prepared = self.installable_prepared()
        item = prepared if record and record["release"] == prepared else current
        directory = self.releases / item["tag"]
        try:
            checksums = read_regular(directory / "SHA256SUMS", 16384)
            require(digest(checksums) == item["tree"], "changed")
            name = INSTALL["LAYOUT"]
            layout = read_regular(directory / name, INSTALL["MAX_LAYOUT"])
            require((digest(layout) + "  " + name).encode() in checksums.splitlines(), "changed")
            groups = decode(layout)["components"]
            if not groups:
                return None
            inventory = system_inventory()
            advice = service_advice(groups, inventory, inventory is None and system_registration_present())
            if advice:
                if not self.maintenance_candidate(item):
                    advice = {group: "review" if hint in ("update", "setup") else hint
                              for group, hint in advice.items()}
                advice["desktop_kit"] = bool(record and record["release"] == item
                                             and desktop_kit(record, self.trust["key"]))
            return advice
        except (OSError, Failure, KeyError, TypeError, ValueError):
            return None

    def report(self, candidate=None, github=None, *, reason=None, discarded=None):
        current = self.data["current"]
        previous = self.fallback()
        changing = current["tag"] != self.running
        result = {"event": "status", "selected": current["tag"], "active": self.data["active"]["tag"],
                  "channel": self.trust["channel"], "selected_serial": current["serial"],
                  "source_kind": "github" if self.trust["source"] == GITHUB_LATEST else
                                 "local" if self.trust["source"].startswith("/") else "https"}
        if changing:
            result["relogin_required"] = self.relogin_required()
        if previous and previous["tag"] != current["tag"]:
            result.update(previous=previous["tag"], rollback=self.token("rollback", previous))
        record = self.advisory_record()
        if (record is not None and (record["release"] == self.installable_prepared() or "cleanup" in record)
                and self.data["active"] == current and current["tag"] == self.running
                and self.selection_link()[0] == current["tag"]
                and record["release"] not in (current, self.data["active"], self.data["previous"])):
            result.update(prepared=record["release"]["tag"], discard=self.token("discard", record))
            if "cleanup" in record:
                result["update_phase"] = "discarding"
            else:
                if reason is None:
                    reason = self.component_gate(record["release"])
                result.update(**{"continue": self.token("continue", record)}, prepared_size=record["size"],
                              update_phase="system-required" if reason else "prepared",
                              system_state="unknown" if reason == "system-unavailable" else "blocked" if reason else "verified")
                if reason:
                    result["reason"] = reason
            candidate = None
        if discarded is not None:
            result["discarded"] = discarded
        advice = self.maintenance(record)
        if advice:
            result["maintenance"] = advice
        if candidate and not changing and candidate["serial"] > current["serial"]:
            result.update(candidate=candidate["tag"], size=candidate["size"], candidate_serial=candidate["serial"],
                          install=self.install_token(candidate, github))
            notes = github.notes if github else None
            if notes:
                remaining = MAX_LINE - len(encode(dict(result, notes=""))) - 1
                for i, char in enumerate(notes):
                    remaining -= len(encode(char)) - 2  # outside quotes, after JSON escaping
                    if remaining < 0:
                        notes = notes[:i].rstrip()
                        break
                if notes:
                    result["notes"] = notes
        emit(**result)

    def install_token(self, candidate, github):
        return self.token("install", [candidate, github.identity()] if github else candidate)

    def prepare(self, doc, scratch, source, github):
        item = release(doc)
        final = self.releases / item["tag"]
        emit(event="phase", phase="checking")
        if os.path.lexists(final):
            # A previously withdrawn tree can only be reused with a fresh,
            # matching release manifest and verification of the complete tree.
            require(item in (self.data["previous"], self.data["pending"], self.data["prepared"]),
                    "conflict")
            tree = validated(final, item)
            require(os.path.lexists(final / INSTALL["LAYOUT"]) == (doc["kind"] == "wdeck-release-2"),
                    "incompatible")
            return final, tree
        check_space(self.releases, doc["size"])
        archive = scratch / "bundle"
        package = item["tag"] + ".tar.xz"
        if github:
            github.download(package, archive, doc["size"], progress=True)
        else:
            fetch(source, package, archive, doc["size"], progress=True)
        require(archive.stat().st_size == doc["size"], "size")
        fresh = scratch / "unpacked"
        fresh.mkdir(mode=0o700)
        emit(event="verifying")
        with archive.open("rb") as stream:
            verified = hashlib.sha256()
            count = 0
            last = time.monotonic()
            while chunk := stream.read(512 * 1024):
                verified.update(chunk)
                count += len(chunk)
                require(count <= doc["size"], "size")
                now = time.monotonic()
                if now - last >= 0.25 or count == doc["size"]:
                    emit(event="verify_progress", bytes=count, total=doc["size"])
                    last = now
            require(count == doc["size"] and verified.hexdigest() == doc["sha256"], "checksum")
            stream.seek(0)
            emit(event="phase", phase="extracting")
            try:
                INSTALL["extract"](stream, fresh)
            except SystemExit:
                raise Failure("incompatible") from None
        require((INSTALL["LAYOUT"] in {p.name for p in fresh.iterdir()})
                == (doc["kind"] == "wdeck-release-2"), "incompatible")
        emit(event="phase", phase="checking")
        tree = validated(fresh, item)
        sync_tree(fresh)
        self.data["prepared"] = item
        self.intent(item)
        require(not os.path.lexists(final), "conflict")
        fresh.rename(final)
        INSTALL["sync_dir"](self.releases)
        # rename changes the directory ctime. Require all member identities
        # and the directory inode, relative paths and remaining metadata.
        published = evidence(final)
        require(tree[""][:2] == published[""][:2] and tree[""][3:] == published[""][3:]
                and all(meta == published[name] for name, meta in tree.items() if name), "changed")
        return final, published

    def intent(self, item):
        self.data["pending"] = item
        save(self.file, self.data)

    def consistent(self, doc, link):
        require(self.state() == self.data and self.selection_link() == link
                and link[0] == self.data["current"]["tag"]
                and decode(read_regular(self.config, 8192, private=True)) == self.trust, "changed")
        if doc:
            validity(doc)
        database_ready(self.base, self.library)

    def action(self, request, scratch, *, local=None):
        op = request["op"]
        doc = github = None
        source = self.trust["source"] if local is None else request["source"]
        current = self.data["current"]
        if op == "continue":
            record = self.material_record()
            require(record is not None and request.get("proof") == self.token("continue", record), "changed")
            token = request["proof"]
            doc = self.resumed(scratch)
            item = release(doc)
            require("cleanup" not in record and item == self.data["prepared"]
                    and item not in (current, self.data["active"], self.data["previous"])
                    and current == self.data["active"]
                    and current["tag"] == self.running, "changed")
        elif op == "rollback":
            item = self.fallback()
            require(item and item["tag"] != current["tag"], "changed")
            token = self.token(op, item)
        else:
            require(current["tag"] == self.running and self.data["active"] == current, "changed")
            deadline = time.monotonic() + 40
            if source == GITHUB_LATEST:
                require(self.trust["channel"] == "stable" and TARGET == "armada-aarch64", "incompatible")
                github = Github(scratch, deadline)
            doc, stamp = manifest(self.trust, scratch, source, github, deadline)
            if github:
                require(doc["tag"] == github.tag
                        and doc["size"] == github.assets[github.tag + ".tar.xz"][1], "changed")
            require(local is None or local == doc["tag"], "changed")
            renewal = self.accept(doc, stamp)
            if op == "check" or local is not None and renewal:
                self.report(None if renewal else doc, github)
                return
            require(op == "install" and not renewal and doc["serial"] > current["serial"],
                    "candidate-changed" if local is None else "older")
            token = self.install_token(doc, github)
            item = release(doc)
        require(local is not None or request.get("proof") == token,
                "candidate-changed" if op == "install" else "changed")
        self.library = request.get("library")
        link = self.selection_link()

        def consistent():
            self.consistent(doc, link)

        consistent()
        active = self.releases / current["tag"]
        current_tree = validated(active, current)
        if doc and op != "continue":
            existing = self.material_record()
            require(existing is None or existing["release"] in (
                item, self.data["current"], self.data["active"], self.data["previous"]), "materials-conflict")
            final, target_tree = self.prepare(doc, scratch, source, github)
        else:
            final = self.releases / item["tag"]
            target_tree = validated(final, item)
        reason = self.component_gate(item)
        # A compatible frontend may activate without any system changes. Keep
        # one last signed set for the independently authenticated desktop tool.
        combined = bool(doc and doc["kind"] == "wdeck-release-2"
                        and INSTALL["release_layout"](final)["components"])
        if doc and op != "continue" and (reason or combined):
            self.retain(doc, scratch, source, github)
        if reason:
            if self.data["pending"] == item:
                self.data["pending"] = None
                save(self.file, self.data)
            require(op != "rollback", reason)
            self.report(reason=reason)
            return
        if self.data["pending"] != item:
            self.intent(item)

        def before_switch():
            consistent()
            try:
                require(final.resolve(strict=True) == final and active.resolve(strict=True) == active
                        and current_tree == evidence(active) and target_tree == evidence(final), "changed")
            except OSError:
                raise Failure("changed") from None
            require(self.component_gate(item) is None, "system-required")

        before_switch()
        if local is None:
            approve(token)
        else:
            emit(event="phase", phase="committing")
        INSTALL["select_release"](final, self.base, False, before_switch=before_switch)
        require(self.selection_link()[0] == item["tag"] and self.state() == self.data
                and decode(read_regular(self.config, 8192, private=True)) == self.trust, "changed")
        self.finish()
        if not combined and op != "rollback":
            record = self.material_record()
            if record is not None and record["release"] == item:
                remove_owned_tree(self.materials, {"record.json", "release.json", "release.sig", "bundle"})
        self.report()


def private_mount(path):
    # Device numbers alone cannot distinguish a bind mount on the same volume.
    fd = os.open(path, os.O_PATH | os.O_NOFOLLOW)
    try:
        with open(f"/proc/self/fdinfo/{fd}", encoding="ascii") as details:
            return next(int(line.split()[1]) for line in details if line.startswith("mnt_id:"))
    finally:
        os.close(fd)


def reclaim(base):
    """Only touch the work tree whose identity we persisted while holding install.lock."""
    record = base / "update-work.json"
    if not os.path.lexists(record):
        return
    info = decode(read_regular(record, 512, private=True))
    require(set(info) == {"id", "inode", "dev"} and re.fullmatch("[0-9a-f]{32}", info["id"])
            and type(info["inode"]) is int and type(info["dev"]) is int, "scratch")
    releases = base / "releases"
    root = releases / (".frontend-" + info["id"])
    if os.path.lexists(root):
        st = root.lstat()
        require(stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid() and st.st_mode & 0o077 == 0
                and (st.st_dev, st.st_ino) == (info["dev"], info["inode"]), "scratch")
        mount = private_mount(releases)
        require(private_mount(root) == mount, "scratch")
        directories = {"unpacked", "retained", "retired"} | {"unpacked/" + item for item in INSTALL["TREE_DIRS"]}
        regular = {"release.json", "release.sig", "pinned.der", "bundle", "github.json"}
        regular.update(prefix + "/" + name for prefix in ("retained", "retired")
                       for name in ("record.json", "release.json", "release.sig", "bundle"))
        regular.update("unpacked/" + item for item in INSTALL["ALLOWED"])
        # Validate the bounded shape before removing anything. Don't follow symlinks.
        todo, checked = [root], []
        while todo:
            directory = todo.pop()
            for path in directory.iterdir():
                name, meta = str(path.relative_to(root)), path.lstat()
                require(meta.st_uid == os.getuid() and private_mount(path) == mount, "scratch")
                if name in directories and stat.S_ISDIR(meta.st_mode):
                    todo.append(path)
                else:
                    require(name in regular and stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1,
                            "scratch")
                checked.append((path, meta))
        for path, meta in reversed(checked):
            require(os.path.samestat(meta, path.lstat()), "scratch")
            if stat.S_ISDIR(meta.st_mode):
                path.rmdir()
            else:
                path.unlink()
        root.rmdir()
        INSTALL["sync_dir"](releases)
    record.unlink()
    INSTALL["sync_dir"](base)


@contextmanager
def workspace(base):
    uid = secrets.token_hex(16)
    root = base / "releases" / (".frontend-" + uid)
    root.mkdir(mode=0o700)
    try:
        stat_root = root.lstat()
        INSTALL["sync_dir"](root.parent)
        save(base / "update-work.json",
             {"id": uid, "dev": stat_root.st_dev, "inode": stat_root.st_ino})
        yield root
    finally:
        reclaim(base)


def interrupt(_signum, _frame):
    raise Failure("cancelled")


def run():
    os.umask(0o077)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    for kind, limit in [(resource.RLIMIT_AS, 768 * 1024**2),
                        (resource.RLIMIT_FSIZE, MAX_BYTES), (resource.RLIMIT_NOFILE, 128)]:
        _, hard = resource.getrlimit(kind)
        bound = limit if hard == resource.RLIM_INFINITY else min(limit, hard)
        resource.setrlimit(kind, (bound, bound))
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGALRM, interrupt)
    signal.alarm(1350)
    if sys.argv[1:2] == ["recover"]:
        require(INSTALL.get("RECOVERY_API") == 1, "incompatible")
        require(len(sys.argv) in (2, 3) and (len(sys.argv) == 2 or valid_name(sys.argv[2])), "invalid")
        try:
            with installation(recovery=True) as base, INSTALL["session_lock"]():
                Journal(base).recover(sys.argv[2] if len(sys.argv) == 3 else None)
        except BlockingIOError:
            raise Failure("busy") from None
        except (OSError, SystemExit):
            raise Failure("incompatible") from None
        return
    if sys.argv[1:2] == ["direct"]:
        cli = argparse.ArgumentParser(description="Use a locally supplied signed package once.")
        cli.add_argument("directory", help="absolute directory with release.json, release.sig and package")
        cli.add_argument("tag", help="signed tag expected for this installation")
        args = cli.parse_args(sys.argv[2:])
        require(os.environ.get("WDECK_TRIAL") != "1", "unmanaged")
        require(args.directory.startswith("/") and valid_location(args.directory) and valid_name(args.tag),
                "source")
        installed = HERE.is_relative_to(Path.home().resolve() / ".local/share/wdeck/releases")
        try:
            with installation(recovery=not installed) as base, INSTALL["session_lock"]():
                reclaim(base)
                journal = Journal(base)
                journal.read_trusted()
                if not installed:
                    journal.running = journal.data["active"]["tag"]
                journal.load()
                require(journal.running == journal.data["active"]["tag"], "changed")
                with workspace(base) as root:
                    journal.action({"op": "install", "source": args.directory,
                                    "library": database_identity(base)}, root, local=args.tag)
        except BlockingIOError:
            raise Failure("busy") from None
        except (OSError, SystemExit):
            raise Failure("incompatible") from None
        return
    with installation() as base:
        reclaim(base)
        journal = Journal(base)
        if sys.argv[1:] and sys.argv[1] == "enroll":
            cli = argparse.ArgumentParser()
            cli.add_argument("--public", type=Path, required=True)
            cli.add_argument("--channel", required=True)
            cli.add_argument("--serial", type=int, required=True)
            cli.add_argument("--tree", required=True)
            cli.add_argument("--source", required=True)
            cli.add_argument("--replace", action="store_true", help=argparse.SUPPRESS)
            args = cli.parse_args(sys.argv[2:])
            require(not args.replace, "enrolled")
            journal.bootstrap(args)
            return
        require(len(sys.argv) == 1)
        request = read_command()
        require(request.get("op") in ("activate", "inspect", "check", "install", "rollback", "continue", "discard"))
        journal.load()
        if request["op"] == "activate":
            journal.activate(request.get("library"), request.get("require_selected") is True)
            return
        if request["op"] == "discard":
            with workspace(base) as root:
                journal.discard_materials(request, root)
            return
        if request["op"] == "inspect":
            journal.report()
            return
        with workspace(base) as root:
            journal.action(request, root)


if __name__ == "__main__":
    try:
        run()
    except RateLimit as failure:
        emit(event="error", code=str(failure), retry_after=failure.seconds)
        sys.exit(1)
    except Failure as failure:
        emit(event="error", code=str(failure))
        sys.exit(1)
    except (Exception, SystemExit):
        emit(event="error", code="invalid")
        sys.exit(1)
