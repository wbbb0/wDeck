#!/usr/bin/python3
"""Isolated Linux handoff tests. No systemd user units, games or devices."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import struct
import socket
import subprocess
import sys
import tempfile
import time
import unittest

MODULE = Path(__file__).resolve().parents[1] / "platform/armada/core-supervisor.py"

CORE = r"""
from array import array
import fcntl
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

base = Path(os.environ["TEST_BASE"])
release = Path(os.environ["WDECK_RELEASE_DIR"]).name
heartbeat = Path(os.environ["WDECK_HEARTBEAT"])
log = base / "trace"
with log.open("a") as trace:
    print("start", release, os.getpid(), file=trace)
mode = os.environ["TEST_MODE"]
first = not (base / "first").exists()
if first:
    (base / "first").touch()

# Ability to send protocol packets is private to the exact launched PID.
connection = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
connection.settimeout(7)
address = os.environ["WDECK_HANDOFF_SOCKET"]
generation = address.removeprefix("wdeck-core-")
if mode == "foreign-peer" and first:
    subprocess.run([sys.executable, "-c",
        'import socket, sys; s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET); '
        's.settimeout(2); s.connect(chr(0) + sys.argv[1]); assert not s.recv(16)', address],
        check=True, timeout=3)
connection.connect("\0" + address)
raw, ancillary, _, _ = connection.recvmsg(131072, socket.CMSG_SPACE(4), socket.MSG_CMSG_CLOEXEC)
start = json.loads(raw)
assert start["generation"] == generation and start["release"] == release
assert start["version"] == 1

request_id = 0

def request(method, fd=None, **fields):
    global request_id
    request_id += 1
    packet = dict(method=method, generation=generation, request=request_id, **fields)
    control = [] if fd is None else [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array("i", [fd]))]
    connection.sendmsg([json.dumps(packet).encode()], control)
    if method != "commit":
        reply = json.loads(connection.recv(131072))
        assert reply.pop("request") == request_id
        return reply

def busy(path):
    with path.open("r+b") as check:
        try:
            fcntl.flock(check, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False

core_lock = heartbeat.with_name("core.lock")
install_lock = base / "install.lock"
incoming = os.environ["WDECK_HANDOFF_INCOMING"] == "1"
if incoming:
    assert ancillary and start["operation"] > 0
    fd = array("i")
    fd.frombytes(ancillary[0][2])
    assert len(fd) == 1 and not os.get_inheritable(fd[0])
    assert busy(core_lock) and busy(install_lock)
    assert start["desktop"] == [{"desktop_id": "fixture.desktop"}]
    if mode == "failed-before-ack" and release == "B":
        sys.exit(2)
    assert request("accepted") == {"ok": True}
    assert not busy(install_lock) and busy(core_lock)
    owner = os.fdopen(fd[0], "r+b")
else:
    assert not ancillary and not start["operation"]
    owner = os.fdopen(os.open(core_lock, os.O_CREAT | os.O_RDWR, 0o600), "r+b")
    fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)

if mode == "success":
    # A launches the app with its core lock and RPC socket open. B reconnects
    # to the same process and reads its in-memory draft after A is reaped.
    endpoint = str(base / "application")
    if first:
        program = '''
import os, socket, sys
with socket.socket(socket.AF_UNIX) as server:
    server.bind(sys.argv[1])
    server.listen()
    server.settimeout(12)
    text = None
    for _ in range(2):
        with server.accept()[0] as client:
            client.settimeout(4)
            message = client.recv(64)
            if text is None:
                text = message
            client.sendall(str(os.getpid()).encode() + b":" + text)
'''
        app = subprocess.Popen([sys.executable, "-I", "-B", "-c", program, endpoint],
                               close_fds=True, stdin=subprocess.DEVNULL,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        limit = time.monotonic() + 3
        while not os.path.exists(endpoint):
            assert app.poll() is None and time.monotonic() < limit
            time.sleep(0.01)
        (base / "app-pid").write_text(str(app.pid))
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(3)
        client.connect(endpoint)
        client.sendall(b"draft" if first else b"read")
        assert client.recv(64) == (base / "app-pid").read_bytes() + b":draft"
    if not first:
        (base / "restored").touch()

if mode == "old-heartbeat" and release == "B":
    old_pid = (base / "old-pid").read_text()
    heartbeat.write_text(old_pid + " 777\n")
    time.sleep(10)
    sys.exit(1)

def beat():
    staged = heartbeat.with_suffix(".new")
    staged.write_text(f"{os.getpid()} 1\n")
    staged.replace(heartbeat)

beat()
if incoming:
    if release != "A":
        if mode == "failed-after-ack":
            sys.exit(2)
        if mode != "reconnect-rejected":
            (base / "active").write_text(release)
        if mode == "lost-activation-reply":
            sys.exit(2)
        if mode == "activation-busy":
            with install_lock.open("r+b") as writer:
                fcntl.flock(writer, fcntl.LOCK_EX | fcntl.LOCK_NB)
                assert request("activated") == {"error": "busy"}
        if mode in ("lost-reply-continues", "reconnect-rejected"):
            # Discard the first receipt after sending the request, then
            # reconnect from this same PID with a later request sequence.
            request_id += 1
            connection.send(json.dumps(dict(method="activated", generation=generation,
                                            request=request_id)).encode())
            connection.close()
            connection = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            connection.settimeout(7)
            connection.connect("\0" + address)
            raw, ancillary, _, _ = connection.recvmsg(131072, socket.CMSG_SPACE(4))
            assert not ancillary
            resumed = json.loads(raw)
            assert resumed == dict(start, event="activation", desktop=None)
            assert request("preflight") == {"error": "unmanaged"}
            expected = {"error": "changed"} if mode == "reconnect-rejected" else {"ok": True}
            assert request("activated") == expected
            sys.exit(2 if mode == "reconnect-rejected" else 0)
    assert request("activated") == {"ok": True}

if mode == "continuous" and release == "B":
    (base / "current").write_text("C")
    (base / "active").write_text(release)
elif mode != "continuous" and not first or release == "C":
    sys.exit(0)

if mode == "bare-exit":
    sys.exit(93)

if mode == "install-busy":
    with install_lock.open("r+b") as writer:
        fcntl.flock(writer, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert request("preflight") == {"error": "busy"}
    sys.exit(0)

proof = request("preflight")["proof"]
if mode == "unlocked-descriptor":
    with core_lock.open("r+b") as wrong:
        assert request("arm", wrong.fileno(), proof=proof, operation=1, desktop=[]) == {"error": "lock"}
    sys.exit(93)
if mode == "changed-proof":
    assert request("arm", owner.fileno(), proof={}, operation=1, desktop=[]) == {"error": "changed"}
    sys.exit(93)

apps = [{"desktop_id": "fixture.desktop"}]
assert request("arm", owner.fileno(), proof=proof, operation=1, desktop=apps) == {"ok": True}
assert busy(core_lock) and busy(install_lock)
if mode == "abort":
    assert request("abort") == {"ok": True}
    assert not busy(install_lock)
    sys.exit(0)
if mode == "no-commit":
    sys.exit(93)
if mode == "changed-after-arm":
    (base / "current").write_text("C")
if mode == "old-heartbeat":
    (base / "old-pid").write_text(str(os.getpid()))
request("commit")
sys.exit(93)
"""


@contextmanager
def environment(**vars):
    previous = {key: os.environ.get(key) for key in vars}
    os.environ.update(vars)
    try:
        yield
    finally:
        for key, value in previous.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


class FixtureGuard:
    """Disposable selection records. The supervisor itself uses real SCM_RIGHTS,
    flock(), /proc, peer credentials, readiness, lifecycle and recovery order."""

    def __init__(self, base, error):
        self.base = base
        self.error = error

    def value(self, field):
        return (self.base / field).read_text()

    def preflight(self, release, expected=None):
        source = dict(tag=release.name)
        target = dict(tag=self.value("current"))
        proof = dict(source=source, target=target, binding="limited", library=[1, 2])
        if release.name != self.value("active") or (expected is not None and expected != proof):
            raise self.error("changed")
        return proof, {}, {}, {}, {}, {}, [], "test-login"

    def before_boot(self, armed):
        if (self.value("active") != armed.proof["source"]["tag"]
                or self.value("current") != armed.proof["target"]["tag"]):
            raise self.error("changed")

    def activation(self, armed, *, restoring=False):
        tag = armed.proof["source" if restoring else "target"]["tag"]
        return self.value("active") == self.value("current") == tag

    def recover(self, armed):
        self.before_boot(armed)
        (self.base / "current").write_text(armed.proof["source"]["tag"])
        with (self.base / "trace").open("a") as trace:
            print("recover", file=trace)


class HandoffTest(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(MODULE))
        self.scratch = tempfile.TemporaryDirectory(prefix="wdeck-handoff-")
        self.addCleanup(self.scratch.cleanup)
        self.base = Path(self.scratch.name)
        self.heartbeat = self.base / "heartbeat"
        self.script = self.base / "session.py"
        self.script.write_text(CORE)
        (self.base / "active").write_text("A")
        (self.base / "current").write_text("B")
        (self.base / "install.lock").touch(mode=0o600)

    def exercise(self, mode):
        origin = self.base / "releases/A"
        operations = []

        def power(action):
            operations.append(action)
            if mode == "release-error" and len(operations) == 4:
                raise self.module["PowerFailure"]()

        def launch(release, env):
            if release.name == "B" and mode in ("exec-error", "release-error"):
                raise OSError("launch failed")
            return subprocess.Popen([sys.executable, "-I", "-B", self.script], env=env,
                                    close_fds=True)

        supervisor = self.module["Supervisor"](origin, self.base, self.heartbeat, 2, 4)
        supervisor._guard = FixtureGuard(self.base, self.module["Refusal"])
        supervisor.launch = launch
        supervisor.power = power
        supervisor.check_process = lambda pid, release: True
        supervisor.check_scope = lambda pid: True
        with environment(TEST_MODE=mode, TEST_BASE=str(self.base),
                         WDECK_HEARTBEAT=str(self.heartbeat), WDECK_SESSION_ID="test-login"):
            try:
                result = supervisor.run()
            except self.module["Refusal"]:
                result = 1
        self.assertEqual(operations, ["prepare", "release"] * (len(operations) // 2))
        # Both locks are available after *every* success/failure path.
        for name in ("core.lock", "install.lock"):
            with (self.base / name).open("rb") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        events = [line.split() for line in (self.base / "trace").read_text().splitlines()]
        generations = [line[1] for line in events if line[0] == "start"]
        pids = [int(line[2]) for line in events if line[0] == "start"]
        self.assertEqual(len(pids), len(set(pids)))
        self.assertTrue(all(self.module["process_start"](pid) is None for pid in pids))
        return result, generations, sum(line == ["recover"] for line in events)

    def exercise_power(self, mode, expected):
        """Run the actual shell and broker. Replace only systemd, sudo and the
        device, keeping real process identities, pipes and the one-shot socket."""
        root = self.base
        origin = root / "releases/A"
        platform = origin / "platform/armada"
        platform.mkdir(parents=True)
        for tag in "ABC":
            binary = root / "releases" / tag / "bin/wdeck-session"
            binary.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(sys.executable, binary)
        recovery = origin / "bin/wdeck-performance-recover"
        recovery.write_text(r'''#!/bin/bash
if [[ $TEST_MODE == release-signal ]]; then
    kill -TERM "$(cat "$TEST_BASE/owner")"
    sleep 0.15
fi
mv "$1" "$1.restored"
''')
        recovery.chmod(0o700)
        scope = root / "scope"
        scope.write_text(r'''#!/bin/bash
set -eu
[[ $* == "--user --scope --quiet --collect --unit=wdeck-core-$$ -p Delegate=yes -p PartOf=gamescope-session-plus@steam.service -- "* ]]
exec "${11}" -I -B "$TEST_BASE/session.py"
''')
        scope.chmod(0o700)
        sudo = root / "sudo"
        sudo.write_text(r'''#!/usr/bin/python3 -I
import os, socket, sys
assert sys.argv[1:4] == ["-n", "--", "/var/usrlocal/libexec/wdeck-power-session"]
with socket.socket(socket.AF_UNIX) as control:
    control.settimeout(8)
    control.connect(os.environ["TEST_BASE"] + "/power")
    control.sendall(" ".join(sys.argv[4:]).encode())
    if control.recv(1) != b"1":
        sys.exit(2)
print("received")
''')
        sudo.chmod(0o700)
        shell = (MODULE.parent / "supervise").read_text().replace(
            "/usr/bin/sudo", str(sudo)).replace("/usr/bin/systemd-run", str(scope))
        (platform / "supervise").write_text(shell)
        # Use the production launcher, including the exec chain and the
        # broker's /proc executable check. The fixture has no real cgroup.
        broker = MODULE.read_text().replace("/usr/bin/systemd-run", str(scope))
        patch = '''
_fixture = runpy.run_path(os.environ["TEST_HANDOFF"])
Guard = lambda origin: _fixture["FixtureGuard"](Path(os.environ["TEST_BASE"]), Refusal)
Supervisor.check_scope = staticmethod(lambda pid: True)
'''
        (platform / MODULE.name).write_text(broker.replace('if __name__ == "__main__":',
                                                           patch + '\nif __name__ == "__main__":'))
        shutil.copy(MODULE.with_name("core-handoff.py"), platform)
        self.script.write_text(r'''
import os, socket, time
from pathlib import Path
Path(os.environ["WDECK_PERF_JOURNAL"]).touch()
cpu = socket.socket(socket.AF_UNIX)
cpu.settimeout(5)
cpu.connect(f"\0wdeck-power-v1-{os.getppid()}")
assert cpu.recv(1) == b"1"
cpu.sendall(b"2")
assert cpu.recv(1) == b"2"
print("release", flush=True)  # Not a broker message.
if os.environ["TEST_MODE"] == "signal":
    time.sleep(15)
if os.environ["TEST_MODE"] in ("normal", "release-signal"):
    Path(os.environ["WDECK_HEARTBEAT"]).write_text(f"{os.getpid()} 1\n")
    raise SystemExit(0)
''' + CORE)
        script = '''
source "$1"
trusted_power_helper() { :; }
recover_stock_power() { :; }
supervise_main 5 5
'''
        env = dict(PATH="/usr/bin:/bin", HOME=str(root), XDG_RUNTIME_DIR=str(root), DISPLAY=":0",
                   WDECK_RELEASE_DIR=str(origin), WDECK_RUN_DIR=str(root), WDECK_SESSION_ID="fixture",
                   TEST_BASE=str(root), TEST_MODE=mode, TEST_HANDOFF=str(Path(__file__).resolve()),
                   GAMESCOPE_WAYLAND_DISPLAY="display")
        (root / "wdeck").mkdir()
        lease = runpy.run_path(str(MODULE.parent / "power/lease"))
        with socket.socket(socket.AF_UNIX) as display, socket.socket(socket.AF_UNIX) as control:
            display.bind(str(root / "display"))
            control.bind(str(root / "power"))
            control.listen()
            control.settimeout(9)
            proc = subprocess.Popen(["/usr/bin/bash", "-c", script, "test", platform / "supervise"],
                                    env=env, start_new_session=True)
            try:
                parent = None
                for tag in expected:
                    with control.accept()[0] as acquire, socket.socket(socket.AF_UNIX) as listener:
                        acquire.settimeout(3)
                        action, owner, start = acquire.recv(128).decode().split()
                        self.assertEqual(action, "acquire")
                        pid = int(owner)
                        self.assertNotEqual(pid, proc.pid)
                        self.assertEqual(self.module["process_start"](pid), int(start))
                        if parent is not None:
                            self.assertEqual(pid, parent)
                        parent = pid
                        (root / "owner").write_text(owner)
                        listener.bind(f"\0wdeck-power-v1-{pid}")
                        listener.settimeout(5)
                        listener.listen()
                        acquire.sendall(b"1")
                        with listener.accept()[0] as client:
                            listener.close()  # Installed helper never accepts a second core.
                            client.settimeout(5)
                            self.assertTrue(lease["is_core"](client, [os.getuid(), pid, int(start)]))
                            peer = struct.unpack("3i", client.getsockopt(
                                socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
                            self.assertEqual(Path(f"/proc/{peer}/exe").readlink(),
                                             root / "releases" / tag / "bin/wdeck-session")
                            client.sendall(b"1")
                            self.assertEqual(client.recv(1), b"2")
                            client.sendall(b"2")
                            if mode == "signal":
                                proc.terminate()
                            self.assertEqual(client.recv(1), b"")
                    with control.accept()[0] as release:
                        release.settimeout(3)
                        self.assertEqual(release.recv(128), f"release {pid} {start}".encode())
                        self.assertIsNone(self.module["process_start"](peer))
                        # A real helper restores on pidfd readability, even
                        # before the explicit release if the broker died.
                        self.assertEqual(self.module["process_start"](pid), int(start))
                        (root / "wdeck/performance.json.restored").unlink()
                        release.sendall(b"1")
                self.assertEqual(proc.wait(timeout=6), 143 if mode.endswith("signal") else 0)
                self.assertIsNone(self.module["process_start"](parent))
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait()

    def test_power_on_ordinary_launch(self):
        self.exercise_power("normal", "A")

    def test_power_reacquired_each_generation(self):
        self.exercise_power("continuous", "ABC")

    def test_power_reacquired_on_recovery(self):
        self.exercise_power("failed-after-ack", "ABA")

    def test_power_released_on_termination(self):
        self.exercise_power("signal", "A")

    def test_owner_survives_signal_during_recovery(self):
        self.exercise_power("release-signal", "A")

    def test_failed_exec_releases_before_recovering(self):
        self.assertEqual(self.exercise("exec-error"), (0, ["A", "A"], 1))

    def test_failed_release_vetoes_recovery_and_relaunch(self):
        self.assertEqual(self.exercise("release-error"), (1, ["A"], 0))
        self.assertEqual((self.base / "current").read_text(), "B")

    def test_two_consecutive_generations(self):
        self.assertEqual(self.exercise("continuous"), (0, ["A", "B", "C"], 0))

    def test_listener_refuses_another_pid_with_same_user(self):
        self.assertEqual(self.exercise("foreign-peer"), (0, ["A", "B"], 0))

    def test_launch_handoff_keeps_original_application(self):
        self.assertEqual(self.exercise("success"), (0, ["A", "B"], 0))
        self.assertTrue((self.base / "restored").exists())

    def test_recovers_once_before_releasing_install_lock(self):
        self.assertEqual(self.exercise("failed-before-ack"), (0, ["A", "B", "A"], 1))

    def test_recovers_once_after_releasing_install_lock(self):
        self.assertEqual(self.exercise("failed-after-ack"), (0, ["A", "B", "A"], 1))

    def test_old_heartbeat_does_not_unlock_activation(self):
        self.assertEqual(self.exercise("old-heartbeat"), (0, ["A", "B", "A"], 1))

    def test_keeps_new_selection_after_lost_activation_receipt(self):
        result, generations, recoveries = self.exercise("lost-activation-reply")
        self.assertNotEqual(result, 0)
        self.assertEqual((generations, recoveries), (["A", "B"], 0))
        self.assertEqual((self.base / "current").read_text(), "B")

    def test_activation_ack_is_rechecked_only_by_the_original_core(self):
        self.assertEqual(self.exercise("lost-reply-continues"), (0, ["A", "B"], 0))

    def test_activation_reconnect_does_not_authorize_pending_core(self):
        self.assertEqual(self.exercise("reconnect-rejected"), (0, ["A", "B", "A"], 1))

    def test_activation_busy_can_be_rechecked_without_reconnecting(self):
        self.assertEqual(self.exercise("activation-busy"), (0, ["A", "B"], 0))

    def test_does_not_select_over_changed_target(self):
        self.assertEqual(self.exercise("changed-after-arm"), (1, ["A"], 0))
        self.assertEqual((self.base / "current").read_text(), "C")

    def test_bare_exit_cannot_switch(self):
        self.assertEqual(self.exercise("bare-exit"), (1, ["A"], 0))

    def test_armed_exit_without_commit_cannot_switch(self):
        self.assertEqual(self.exercise("no-commit"), (1, ["A"], 0))

    def test_unlocked_descriptor_cannot_switch(self):
        self.assertEqual(self.exercise("unlocked-descriptor"), (1, ["A"], 0))

    def test_stale_proof_cannot_switch(self):
        self.assertEqual(self.exercise("changed-proof"), (1, ["A"], 0))

    def test_install_contention_preserves_session(self):
        self.assertEqual(self.exercise("install-busy"), (0, ["A"], 0))

    def test_abort_releases_reservation(self):
        self.assertEqual(self.exercise("abort"), (0, ["A"], 0))


if __name__ == "__main__":
    unittest.main()
