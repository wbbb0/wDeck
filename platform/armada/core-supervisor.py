#!/usr/bin/python3
"""Supervise each core generation inside the same Armada display login."""
from array import array
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import runpy
import secrets
import select
import signal
import socket
import stat
import struct
import subprocess
import sys
import time

CHECKS = runpy.run_path(str(Path(__file__).with_name("core-handoff.py")))
Guard = CHECKS["Guard"]
Refusal = CHECKS["Refusal"]
require = CHECKS["require"]
deadline = CHECKS["deadline"]
install_lock = CHECKS["install_lock"]
holds_core_lock = CHECKS["holds_core_lock"]
seat = CHECKS["seat"]
MAX_PACKET = 128 * 1024
WIRE = 1
SWITCH = 93
STOP_SIGNALS = (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)
ARM_SECONDS = 25
ACTIVATE_SECONDS = 120
SEND_SECONDS = 0.5
SAFE_REASONS = {"busy", "changed", "incompatible", "lock", "seat", "timeout",
                "unconfigured", "unmanaged"}


def log(message):
    print("wDeck supervisor:", message, file=sys.stderr, flush=True)


def keys(packet, *names):
    require(type(packet) is dict and packet.keys() == set(names))


def send(sock, packet, fd=None):
    control = [] if fd is None else [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array("i", [fd]))]
    raw = json.dumps(packet, separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()
    require(0 < len(raw) <= MAX_PACKET)
    require(sock.sendmsg([raw], control, socket.MSG_NOSIGNAL) == len(raw))


def receive(sock):
    fds = array("i")
    size = socket.CMSG_SPACE(fds.itemsize)
    data, control, flags, _ = sock.recvmsg(MAX_PACKET, size, socket.MSG_CMSG_CLOEXEC)
    try:
        for level, kind, raw in control:
            require(level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS)
            fds.frombytes(raw[:len(raw) - len(raw) % fds.itemsize])
        require(not flags & (socket.MSG_TRUNC | socket.MSG_CTRUNC) and len(fds) <= 1)
        return json.loads(data) if data else None, fds.pop() if fds else None
    finally:
        for fd in fds:
            os.close(fd)


def process_start(pid):
    try:
        with open(f"/proc/{pid}/stat", "rb") as process:
            fields = process.read(4096).rsplit(b") ", 1)[-1].split()
        return int(fields[19]) if fields[0] != b"Z" else None
    except (OSError, ValueError, IndexError):
        return None


def delegated(pid):
    with open(f"/proc/{pid}/cgroup", "rb") as cgroup:
        return f"wdeck-core-{pid}.scope".encode() in cgroup.read(8192).strip().split(b"/")


@contextmanager
def defer_stop():
    # The helper watches our pidfd. During a bounded reap or release, keep
    # the owner alive until the child or the per-game recovery is finished.
    previous = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
    try:
        yield
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, previous)


class CoreStillRunning(Refusal):
    pass


def finish(child):
    if child.poll() is not None:
        return child.returncode
    child.terminate()
    try:
        return child.wait(timeout=3)
    except subprocess.TimeoutExpired:
        child.kill()
        try:
            return child.wait(timeout=1)
        except subprocess.TimeoutExpired:
            raise CoreStillRunning("could not reap the core") from None


def core_process(release, env):
    # systemd-run --scope execs in place. A distinct PID is valid for the
    # delegated cgroup parser and systemd rejects a pre-existing unit name.
    return subprocess.Popen([
        "/usr/bin/bash", "-c",
        'exec /usr/bin/systemd-run --user --scope --quiet --collect '
        '--unit="wdeck-core-$BASHPID" -p Delegate=yes '
        '-p PartOf=gamescope-session-plus@steam.service -- "$1"',
        "wdeck-core", str(release / "bin/wdeck-session"),
    ], env=env, stdin=subprocess.DEVNULL, close_fds=True)


@dataclass
class Armed:
    proof: dict
    source_tree: dict
    target_tree: dict
    api: dict
    state: dict
    trust: dict
    link: list
    login: str
    operation: int
    desktop: object
    fd: int
    install: ExitStack | None
    expiry: float
    committed: bool = False

    def close_install(self):
        if self.install is not None:
            self.install.close()
            self.install = None

    def close(self):
        self.close_install()
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None


@dataclass
class Incoming:
    armed: Armed
    restoring: bool = False
    accepted: bool = False
    activated: bool = False


class Generation:
    def __init__(self, supervisor, release, incoming):
        self.supervisor = supervisor
        self.release = release
        self.incoming = incoming
        self.generation = secrets.token_hex(16)
        self.arm = None
        self.connection = None
        self.child = None
        self.start = None
        self.counter = -1
        self.ready_at = None
        self.latest = None
        self.operation = 0
        self.last_request = 0
        self.listener = None
        self.start_sent = False
        self.activation_only = False

    def launch(self):
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        self.listener = listener
        address = "wdeck-core-" + self.generation
        listener.bind("\0" + address)
        listener.listen(4)
        listener.setblocking(False)
        self.supervisor.clear_heartbeat()
        env = os.environ | {"WDECK_RELEASE_DIR": str(self.release),
                            "WDECK_HANDOFF_SOCKET": address,
                            "WDECK_HANDOFF_INCOMING": "1" if self.incoming else "0"}
        self.child = self.supervisor.launch(self.release, env)
        self.start = process_start(self.child.pid)
        require(self.start is not None, "unmanaged")

    def accept(self):
        connection, _ = self.listener.accept()
        with ExitStack() as stack:
            stack.callback(connection.close)
            pid, uid, _ = struct.unpack("iII", connection.getsockopt(
                socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("iII")))
            if (uid != os.getuid() or pid != self.child.pid or process_start(pid) != self.start
                    or not self.supervisor.check_process(pid, self.release)):
                return
            connection.settimeout(SEND_SECONDS)
            incoming = self.incoming
            handoff = incoming.armed if incoming else None
            reconnect = self.start_sent
            if reconnect and (incoming is None or not incoming.accepted or self.ready_at is None
                              or time.monotonic() - self.ready_at >= ACTIVATE_SECONDS):
                return
            packet = dict(event="activation" if reconnect else "start", version=WIRE,
                          generation=self.generation, login=os.environ["WDECK_SESSION_ID"],
                          release=self.release.name, operation=handoff.operation if handoff else 0,
                          desktop=handoff.desktop if handoff and not reconnect else None,
                          library=handoff.proof["library"] if handoff else None)
            send(connection, packet, handoff.fd if handoff and not reconnect else None)
            self.connection = connection
            self.start_sent = True
            self.activation_only = reconnect
            if reconnect or incoming is None:
                self.listener.close()
                self.listener = None
            stack.pop_all()

    def check_current(self):
        pid = self.child.pid
        require(self.counter > 0 and process_start(pid) == self.start
                and self.supervisor.check_process(pid, self.release)
                and self.supervisor.check_scope(pid), "unmanaged")
        require(self.incoming is None or self.incoming.activated, "changed")

    def preflight(self):
        self.check_current()
        guard = self.supervisor.guard()
        with install_lock(guard.base):
            return guard.preflight(self.release)[0]

    def prepare_arm(self, request, fd):
        self.check_current()
        operation = request["operation"]
        require(type(operation) is int and self.operation < operation < 2 ** 64 and self.arm is None)
        self.operation = operation
        guard = self.supervisor.guard()
        holds_core_lock(fd, self.supervisor.core_lock)
        with ExitStack() as stack:
            stack.enter_context(install_lock(guard.base))
            proof, before, after, api, state, trust, link, login = guard.preflight(
                self.release, request["proof"])
            holds_core_lock(fd, self.supervisor.core_lock)
            self.arm = Armed(proof, before, after, api, state, trust, link, login,
                             operation, request["desktop"], fd, stack.pop_all(),
                             time.monotonic() + ARM_SECONDS)

    def accepted_boot(self):
        incoming = self.incoming
        require(incoming is not None and not incoming.accepted)
        guard = self.supervisor.guard()
        handoff = incoming.armed
        holds_core_lock(handoff.fd, self.supervisor.core_lock)
        require(self.supervisor.check_scope(self.child.pid), "unmanaged")
        if incoming.restoring:
            require(guard.activation(handoff, restoring=True))
        else:
            guard.before_boot(handoff)
        handoff.close_install()
        incoming.accepted = True

    def accepted_activation(self):
        incoming = self.incoming
        require(incoming is not None and incoming.accepted and self.counter > 0)
        guard = self.supervisor.guard()
        with install_lock(guard.base):
            require(guard.activation(incoming.armed, restoring=incoming.restoring))
        incoming.armed.close()
        incoming.activated = True

    def request(self, packet, fd):
        require(type(packet) is dict and packet.get("generation") == self.generation)
        method = packet.get("method")
        require(not self.activation_only or method == "activated", "unmanaged")
        if method == "arm":
            keys(packet, "method", "generation", "request", "operation", "proof", "desktop")
            require(fd is not None and type(packet["proof"]) is dict
                    and type(packet["desktop"]) in (list, dict))
            self.prepare_arm(packet, fd)
        else:
            keys(packet, "method", "generation", "request")
            require(fd is None)
            if method == "accepted":
                self.accepted_boot()
            elif method == "activated":
                self.accepted_activation()
            elif method == "preflight":
                return self.preflight()
            elif method == "abort":
                if self.arm:
                    self.arm.close()
                    self.arm = None
            elif method == "commit":
                require(self.arm and not self.arm.committed and time.monotonic() < self.arm.expiry)
                self.arm.committed = True
            else:
                raise Refusal()
        return None

    def packet(self):
        fd = None
        try:
            packet, fd = receive(self.connection)
            if packet is None:
                self.disconnect()
                return
            require(type(packet) is dict)
            request_id = packet.get("request")
            require(type(request_id) is int and self.last_request < request_id < 2 ** 64)
            self.last_request = request_id
            try:
                with deadline():
                    # Read the current child's positive readiness again. B's
                    # activation may complete between monitoring samples.
                    self.readiness()
                    proof = self.request(packet, fd)
                result = {"ok": True, "proof": proof} if proof is not None else {"ok": True}
            except (Exception, SystemExit) as error:
                code = str(error)
                result = {"error": code if code in SAFE_REASONS else "incompatible"}
            if self.arm and self.arm.fd == fd:
                fd = None
            # Commit is deliberately unidirectional. A may close the socket
            # as soon as it queues the final packet and exits.
            if packet.get("method") != "commit":
                send(self.connection, result | {"request": request_id})
        except (OSError, ValueError, Refusal, RecursionError):
            self.disconnect()
        finally:
            if fd is not None:
                os.close(fd)

    def disconnect(self):
        if self.connection is not None:
            self.connection.close()
            self.connection = None
        if self.arm and not self.arm.committed:
            self.arm.close()
            self.arm = None

    def readiness(self):
        count = self.supervisor.heartbeat(self.child.pid, self.start)
        now = time.monotonic()
        if count is not None and count > self.counter:
            if self.counter < 0:
                log("session ready")
                self.ready_at = now
            self.counter = count
            self.latest = now

    def monitor(self):
        self.launch()
        started = self.latest = last_tick = time.monotonic()
        wall_previous = self.supervisor.boottime()
        while self.child.poll() is None:
            if os.getppid() != self.supervisor.parent:
                raise Stopped()
            now = time.monotonic()
            wall = self.supervisor.boottime()
            # A suspend gap must not turn a resumed child into a failed boot.
            if wall - wall_previous - (now - last_tick) > 5:
                started = self.latest = now
                if self.ready_at is not None:
                    self.ready_at = now
            wall_previous, last_tick = wall, now
            self.readiness()
            if self.arm and now >= self.arm.expiry:
                self.arm.close()
                self.arm = None
            if self.ready_at is None and now - started >= self.supervisor.startup:
                log("core did not signal readiness")
                return 124, None
            if self.ready_at is not None and now - self.latest >= self.supervisor.stale:
                log("core heartbeat expired")
                return 124, None
            if (self.incoming and self.ready_at is not None
                    and now - self.ready_at >= ACTIVATE_SECONDS):
                if self.listener is not None:
                    self.listener.close()
                    self.listener = None
                if not self.incoming.activated:
                    log("core did not finish activation")
                    return 124, None
            handle = self.connection or self.listener
            readable, _, _ = select.select([handle] if handle else [], [], [], 0.5)
            if readable:
                if self.connection is not None:
                    self.packet()
                else:
                    self.accept()

        # A dedicated exit alone never authorizes a switch. Drain the final
        # atomic packet already queued by the exact child before its exit.
        if self.connection is not None and select.select([self.connection], [], [], 0)[0]:
            self.packet()
        status = self.child.returncode
        self.readiness()
        count = self.supervisor.heartbeat(self.child.pid, self.start)
        final_ready = count is not None and count > 0 and count >= self.counter
        if status == SWITCH:
            if (self.arm and self.arm.committed and final_ready
                    and time.monotonic() < self.arm.expiry):
                completed = self.arm
                self.arm = None
                return SWITCH, completed
            log("refused a core switch without a complete matching request")
            return 1, None
        if self.incoming and not self.incoming.activated:
            return 1, None
        if (status == 0 and self.counter < 0) or (status in (90, 91, 92) and not final_ready):
            return 1, None
        return status if status >= 0 else 128 - status, None

    def run(self):
        try:
            return self.monitor()
        finally:
            try:
                if self.child is not None:
                    with defer_stop():
                        finish(self.child)
            finally:
                if self.listener is not None:
                    self.listener.close()
                self.disconnect()
                if self.arm is not None:
                    self.arm.close()


class PowerFailure(Refusal):
    pass


def power_request(operation):
    # Private pipes to the outer shell, never inherited by a core or its
    # helpers. The shell bounds the lease and recovery independently of startup.
    message = operation.encode() + b"\n"
    try:
        if (os.write(4, message) == len(message) and select.select([3], [], [], 75)[0]
                and os.read(3, 1) == b"1"):
            return
    except OSError:
        pass
    raise PowerFailure()


class Supervisor:
    def __init__(self, origin, runtime, heartbeat, startup, stale):
        self.origin = origin
        self.parent = os.getppid()
        self.core_lock = runtime / "core.lock"
        self.heartbeat_path = heartbeat
        self.startup, self.stale = startup, stale
        self._guard = None

    def guard(self):
        require(self._guard is not None, "unmanaged")
        return self._guard

    launch = staticmethod(core_process)
    power = staticmethod(power_request)
    check_scope = staticmethod(delegated)

    @staticmethod
    def check_process(pid, release):
        try:
            return Path(f"/proc/{pid}/exe").readlink() == release / "bin/wdeck-session"
        except OSError:
            return False

    @staticmethod
    def boottime():
        return time.clock_gettime(time.CLOCK_BOOTTIME)

    def clear_heartbeat(self):
        path = self.heartbeat_path
        if os.path.lexists(path):
            info = path.lstat()
            require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid(), "changed")
            path.unlink()

    def heartbeat(self, pid, start):
        try:
            fd = os.open(self.heartbeat_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
                    return None
                record = stream.read(65)
            value = re.fullmatch(rb"(\d{1,10}) (0|[1-9][0-9]{0,17})\n", record)
            if value and int(value[1]) == pid and start is not None:
                return int(value[2])
        except OSError:
            pass
        return None

    def next_core(self, armed, restoring=False):
        guard = self.guard()
        label = "source" if restoring else "target"
        release = guard.base / "releases" / armed.proof[label]["tag"]
        incoming = Incoming(armed, restoring)
        return self.run_core(release, incoming)

    def run_core(self, release, incoming=None):
        self.power("prepare")
        # Renewal can take time. Validate the choice after the lease is ready.
        try:
            if incoming:
                with deadline():
                    if incoming.restoring:
                        require(self.guard().activation(incoming.armed, restoring=True))
                    else:
                        self.guard().before_boot(incoming.armed)
            status, armed = Generation(self, release, incoming).run()
        except CoreStillRunning:
            raise
        except (Exception, SystemExit, Stopped):
            # Includes failed exec and controlled shutdown. Keep the helper's
            # pidfd owner alive until the outer shell has finished recovery.
            with defer_stop():
                self.power("release")
            raise
        try:
            with defer_stop():
                self.power("release")
        except BaseException:
            if armed is not None:
                armed.close()
            raise
        return status, armed

    def switch(self, armed):
        try:
            try:
                status, following = self.next_core(armed)
                if armed.fd is None:
                    return status, following
            except (CoreStillRunning, PowerFailure):
                raise
            except (Exception, SystemExit):
                if armed.fd is None:
                    raise
            # Generation.run has reaped the new core. No process outside the
            # broker retains a copy of the lock while it changes current.
            log("new core did not finish starting; checking bounded recovery")
            with deadline():
                guard = self.guard()
                holds_core_lock(armed.fd, self.core_lock)
                if armed.install is None:
                    with ExitStack() as stack:
                        stack.enter_context(install_lock(guard.base))
                        armed.install = stack.pop_all()
                guard.recover(armed)
            return self.next_core(armed, restoring=True)
        finally:
            armed.close()

    def run(self):
        if self._guard is None:
            try:
                with deadline():
                    self._guard = Guard(self.origin)
            except (Exception, SystemExit):
                log("in-place updates unavailable for this login")
        status, armed = self.run_core(self.origin)
        while status == SWITCH and armed is not None:
            status, armed = self.switch(armed)
        return status


class Stopped(BaseException):
    pass


def stop(_signal, _frame):
    # A group signal followed by the shell's TERM must not interrupt reap.
    for signum in STOP_SIGNALS:
        signal.signal(signum, signal.SIG_IGN)
    raise Stopped()


def main():
    if len(sys.argv) != 3:
        return 2
    os.umask(0o077)
    for signum in STOP_SIGNALS:
        signal.signal(signum, stop)
    origin = Path(os.environ["WDECK_RELEASE_DIR"])
    heart = Path(os.environ["WDECK_HEARTBEAT"])
    try:
        for fd in (3, 4):
            os.set_inheritable(fd, False)
        return Supervisor(origin, heart.parent, heart, int(sys.argv[1]), int(sys.argv[2])).run()
    except Stopped:
        return 143
    except (Exception, SystemExit):
        log("core supervision or recovery failed; returning to the original session entry")
        return 1


if __name__ == "__main__":
    sys.exit(main())
