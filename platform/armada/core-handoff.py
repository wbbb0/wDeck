"""Read-only checks and lock validation for the Armada core supervisor."""
from contextlib import contextmanager
import fcntl
import hashlib
import os
from pathlib import Path
import re
import runpy
import signal
import stat
import subprocess

# The outer entry, its device adapters and recovery tools stay in the first
# release's directory for the entire login, even after multiple core switches.
RESIDENT = frozenset("platform/armada/" + f for f in (
    "arm", "entry", "enter", "startup", "supervise", "controller.sh",
    "controller.py", "devices.json", "handheld.py", "buttons.py", "armada-oled",
    "core-handoff.py", "core-supervisor.py", "manager-session.py",
)) | {"bin/wdeck-performance-recover"}
SUPPORTED = "armada-aarch64"
CHECK_SECONDS = 16


class Refusal(Exception):
    pass


def require(condition, reason="changed"):
    if not condition:
        raise Refusal(reason)


def seat():
    active = os.environ.get("WDECK_SESSION_ID", "")
    require(re.fullmatch(r"[A-Za-z0-9_-]{1,64}", active), "seat")
    command = ["/usr/bin/loginctl"]
    try:
        def read(args):
            return subprocess.run(command + args, check=True, text=True, timeout=2,
                                  capture_output=True).stdout.strip()

        require(read(["show-seat", "seat0", "-p", "ActiveSession", "--value"]) == active, "seat")
        fields = read(["show-session", active, "-p", "User", "-p", "Seat", "-p",
                       "Active", "-p", "Remote", "-p", "Desktop", "-p", "LockedHint"])
        require(set(fields.splitlines()) == {
            f"User={os.getuid()}", "Seat=seat0", "Active=yes", "Remote=no",
            "Desktop=gamescope", "LockedHint=no",
        }, "seat")
    except (OSError, subprocess.SubprocessError):
        raise Refusal("seat") from None
    return active


@contextmanager
def deadline(seconds=CHECK_SECONDS):
    def expired(_signal, _frame):
        raise Refusal("timeout")

    previous = signal.signal(signal.SIGALRM, expired)
    signal.setitimer(signal.ITIMER_REAL, seconds)
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def regular_lock(fd, path):
    info = os.fstat(fd)
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1
            and info.st_uid == os.getuid() and info.st_mode & 0o077 == 0
            and os.path.samestat(info, path.lstat()), "lock")
    return info


def holds_core_lock(fd, path):
    regular_lock(fd, path)
    # This proc entry reports locks on this open file description, including
    # ones acquired by a different process before passing the descriptor.
    fdinfo = Path(f"/proc/self/fdinfo/{fd}").read_text()
    require(any(re.fullmatch(r"lock:\s+\d+: FLOCK\s+ADVISORY\s+WRITE\s+\d+\s+"
                             r"[0-9a-f]+:[0-9a-f]+:\d+ 0 EOF", line)
                for line in fdinfo.splitlines()), "lock")


@contextmanager
def install_lock(base):
    path = base / "install.lock"
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        regular_lock(fd, path)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Refusal("busy") from None
        regular_lock(fd, path)
        yield
    finally:
        os.close(fd)


def private_dir(path):
    info = path.lstat()
    require(path.resolve(strict=True) == path and info.st_uid == os.getuid()
            and stat.S_ISDIR(info.st_mode) and info.st_mode & 0o077 == 0, "unmanaged")


def formal_base(release):
    base = Path.home().resolve() / ".local/share/wdeck"
    require(release.parent == base / "releases" and release.resolve(strict=True) == release
            and os.environ.get("WDECK_RUN_DIR") and os.environ.get("WDECK_MANAGED") == "1"
            and os.environ.get("WDECK_TRIAL") != "1"
            and os.environ.get("WDECK_PLATFORM") != "gamescope-x86_64", "unmanaged")
    for path in (base, base / "releases", release):
        private_dir(path)
    return base


class Guard:
    def __init__(self, initial):
        self.base = formal_base(initial)
        self.origin = initial
        self.api = self.load(initial)
        self.outer = self.resident(initial)

    @staticmethod
    def load(release):
        # The startup entry already verifies its own release. For any later
        # version the supervisor checks the signed tree before loading its
        # updater, and never executes a candidate during preflight/recovery.
        return runpy.run_path(str(release / "platform/armada/wdeck-update.py"))

    def resident(self, directory):
        lines = self.api["read_regular"](directory / "SHA256SUMS", 16384).decode("ascii").splitlines()
        manifest = {name: digest for digest, name in (line.split("  ", 1) for line in lines)}
        hashes = {}
        for name in sorted(RESIDENT):
            # Verify retained files against the startup evidence as well as
            # matching the candidate's manifest. Never follow a replaced path.
            path = directory / name
            data = self.api["read_regular"](path, 64 * 1024 ** 2)
            require(path.resolve(strict=True) == path, "incompatible")
            hashes[name] = hashlib.sha256(data).hexdigest()
            require(hashes[name] == manifest.get(name), "incompatible")
        return hashes

    def journal(self, api):
        journal = api["Journal"](self.base)
        journal.read_trusted()
        return journal

    def library(self, api):
        info = api["library_path"](self.base).lstat()
        identity = [info.st_dev, info.st_ino]
        api["database_ready"](self.base, identity)
        return identity

    @staticmethod
    def components(api, journal, target):
        try:
            inventory = api["system_inventory"]() if "system_inventory" in api else None
            if hasattr(journal, "component_gate"):
                require(journal.component_gate(target, inventory=inventory) is None, "incompatible")
            return inventory
        except api["Failure"]:
            raise Refusal("incompatible") from None

    def preflight(self, release, expected=None):
        # The caller owns install.lock. This path deliberately has no
        # Journal.load(), including for an ordinary startup with a pending B.
        require(self.api["TARGET"] == SUPPORTED, "unmanaged")
        login = seat()
        journal = self.journal(self.api)
        link = list(journal.selection_link())
        source = journal.data["active"]
        target = journal.data["current"]
        require(release == self.base / "releases" / source["tag"] and source != target
                and link[0] == target["tag"] and journal.data["pending"] is None, "changed")
        chosen = self.base / "releases" / target["tag"]
        for path in (release, chosen, self.origin):
            private_dir(path)
        tree_a = self.api["validated"](release, source)
        using = self.api
        if release != self.origin:
            # The first login's tools vouch for the running tree before using
            # its own installed updater. Never import the selected candidate.
            using = self.load(release)
            require(using["TARGET"] == SUPPORTED and using["SCHEMA"] == self.api["SCHEMA"]
                    and using["evidence"](release) == tree_a, "incompatible")
            actual = self.journal(using)
            require(actual.data == journal.data and actual.trust == journal.trust
                    and list(actual.selection_link()) == link, "changed")
            journal = actual
        tree_b = using["validated"](chosen, target)
        components = self.components(using, journal, target)
        require(self.resident(self.origin) == self.outer and self.resident(chosen) == self.outer,
                "incompatible")
        library = self.library(using)
        require(list(journal.selection_link()) == link and journal.state() == journal.data
                and seat() == login, "changed")
        generation = [journal.data, journal.trust, login, library, link, tree_a, tree_b, self.outer, components]
        binding = hashlib.sha256(using["encode"](generation)).hexdigest()
        proof = dict(source=source, target=target, binding=binding, library=library)
        require(expected is None or expected == proof, "changed")
        # Retain the running version's API for recovery, including if the
        # selected candidate's tools are damaged at the actual switch.
        return proof, tree_a, tree_b, using, journal.data, journal.trust, link, login

    def before_boot(self, armed):
        journal = self.journal(armed.api)
        require(journal.data == armed.state and journal.trust == armed.trust
                and list(journal.selection_link()) == armed.link and seat() == armed.login, "changed")
        require(self.library(armed.api) == armed.proof["library"], "changed")
        for label, tree in (("source", armed.source_tree), ("target", armed.target_tree)):
            path = self.base / "releases" / armed.proof[label]["tag"]
            private_dir(path)
            require(armed.api["evidence"](path) == tree, "changed")
        require(self.resident(self.origin) == self.outer, "incompatible")
        components = self.components(armed.api, journal, armed.proof["target"])
        generation = [armed.state, armed.trust, armed.login, armed.proof["library"], armed.link,
                      armed.source_tree, armed.target_tree, self.outer, components]
        require(hashlib.sha256(armed.api["encode"](generation)).hexdigest() == armed.proof["binding"], "changed")

    def activation(self, armed, *, restoring=False):
        journal = self.journal(armed.api)
        require(seat() == armed.login, "seat")
        target = armed.proof["source" if restoring else "target"]
        if (journal.data["active"] != target or journal.data["current"] != target
                or journal.selected() != target["tag"] or journal.data["pending"] is not None
                or journal.trust != armed.trust or self.library(armed.api) != armed.proof["library"]):
            return False
        if not restoring:
            require(journal.data["previous"] == armed.proof["source"]
                    and list(journal.selection_link()) == armed.link, "changed")
        return True

    def recover(self, armed):
        journal = self.journal(armed.api)
        # A lost activation reply is not permission to undo a committed B.
        # Corruption, a replaced link, a new release or a changed library
        # requires the separate offline recovery procedure.
        require(journal.data == armed.state and journal.trust == armed.trust
                and list(journal.selection_link()) == armed.link
                and self.library(armed.api) == armed.proof["library"]
                and seat() == armed.login, "changed")
        source = self.base / "releases" / armed.proof["source"]["tag"]
        private_dir(source)
        require(armed.api["evidence"](source) == armed.source_tree
                and self.resident(self.origin) == self.outer, "changed")
        # recover() verifies A again but reads only B's selection link. Its
        # original transaction and high-water mark survive partial writes.
        journal.recover(source.name, expected_library=armed.proof["library"])
        require(self.activation(armed, restoring=True), "changed")
