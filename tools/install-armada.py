#!/usr/bin/python3
"""Install a verified local bundle without starting it, or select an earlier release."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import uuid
import sqlite3
import json
import lzma
from contextlib import closing, contextmanager, nullcontext

FILES = {
    "bin/wdeck-" + n for n in
    "session home switcher shell import files metadata-worker workflow-metadata performance-recover rar-worker".split()
}
FILES |= {"platform/armada/" + f for f in "arm entry supervise controller.sh controller.py notifications.py devices.json".split()}
FILES |= {"bin/libunrar.so", "licenses/UnRAR.txt", "SHA256SUMS"}
OPTIONAL = {"platform/armada/startup", "platform/armada/handheld.py", "platform/armada/library-version", "licenses/Tabler.txt", "platform/armada/buttons.py", "platform/armada/enter", "bin/wdeck-game-host"}
OPTIONAL |= {"licenses/Dictionaries.txt", "licenses/WanaKana.txt"}
OPTIONAL |= {"platform/armada/" + f for f in ("wdeck-update.py", "install-armada.py", "build-target")}
OPTIONAL |= {"bin/wdeck-rar-recovery", "licenses/UnRAR-rs.txt"}
OPTIONAL |= {"bin/wdeck-network-transfer", "licenses/curl.txt", "licenses/OpenSSL.txt", "licenses/zlib.txt"}
ARM_OLED = {"platform/armada/armada-oled"}
ARM_HANDOFF = {"platform/armada/" + name for name in ("core-handoff.py", "core-supervisor.py")}
ARM_MANAGER = {"platform/armada/manager-session.py"}
TARGETS = {"aarch64": "armada-aarch64", "x86_64": "gamescope-x86_64"}
ELF_MACHINES = {"aarch64": 183, "x86_64": 62}
ARM_ONLY = ARM_OLED | {"platform/armada/" + name for name in ("arm", "entry", "enter", "startup", "buttons.py")}
X86_ONLY = {"platform/armada/" + name for name in ("ally.py", "ally.json", "compositor.py", "linux-entry.py", "wdeck-login", "wdeck.desktop")}
LEGACY_ALLOWED = FILES | OPTIONAL | X86_ONLY | ARM_OLED | ARM_HANDOFF | ARM_MANAGER
LAYOUT = "release-layout.json"
UPDATER_VERSION = 2
MAX_FILES = 128
MAX_FILE = 64 * 1024**2
MAX_TOTAL = 256 * 1024**2
MAX_LAYOUT = 64 * 1024
XZ_MEMORY = 64 * 1024**2
SYSTEM_COMPONENTS = {
    "power": {"system/power/" + name for name in (
        "lease", "profiles.py", "cpu.py", "handheld.py", "fan-service", "fan_policy.py",
        "fan_hardware.py", "fan_adapter.py", "50-wdeck-fan.conf")},
    "armada-update": {"system/armada-update/" + name for name in (
        "update-helper", "service", "policy.rules")},
}
SYSTEM_FILES = set().union(*SYSTEM_COMPONENTS.values())
ARM_DESKTOP = {"platform/armada/desktop-shortcut.py"}
ALLOWED = LEGACY_ALLOWED | SYSTEM_FILES | ARM_DESKTOP | {LAYOUT}
DIRS = {"bin", "licenses", "platform", "platform/armada"}
TREE_DIRS = DIRS | {"system", "system/power", "system/armada-update"}
SHELL_COMMANDS = {"arm", "entry", "enter", "supervise", "startup", "wdeck-login"}
EXECUTABLES = ARM_OLED | {name for name in ALLOWED if name.startswith("bin/") or Path(name).name in SHELL_COMMANDS}
EXECUTABLES |= {"system/power/lease", "system/power/fan-service", "system/armada-update/update-helper"}
LIBRARY_VERSION = 8
RECOVERY_API = 1  # core.lock identity checks and the final before_switch guard

def check(condition, reason):
    if not condition:
        raise SystemExit(reason)

def required_files(target):
    check(target in TARGETS.values(), "unsupported build target")
    return (FILES | OPTIONAL | ARM_OLED) if target == TARGETS["aarch64"] else LEGACY_ALLOWED - ARM_ONLY - ARM_HANDOFF - ARM_MANAGER

def compatible(installed, marker, machine):
    check(machine in TARGETS, "unsupported machine")
    if LAYOUT in installed:
        check(marker is not None, "missing platform marker")
        system = installed & SYSTEM_FILES
        for files in SYSTEM_COMPONENTS.values():
            check(not system & files or files <= system, "incomplete system component")
        check(not system or machine == "aarch64", "incompatible system materials")
        check(not installed & ARM_DESKTOP or machine == "aarch64", "incompatible desktop entry")
        installed = installed - SYSTEM_FILES - ARM_DESKTOP - {LAYOUT}
    if marker is None:
        check(machine == "aarch64" and FILES <= installed <= FILES | OPTIONAL,
              "missing platform marker or incompatible legacy release")
    else:
        target = TARGETS[machine]
        check(marker == (target + "\n").encode(), "unexpected build target")
        expected = required_files(target)
        if machine == "aarch64" and installed & ARM_HANDOFF:
            expected |= ARM_HANDOFF
        if machine == "aarch64" and installed & ARM_MANAGER:
            expected |= ARM_MANAGER | ARM_HANDOFF
        check(installed == expected or machine == "aarch64" and installed == expected - ARM_OLED,
              "incomplete or mixed platform release")

def check_elf(header, machine):
    check(header[:6] == b"\x7fELF\x02\x01" and
          int.from_bytes(header[18:20], "little") == ELF_MACHINES[machine],
          "invalid release architecture")

def private(path):
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    s = path.lstat()
    check(stat.S_ISDIR(s.st_mode) and s.st_uid == os.getuid() and s.st_mode & 0o077 == 0,
          "invalid or non-private wDeck directory")

def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("ascii")

def unique_json(raw):
    def pairs(items):
        result = dict(items)
        check(len(result) == len(items), "duplicate release metadata key")
        return result
    try:
        value = json.loads(raw.decode("ascii"), object_pairs_hook=pairs)
        check(canonical(value) == raw, "noncanonical release metadata")
        return value
    except (ValueError, UnicodeError, RecursionError):
        raise SystemExit("invalid release metadata") from None

def file_mode(name):
    return 0o755 if name in EXECUTABLES else 0o644

def component_digest(records):
    return hashlib.sha256(canonical(records)).hexdigest()

def parent_directories(names):
    return {parent.as_posix() for name in names for parent in Path(name).parents if parent != Path(".")}

def validate_layout(raw, records, target, schema):
    """Validate signed data only; no install paths, commands or activation here."""
    check(0 < len(raw) <= MAX_LAYOUT, "invalid release metadata size")
    doc = unique_json(raw)
    check(type(doc) is dict and set(doc) == {
        "kind", "target", "schema", "min_updater", "protocol", "directories", "files", "components"},
        "invalid release metadata fields")
    check(doc["kind"] == "wdeck-tree-2" and doc["target"] == target
          and type(doc["schema"]) is int and doc["schema"] == schema
          and type(doc["min_updater"]) is int and doc["min_updater"] == UPDATER_VERSION
          and doc["protocol"] == {"min": 1, "max": 1}
          and all(type(v) is int for v in doc["protocol"].values()), "incompatible release metadata")
    expected = [records[name] for name in sorted(records) if name not in (LAYOUT, "SHA256SUMS")]
    check(type(doc["files"]) is list and all(
        type(item) is dict and set(item) == {"path", "size", "mode", "sha256"}
        and type(item["size"]) is int and type(item["mode"]) is int for item in doc["files"]),
        "invalid release file records")
    check(doc["files"] == expected, "release metadata does not match tree")
    check(doc["directories"] == sorted(parent_directories(records)), "release directory metadata mismatch")
    components = doc["components"]
    check(type(components) is list and len(components) <= len(SYSTEM_COMPONENTS), "invalid components")
    seen = set()
    for component in components:
        check(type(component) is dict and set(component) == {
            "id", "version", "digest", "protocol", "min_updater", "activation", "optional", "files"},
            "invalid component fields")
        identity = component["id"]
        check(type(identity) is str and identity in SYSTEM_COMPONENTS and identity not in seen,
              "unknown or duplicate component")
        seen.add(identity)
        files = sorted(SYSTEM_COMPONENTS[identity])
        check(component["files"] == files and all(name in records for name in files), "incomplete component")
        digest = component_digest([records[name] for name in files])
        check(component["digest"] == digest and component["version"] == digest
              and component["protocol"] == {"min": 1, "max": 1}
              and all(type(v) is int for v in component["protocol"].values())
              and type(component["min_updater"]) is int and component["min_updater"] == UPDATER_VERSION
              and component["activation"] == "relogin" and component["optional"] is True,
              "incompatible component metadata")
    check(seen == {identity for identity, files in SYSTEM_COMPONENTS.items() if files & records.keys()},
          "missing component metadata")
    check(not components or target == TARGETS["aarch64"], "incompatible components")
    return doc

def release_layout(root):
    """Read metadata from a tree already accepted by verify(); None means v1."""
    path = root / LAYOUT
    if not os.path.lexists(path):
        return None
    check(path.is_file() and not path.is_symlink() and path.stat().st_size <= MAX_LAYOUT,
          "invalid release metadata")
    return unique_json(path.read_bytes())

def write_layout(root, target):
    """Build-time fixed metadata. The SHA256SUMS tree signs this file too."""
    records = {}
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        name = path.relative_to(root).as_posix()
        check(name in ALLOWED and name not in (LAYOUT, "SHA256SUMS"), "unexpected build file")
        records[name] = {"path": name, "size": path.stat().st_size, "mode": file_mode(name),
                         "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
    components = []
    for identity, files in sorted(SYSTEM_COMPONENTS.items()):
        if files & records.keys():
            check(files <= records.keys(), "incomplete build component")
            checksum = component_digest([records[name] for name in sorted(files)])
            components.append({"id": identity, "version": checksum, "digest": checksum,
                               "protocol": {"min": 1, "max": 1}, "min_updater": UPDATER_VERSION,
                               "activation": "relogin", "optional": True, "files": sorted(files)})
    doc = {"kind": "wdeck-tree-2", "target": target, "schema": LIBRARY_VERSION,
           "min_updater": UPDATER_VERSION, "protocol": {"min": 1, "max": 1},
           "directories": sorted(parent_directories(records)),
           "files": [records[name] for name in sorted(records)], "components": components}
    raw = canonical(doc)
    validate_layout(raw, records, target, LIBRARY_VERSION)
    (root / LAYOUT).write_bytes(raw)
    (root / LAYOUT).chmod(0o644)

def inspect_archive(stream, root=None):
    """One bounded pass shared by publisher and installer; never follows links."""
    records, values, headers, directories = {}, {}, {}, set()
    total = 0
    markers = {"SHA256SUMS", LAYOUT, "platform/armada/build-target", "platform/armada/library-version"}
    class Reader:
        def __init__(self):
            self.decoder = lzma.LZMADecompressor(format=lzma.FORMAT_XZ, memlimit=XZ_MEMORY)
            self.total = 0
            self.packed = 0

        def read(self, size):
            check(0 < size <= 1024**2, "unbounded archive read")
            output = bytearray()
            try:
                while len(output) < size and not self.decoder.eof:
                    data = stream.read(64 * 1024) if self.decoder.needs_input else b""
                    self.packed += len(data)
                    check(self.packed <= MAX_TOTAL, "compressed archive exceeds limit")
                    check(data or not self.decoder.needs_input, "truncated compressed archive")
                    chunk = self.decoder.decompress(data, max_length=size - len(output))
                    self.total += len(chunk)
                    check(self.total <= MAX_TOTAL + 2 * 1024**2, "archive exceeds decompression limit")
                    output.extend(chunk)
            except lzma.LZMAError:
                raise SystemExit("invalid compressed archive or decoder memory limit") from None
            return bytes(output)

    class Member(tarfile.TarInfo):
        def _proc_member(self, archive):
            # Bound extension headers before tarfile reads their payloads.
            # Retained Python-built v1 fixtures use local PAX timestamps.
            count = getattr(archive, "release_headers", 0) + 1
            archive.release_headers = count
            check(count <= 4 * MAX_FILES, "too many archive headers")
            check(self.type in (tarfile.REGTYPE, tarfile.AREGTYPE, tarfile.DIRTYPE, tarfile.XHDTYPE),
                  "unsupported archive member type")
            if self.type == tarfile.XHDTYPE:
                check(0 < self.size <= 4096, "oversized archive extension")
            return super()._proc_member(archive)

    reader = Reader()
    with tarfile.open(fileobj=reader, mode="r|", tarinfo=Member) as bundle:
        for entry in bundle:
            name = entry.name
            check(len(records) + len(directories) < MAX_FILES + len(TREE_DIRS), "too many release entries")
            check(entry.mode & ~0o777 == 0 and entry.mode & 0o022 == 0, "unsafe archive mode")
            if entry.isdir():
                check(name in TREE_DIRS and name not in directories and entry.size == 0,
                      "unexpected or duplicate directory")
                check(entry.mode in (0o700, 0o755), "unsafe directory mode")
                directories.add(name)
                continue
            total += entry.size
            check(entry.isreg() and not entry.issparse() and name in ALLOWED and name not in records
                  and len(records) < MAX_FILES and 0 < entry.size <= MAX_FILE and total <= MAX_TOTAL,
                  "unexpected release contents")
            if name in markers:
                check(entry.size <= (MAX_LAYOUT if name == LAYOUT else 16384), "invalid package marker")
            checksum = hashlib.sha256()
            content, header, count = bytearray(), b"", 0
            destination = None
            if root is not None:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                destination = path.open("xb")
            try:
                with bundle.extractfile(entry) as data:
                    while chunk := data.read(512 * 1024):
                        count += len(chunk)
                        check(count <= entry.size, "partial file")
                        checksum.update(chunk)
                        if len(header) < 20:
                            header = (header + chunk)[:20]
                        if name in markers:
                            content.extend(chunk)
                        if destination:
                            destination.write(chunk)
                check(count == entry.size, "partial file")
            finally:
                if destination:
                    destination.close()
            if root is not None:
                path.chmod(file_mode(name) & 0o700)
            records[name] = {"path": name, "size": count, "mode": entry.mode,
                             "sha256": checksum.hexdigest()}
            if name in markers:
                values[name] = bytes(content)
            if name.startswith("bin/"):
                headers[name] = header
    while tail := reader.read(512 * 1024):
        check(not tail.strip(b"\0"), "unexpected archive tail")
    check(not reader.decoder.unused_data and not stream.read(1), "extra compressed archive data")
    check("SHA256SUMS" in values, "missing package hashes")
    check(sorted(values["SHA256SUMS"].splitlines()) == sorted(
        f"{item['sha256']}  {name}".encode() for name, item in records.items() if name != "SHA256SUMS"),
        "package hashes do not match release tree")
    marker = values.get("platform/armada/build-target")
    if marker is None:
        machine = "aarch64"
    else:
        check(marker in {(target + "\n").encode() for target in TARGETS.values()}, "unsupported release")
        machine = next(arch for arch, target in TARGETS.items() if marker == (target + "\n").encode())
    compatible(records.keys(), marker, machine)
    check(directories <= parent_directories(records), "unexpected empty directory")
    metadata = None
    if LAYOUT in records:
        check(all(item["mode"] == file_mode(name) for name, item in records.items()), "invalid package permissions")
        check(values.get("platform/armada/library-version") == f"{LIBRARY_VERSION}\n".encode(), "incompatible library")
        metadata = validate_layout(values[LAYOUT], records, TARGETS[machine], LIBRARY_VERSION)
    else:
        check(not records.keys() & SYSTEM_FILES, "unsigned component metadata")
    for header in headers.values():
        check_elf(header, machine)
    return values, records, metadata

def extract(stream, root):
    inspect_archive(stream, root)

def verify(root, *, expected_tree=None, machine=None, recovery_only=False):
    # Validate the filesystem layout before reading anything through it.
    # Rollback operates on an existing directory which may have been edited.
    installed, records, directories = set(), {}, set()
    total = 0
    for path in root.rglob("*"):
        name = str(path.relative_to(root))
        info = path.lstat()
        check(info.st_uid == os.getuid() and info.st_mode & 0o022 == 0, "unsafe release ownership or mode")
        if name in TREE_DIRS:
            check(stat.S_ISDIR(info.st_mode), "unexpected directory")
            directories.add(name)
            continue
        check(name in ALLOWED and stat.S_ISREG(info.st_mode) and
              info.st_nlink == 1 and 0 < info.st_size <= MAX_FILE, "unexpected release path")
        total += info.st_size
        check(len(installed) < MAX_FILES and total <= MAX_TOTAL, "release exceeds limits")
        if name in EXECUTABLES:
            check(info.st_mode & stat.S_IXUSR and os.access(path, os.X_OK), "unexecutable file " + name)
        installed.add(name)
        records[name] = {"path": name, "size": info.st_size, "mode": file_mode(name)}
    check(FILES - ARM_ONLY <= installed and (root/"SHA256SUMS").stat().st_size <= 16384, "incomplete release")
    host = os.uname().machine
    check(machine is None or machine == host, "unexpected machine")
    marker = "platform/armada/build-target"
    if marker in installed:
        check((root / marker).stat().st_size <= 64, "invalid build marker")
    compatible(installed, (root / marker).read_bytes() if marker in installed else None, host)
    if expected_tree is not None:
        check(hashlib.sha256((root/"SHA256SUMS").read_bytes()).hexdigest() == expected_tree,
              "release is not the approved tree")
    seen = {"SHA256SUMS"}
    for line in (root / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        digest, name = line.split("  ", 1)
        check(name in installed - seen, "bad manifest")
        seen.add(name)
        path = root / name
        check(path.is_file() and path.resolve() == path, "unexpected path")
        with path.open("rb") as f:
            actual = hashlib.file_digest(f, "sha256").hexdigest()
            check(actual == digest, "release hash mismatch")
            records[name]["sha256"] = actual
    check(seen == installed, "unexpected files")
    if LAYOUT in installed:
        check((root / LAYOUT).stat().st_size <= MAX_LAYOUT, "invalid release metadata size")
        check(all(stat.S_IMODE((root / name).stat().st_mode) == 0o700 for name in directories),
              "release directory permissions changed")
        for name in installed:
            check(stat.S_IMODE((root / name).stat().st_mode) == file_mode(name) & 0o700,
                  "release permissions changed")
        validate_layout((root / LAYOUT).read_bytes(), records, TARGETS[host], LIBRARY_VERSION)
        check(directories == parent_directories(installed), "unexpected release directories")
    else:
        check(not installed & SYSTEM_FILES and not directories - DIRS, "unexpected legacy contents")
    for f in (root/"bin").iterdir():
        with f.open("rb") as binary:
            check_elf(binary.read(20), host)
    # Controller recovery needs the verified scripts even if a distribution
    # upgrade has removed a library needed by the graphical programs.
    if recovery_only:
        return
    for f in (root/"bin").iterdir():
        result = subprocess.run(["/usr/bin/ldd", f], env={"LC_ALL": "C", "PATH": "/usr/bin:/bin"},
                                capture_output=True, timeout=8)
        check(result.returncode == 0 and b"not found" not in result.stdout + result.stderr,
              "missing dynamic library for " + f.name)
    verify_scripts(root, installed)

def verify_scripts(root, installed):
    for name in SHELL_COMMANDS | {"controller.sh"}:
        if "platform/armada/" + name in installed:
            subprocess.run(["/usr/bin/bash", "-n", root/"platform/armada"/name], check=True, timeout=8)
    for name in (ARM_OLED | ARM_HANDOFF | ARM_MANAGER | ARM_DESKTOP) & installed:
        compile((root / name).read_bytes(), name, "exec", dont_inherit=True)
    for name in SYSTEM_FILES & installed:
        if name.endswith(".py") or Path(name).name in ("lease", "fan-service", "update-helper"):
            compile((root / name).read_bytes(), name, "exec", dont_inherit=True)

def verify_startup(root):
    private(root)
    verify(root, recovery_only=True)
    base = root.parent.parent
    if any(os.path.lexists(base / name) for name in ("update-state.json", "update-trust.json")):
        # Reuse the journal reader without repairing or activating anything.
        # The installed scripts have passed the tree check before importing.
        api = runpy.run_path(str(Path(__file__).resolve().with_name("wdeck-update.py")))
        journal = api["Journal"](base)
        if os.path.lexists(journal.config):
            journal.read_trusted()
            state = journal.data
        else:
            # Enrollment writes its initial state before the trust file. Let
            # that exact interrupted first registration start and be resumed.
            state = journal.state()
            check(state["current"] == state["active"] and state["high"] == state["current"]["serial"]
                  and journal.selection_link()[0] == root.name
                  and all(state[name] is None for name in ("seen", "previous", "pending", "prepared")),
                  "incomplete update registration")
        items = [state[name] for name in ("current", "active", "pending")]
        expected = [item for item in items if item and item["tag"] == root.name]
        tree = hashlib.sha256((root / "SHA256SUMS").read_bytes()).hexdigest()
        check(expected and all(item["tree"] == tree for item in expected), "release is not the registered tree")

def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def owned_file(path):
    info = path.lstat()
    check(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid() and
          info.st_nlink == 1 and info.st_mode & 0o077 == 0, "unsafe database file")


def version(db):
    return db.execute("PRAGMA user_version").fetchone()[0]


def check_idle(db, expected):
    check(version(db) == expected and db.execute("PRAGMA integrity_check").fetchall() == [("ok",)],
          "wrong or damaged library version")
    tables = {name for name, in db.execute("SELECT name FROM sqlite_schema WHERE type='table'")}
    check({"library", "preferences"} <= tables, "not a wDeck library")
    if expected >= 2:
        check({"storage_operation_intents","library_upgrades"} <= tables, "missing upgrade information")
    if expected >= 5:
        check({"detached_games", "library_uninstalls", "reattached_jobs", "fresh_managed_imports"} <= tables,
              "missing storage management tables")
    if expected >= 6:
        check({"file_actions", "library_transfers", "current_directory_proofs"} <= tables,
              "missing filesystem operation tables")
        for table in ("file_actions", "library_transfers", "media_batches"):
            if table not in tables:
                continue
            check(db.execute(f"SELECT 1 FROM {table} WHERE settled=0 LIMIT 1").fetchone() is None,
                  "an unfinished file action or library transfer needs review")
    for table in ("workflow_tasks", "storage_operation_intents", "library_uninstalls"):
        if table in tables:
            check(db.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone() is None,
                  "pending tasks or file operations need review")
    if "storage_jobs" in tables:
        for state, in db.execute("SELECT state FROM storage_jobs"):
            check(json.loads(state) in ("published", "cancelled"), "unfinished storage task")


def independent(path, expected):
    owned_file(path)
    for suffix in ("-wal", "-shm", "-journal"):
        check(not os.path.lexists(str(path) + suffix), "unexpected sidecar for a standalone copy")
    db = sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True, timeout=0.3)
    try:
        db.execute("PRAGMA trusted_schema=OFF")
        check_idle(db, expected)
        return db
    except BaseException:
        db.close()
        raise


@contextmanager
def session_lock():
    runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
    check(runtime.is_absolute() and runtime.resolve() == runtime and runtime.is_dir(),
          "the private session runtime directory is required")
    private(runtime)
    state = runtime / "wdeck"
    private(state)
    path = state / "core.lock"
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    with os.fdopen(fd, "r+b") as lock:
        info = os.fstat(fd)
        check(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.getuid(),
              "invalid session lock")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        check(os.path.samestat(info, path.lstat()), "session lock was replaced")
        yield


def restore_previous(library, pending, selected, undo, source, target):
    with closing(sqlite3.connect(library.as_uri()+"?mode=rw", uri=True, timeout=0.3)) as current:
        current.execute("PRAGMA trusted_schema=OFF")
        current.execute("PRAGMA synchronous=FULL")
        # SQLite owns WAL and SHM throughout both backup operations and
        # release selection. Never move a live database or its sidecars.
        check(current.execute("PRAGMA locking_mode=EXCLUSIVE").fetchone()==("exclusive",),
              "exclusive SQLite lock unavailable")
        current.execute("BEGIN EXCLUSIVE")
        current.execute("COMMIT")
        check_idle(current, source)
        saves = library.parent / "saves"
        if os.path.lexists(saves):
            private(saves)
            for room in saves.iterdir():
                check(not room.is_symlink() and not os.path.lexists(room/"restore-active"),
                      "an interrupted save restore needs review")
        row = current.execute("SELECT backup,sha256 FROM library_upgrades WHERE previous=?", (target,)).fetchone()
        check(row and re.fullmatch(rf"library-v{target}-[0-9a-f-]{{36}}\.sqlite", row[0]),
              "matching pre-upgrade database unavailable")
        previous = library.parent/row[0]
        with closing(independent(previous, target)) as old:
            with previous.open("rb") as f:
                check(hashlib.file_digest(f, "sha256").hexdigest()==row[1],
                      "pre-upgrade database checksum mismatch")
            # A previous copy might point at a reused installation path.
            def installs(db):
                for key, record in db.execute("SELECT id, record FROM library WHERE steam IS NULL"):
                    obj = json.loads(record)["install"]
                    root, entry = obj["root"], obj["entry"]
                    # v4 stores local entries relative to the same installation.
                    if not os.path.isabs(entry):
                        check(all(p not in ("", ".", "..") for p in entry.split("/")),
                              "invalid relative installation entry")
                        entry = os.path.join(root,entry)
                    yield key, (root,entry,obj.get("origin"),obj.get("position_version",0))
            bindings = dict(installs(old))
            check(bindings == dict(installs(current)),
                  "local installation paths or identities changed since migration")
            if source >= 6 and bindings:
                bindings_to_check = []
                for root, entry, origin, _ in bindings.values():
                    check(origin is not None, "an older installation lacks a directory identity")
                    relative = Path(entry).relative_to(root)
                    check(relative.parts and all(part not in ("", ".", "..") for part in relative.parts),
                          "invalid rollback installation path")
                    bindings_to_check.append({"root": root, "entry": str(relative), "origin": origin})
                release = selected.resolve(strict=True)
                check(release.parent == selected.parent / "releases", "unexpected current release location")
                verify(release)
                helper = release / "bin/wdeck-session"
                verified = subprocess.run([helper, "--verify-rollback-installations"],
                    input=json.dumps(bindings_to_check), text=True, timeout=20,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                check(verified.returncode == 0, "a rollback installation does not match its recorded disk location")
            retained = library.parent/f"library-v{source}-{uuid.uuid4()}.sqlite"
            with retained.open("xb") as keep:
                with closing(sqlite3.connect(retained)) as copy:
                    current.backup(copy)
                    check(copy.execute("PRAGMA journal_mode=DELETE").fetchone()==("delete",),
                          "backup is not standalone")
                os.fsync(keep.fileno())
            with closing(independent(retained, source)):
                pass
            sync_dir(library.parent)
            # An older executable refuses a newer schema after an interrupted restore.
            pending.replace(selected)
            try:
                sync_dir(selected.parent)
                old.backup(current)
                check_idle(current, target)
                sync_dir(library.parent)
            except BaseException:
                if version(current) == source:
                    undo.replace(selected)
                    sync_dir(selected.parent)
                raise
            print("Preserved the newer database as", retained.name)


def select_release(release, base, restore, *, before_switch=None):
    marker = release/"platform/armada/library-version"
    supported = 1
    if marker.exists():
        value = marker.read_bytes()
        check(value in {f"{schema}\n".encode() for schema in range(1, LIBRARY_VERSION + 1)},
              "unsupported database version marker")
        supported = int(value)
    data = os.environ.get("XDG_DATA_HOME","")
    library = ((Path(data)/"wdeck") if os.path.isabs(data) else base) / "library.sqlite"
    current = base / "current"
    pending = base / (".current-" + uuid.uuid4().hex)
    undo = base / (".current-" + uuid.uuid4().hex)
    pending.symlink_to(release.relative_to(base))
    try:
        # Only the latest reader may be staged while another version is migrating.
        with session_lock() if supported < LIBRARY_VERSION else nullcontext():
            markers = library.parent / "filesystem-operations"
            if supported < 6 and os.path.lexists(markers):
                private(markers)
                check(not any(markers.iterdir()), "an unfinished filesystem operation needs review before rollback")
            if os.path.lexists(library):
                check(library.parent.resolve()==library.parent, "unexpected data directory")
                private(library.parent)
                owned_file(library)
                with closing(sqlite3.connect(library.as_uri()+"?mode=ro", uri=True, timeout=0.3)) as db:
                    found = version(db)
                if restore:
                    check(1 <= supported < found <= LIBRARY_VERSION,
                          "restore requires a matching earlier database snapshot")
                    undo.symlink_to(current.readlink())
                    restore_previous(library, pending, current, undo, found, supported)
                    return
                check(0 <= found <= supported, "release cannot open this database, see the rollback guide")
            else:
                check(not restore,"no database to restore")
            if before_switch is not None:
                before_switch()
            pending.replace(current)
            sync_dir(base)
    finally:
        pending.unlink(missing_ok=True)
        undo.unlink(missing_ok=True)


def register_firefox(release):
    # Later selections may still have another active core. Only that core
    # may replace a registration, after its activation has been confirmed.
    if not os.getuid() or os.getuid() != os.geteuid() or os.getenv("WDECK_TRIAL") == "1":
        return
    try:
        subprocess.run([release / "bin/wdeck-session", "--firefox-native-host", "install"],
                       timeout=10, check=True)
    except (OSError, subprocess.SubprocessError):
        print("Could not register the Firefox host. Check Downloads after startup.", file=sys.stderr)


def enable_first_boot(release):
    # Only the normal installer selects a first release. Updates, repairs and
    # rollback must preserve the existing user unit, including its absence.
    startup = release / "platform/armada/startup"
    if os.geteuid() == 0 or not startup.is_file():
        return
    try:
        subprocess.run(["/usr/bin/bash", startup, "wdeck"], timeout=48, check=True)
    except (OSError, subprocess.SubprocessError):
        print("Could not enable automatic startup. Check Power settings in wDeck.", file=sys.stderr)

def main():
    os.umask(0o077)
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("tag")
    cli.add_argument("--archive", type=Path)
    cli.add_argument("--sha256")
    cli.add_argument("--restore-previous", "--restore-v1", dest="restore_v1", action="store_true",
                     help="restore the verified pre-migration copy and preserve the current database separately")
    opt = cli.parse_args()
    check(not (opt.archive and opt.restore_v1), "rollback requires a previously verified local release")
    check(bool(opt.archive) == bool(opt.sha256), "provide both archive and SHA256, or neither for rollback")
    check(re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9_.-]{0,79}", opt.tag), "invalid tag")
    base = Path.home().resolve()/".local/share/wdeck"
    releases = base / "releases"
    private(base)
    private(releases)
    check(base.resolve() == base and releases.resolve() == releases, "unexpected install path")
    final = releases / opt.tag
    current = base / "current"
    with os.fdopen(os.open(base/"install.lock", os.O_CREAT|os.O_RDWR|os.O_NOFOLLOW, 0o600), "r+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if any(os.path.lexists(base / name) for name in ("update-state.json", "update-trust.json")):
            raise SystemExit("Use the signed update tool to install or withdraw a registered release")
        check(current.is_symlink() or not current.exists(), "current is not a symlink")
        first_install = bool(opt.archive) and not current.is_symlink() and not any(releases.iterdir())
        if opt.archive:
            check(not final.exists() and not final.is_symlink(), "release already exists")
            with opt.archive.open("rb") as stream:
                info = os.fstat(stream.fileno())
                check(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= MAX_TOTAL, "invalid archive size or type")
                check(hashlib.file_digest(stream, "sha256").hexdigest() == opt.sha256.lower(), "archive SHA256 mismatch")
                stream.seek(0)
                with tempfile.TemporaryDirectory(dir=releases, prefix=".stage-") as temp:
                    fresh = Path(temp) / "release"
                    fresh.mkdir()
                    extract(stream, fresh)
                    verify(fresh)
                    fresh.rename(final)
                    sync_dir(releases)
        else:
            check(final.resolve() == final and final.is_dir(), "unknown version")
            private(final)
            verify(final)
        select_release(final, base, opt.restore_v1)
        if first_install:
            register_firefox(final)
            enable_first_boot(final)
        print("Selected", final.name, "for the next wDeck start")

if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--verify-tree":
        root = Path(sys.argv[2])
        check(root.is_absolute() and root.resolve(strict=True) == root, "invalid release root")
        verify_startup(root)
    else:
        main()
