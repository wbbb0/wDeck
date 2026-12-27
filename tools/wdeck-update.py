#!/usr/bin/python3
"""wDeck signed release relay. Run the installed copy with python3 -I -B."""
import argparse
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

HERE = Path(__file__).resolve().parent
INSTALL = runpy.run_path(str(HERE / "install-armada.py"))
SCHEMA = INSTALL["LIBRARY_VERSION"]
MACHINE = os.uname().machine
TARGETS = INSTALL["TARGETS"]
TARGET = TARGETS.get(MACHINE)
MAX_BYTES = 256 * 1024**2
MAX_MANIFEST = 16 * 1024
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
    parsed = urllib.parse.urlsplit(source)
    return (source.startswith("https://") and parsed.hostname and parsed.username is None
            and parsed.password is None and not parsed.query and not parsed.fragment
            and not source.endswith("/") and not any(c.isspace() for c in source)
            and parsed.port != 0 and parsed.netloc.isascii())


def emit(**message):
    print(encode(message).decode("ascii"), flush=True)


def fetch(source, file, destination, maximum, *, progress=False):
    try:
        transfer(source, file, destination, maximum, progress=progress)
    except (OSError, subprocess.TimeoutExpired):
        raise Failure("source") from None


def transfer(source, file, destination, maximum, *, progress=False):
    """Read only a fixed child of the trusted source. Curl never reads user configs."""
    require(valid_name(file) or TAG.fullmatch(file.removesuffix(".tar.xz")), "source")
    if source.startswith("/"):
        root = Path(source)
        require(root.resolve(strict=True) == root, "source")
        fd = os.open(root / file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(fd)
            require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= maximum, "size")
            copy_limited(stream, destination, maximum, progress)
            require(destination.stat().st_size == info.st_size, "changed")
        return
    # The sole configurable network options are wDeck's selected proxy and bypass rules.
    env = dict(SYS)
    for name in ("https_proxy", "HTTPS_PROXY", "no_proxy", "NO_PROXY"):
        if name in os.environ:
            env[name] = os.environ[name]
    command = ["/usr/bin/curl", "-q", "--proto", "=https", "--globoff", "--silent",
               "--fail", "--connect-timeout", "8", "--speed-time", "25", "--speed-limit", "256",
               "--max-time", "1200" if progress else "16", "--max-filesize", str(maximum),
               "--write-out", "%{stderr}%{response_code}", "--", source + "/" + file]
    with subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as curl:
        try:
            copy_limited(curl.stdout, destination, maximum, progress)
            require(curl.wait(timeout=3) == 0 and curl.stderr.read(4) == b"200", "source")
        finally:
            if curl.poll() is None:
                curl.kill()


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
    require(length, "source")


def validity(doc):
    now = int(time.time())
    require(valid_number(doc["issued"]) and valid_number(doc["expires"])
            and doc["issued"] <= now + 300 and now < doc["expires"]
            and 0 < doc["expires"] - doc["issued"] <= 90 * 86400, "expired")


def manifest(trust, scratch):
    payload = scratch / "release.json"
    sig = scratch / "release.sig"
    key = scratch / "pinned.der"
    fetch(trust["source"], payload.name, payload, MAX_MANIFEST)
    fetch(trust["source"], sig.name, sig, 64)
    require(sig.stat().st_size == 64, "signature")
    key.write_bytes(bytes.fromhex(trust["key"]))
    verified = subprocess.run(["/usr/bin/openssl", "pkeyutl", "-verify", "-rawin", "-pubin",
                               "-keyform", "DER", "-inkey", key, "-in", payload, "-sigfile", sig],
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=5, env=SYS)
    require(verified.returncode == 0, "signature")
    raw = read_regular(payload, MAX_MANIFEST)
    doc = decode(raw)
    require(set(doc) == MANIFEST and doc["kind"] == "wdeck-release-1" and valid_name(doc["tag"])
            and valid_number(doc["serial"]) and valid_number(doc["size"], MAX_BYTES)
            and HEX.fullmatch(doc["sha256"]) and HEX.fullmatch(doc["tree"]), "malformed")
    require(doc["channel"] == trust["channel"] and doc["target"] == TARGET
            and doc["schema"] == SCHEMA and type(doc["schema"]) is int, "incompatible")
    validity(doc)
    return doc, digest(raw)


def release(doc):
    return {name: doc[name] for name in RELEASE}


def validate_release(item):
    require(type(item) is dict and set(item) == RELEASE and valid_name(item["tag"])
            and valid_number(item["serial"]) and HEX.fullmatch(item["tree"]))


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
    for name in NEEDED | INSTALL["DIRS"] | {""}:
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


class Journal:
    def __init__(self, base):
        self.base = base
        self.file = base / "update-state.json"
        self.config = base / "update-trust.json"
        self.running = HERE.parent.parent.name
        self.releases = base / "releases"
        self.library = None

    def selected(self):
        tag = self.selection_link()[0]
        require((self.releases / tag).is_dir(), "changed")
        return tag

    def bootstrap(self, args):
        require(self.selected() == self.running and valid_number(args.serial)
                and valid_name(args.channel) and HEX.fullmatch(args.tree)
                and valid_location(args.source), "unmanaged")
        item = {"tag": self.running, "tree": args.tree, "serial": args.serial}
        verify(self.releases / self.running, item)
        trust = {"key": key_bytes(read_regular(args.public, 1024)), "source": args.source,
                 "target": TARGET, "channel": args.channel}
        high, seen = args.serial, None
        if os.path.lexists(self.file) or os.path.lexists(self.config):
            require(args.replace, "changed")
            old = self.state()
            high, seen = max(old["high"], args.serial), old["seen"]
            if args.serial > old["high"]:
                seen = None
            require(args.serial > old["high"] or item in (old["current"], old["previous"]), "older")
        save(self.file, {"version": 1, "trust": digest(encode(trust)), "high": high, "seen": seen,
                         "current": item, "active": item, "previous": None, "pending": None, "prepared": None})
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

        # A selection only becomes history once the selected copy actually
        # runs. Withdrawing an unbooted update preserves the real predecessor.
        if chosen == self.running and state["active"] != state["current"]:
            verify(self.releases / chosen, state["current"])
            state["previous"] = state["active"]
            state["active"] = state["current"]
            save(self.file, state)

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

    def recover(self, requested):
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

        library = library_path(self.base).lstat()
        self.library = [library.st_dev, library.st_ino]
        final = self.releases / item["tag"]
        tree = validated(final, item)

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
        for name in ("current", "active", "previous", "pending", "prepared"):
            record = self.data[name]
            require(compatible_record(record, item), "changed")
        if self.data["seen"] != stamp:
            self.data.update(high=doc["serial"], seen=stamp)
            save(self.file, self.data)

    def token(self, operation, target):
        return digest(encode([operation, self.running, self.data, target]))

    def report(self, candidate=None):
        current = self.data["current"]
        previous = self.fallback()
        changing = current["tag"] != self.running
        result = {"event": "status", "selected": current["tag"], "channel": self.trust["channel"]}
        if previous and previous["tag"] != current["tag"]:
            result.update(previous=previous["tag"], rollback=self.token("rollback", previous))
        if candidate and not changing and candidate["serial"] > current["serial"]:
            result.update(candidate=candidate["tag"], size=candidate["size"],
                          install=self.token("install", candidate))
        emit(**result)

    def prepare(self, doc, scratch):
        item = release(doc)
        final = self.releases / item["tag"]
        if os.path.lexists(final):
            # A previously withdrawn tree can only be reused with a fresh,
            # matching release manifest and verification of the complete tree.
            require(item in (self.data["previous"], self.data["pending"], self.data["prepared"]),
                    "conflict")
            verify(final, item)
            return final
        check_space(self.releases, doc["size"])
        archive = scratch / "bundle"
        fetch(self.trust["source"], item["tag"] + ".tar.xz", archive, doc["size"], progress=True)
        require(archive.stat().st_size == doc["size"], "size")
        fresh = scratch / "unpacked"
        fresh.mkdir(mode=0o700)
        emit(event="verifying")
        with archive.open("rb") as stream:
            require(hashlib.file_digest(stream, "sha256").hexdigest() == doc["sha256"], "checksum")
            stream.seek(0)
            INSTALL["extract"](stream, fresh)
        verify(fresh, item)
        sync_tree(fresh)
        self.data["prepared"] = item
        self.intent(item)
        require(not os.path.lexists(final), "conflict")
        fresh.rename(final)
        INSTALL["sync_dir"](self.releases)
        return final

    def intent(self, item):
        self.data["pending"] = item
        save(self.file, self.data)

    def consistent(self, doc):
        require(self.state() == self.data and self.selected() == self.data["current"]["tag"]
                and decode(read_regular(self.config, 8192, private=True)) == self.trust, "changed")
        if doc:
            validity(doc)
        database_ready(self.base, self.library)

    def action(self, request, scratch):
        op = request["op"]
        if op == "inspect":
            self.report()
            return
        doc = None
        current = self.data["current"]
        if op == "rollback":
            item = self.fallback()
            require(item and item["tag"] != current["tag"], "changed")
            token = self.token(op, item)
        else:
            require(current["tag"] == self.running, "changed")
            doc, stamp = manifest(self.trust, scratch)
            self.accept(doc, stamp)
            if op == "check":
                self.report(doc)
                return
            require(op == "install" and doc["serial"] > current["serial"], "changed")
            token = self.token(op, doc)
            item = release(doc)
        require(request.get("proof") == token, "changed")
        self.library = request.get("library")
        self.consistent(doc)
        active = self.releases / current["tag"]
        current_tree = validated(active, current)
        final = self.releases / item["tag"] if not doc else self.prepare(doc, scratch)
        target_tree = validated(final, item)
        if self.data["pending"] != item:
            self.intent(item)
        self.consistent(doc)
        approve(token)
        self.consistent(doc)
        try:
            require(final.resolve(strict=True) == final and active.resolve(strict=True) == active
                    and current_tree == evidence(active) and target_tree == evidence(final), "changed")
        except OSError:
            raise Failure("changed") from None
        INSTALL["select_release"](final, self.base, False)
        self.finish()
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
        directories = {"unpacked"} | {"unpacked/" + item for item in INSTALL["DIRS"]}
        regular = {"release.json", "release.sig", "pinned.der", "bundle"}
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
            cli.add_argument("--replace", action="store_true")
            journal.bootstrap(cli.parse_args(sys.argv[2:]))
            return
        require(len(sys.argv) == 1)
        request = read_command()
        require(request.get("op") in ("inspect", "check", "install", "rollback"))
        journal.load()
        if request["op"] == "inspect":
            journal.report()
            return
        with workspace(base) as root:
            journal.action(request, root)


if __name__ == "__main__":
    try:
        run()
    except Failure as failure:
        emit(event="error", code=str(failure))
        sys.exit(1)
    except (Exception, SystemExit):
        emit(event="error", code="invalid")
        sys.exit(1)
