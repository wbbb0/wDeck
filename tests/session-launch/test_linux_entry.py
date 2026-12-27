#!/usr/bin/python3
"""Ally entry contracts using temporary profiles, real AF_UNIX peers and no hardware."""
import importlib.util
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

SOURCE = Path(__file__).resolve()
PLATFORM = SOURCE.parents[2] / "platform/armada"
SPEC = importlib.util.spec_from_file_location("linux_entry", PLATFORM / "linux-entry.py")
entry = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(entry)
import compositor as display


def simulate():
    # The child of a test compositor must itself authenticate the live parent.
    path = Path(os.environ["WDECK_LAUNCH_DIR"])
    kind = os.environ["TEST_MODE"]
    if kind == "never":
        time.sleep(5)
        return
    if kind == "crash":
        os.kill(os.getpid(), signal.SIGKILL)
    if kind == "skip":
        return
    if sys.argv[-1] == "--compositor":
        env = os.environ.copy()
        if kind == "wrong-parent":
            env["WDECK_SEAT_PID"] = str(os.getpid())
        status = subprocess.call([sys.executable, "-I", "-B", SOURCE, "--child"], env=env)
        sys.exit(status)
    verify = None
    if kind == "bad-display":
        verify = entry.Refused("wrong Xwayland")
    with mock.patch.object(display, "verify_display", side_effect=verify):
        stages = [b"preview"] if kind == "preview" else [b"session", b"supervisor", b"core"]
        if kind == "out-of-order":
            stages.reverse()
        try:
            for stage in stages:
                display.attest(path, path, stage)
        except (entry.Refused, OSError):
            sys.exit(5)
    entry.write_record(path, "finished", "ok")


class Entry(unittest.TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(mock.patch.dict(os.environ, {
            "HOME": str(self.directory),
            "XDG_RUNTIME_DIR": str(self.directory),
            "XDG_SESSION_TYPE": "wayland",
            "XDG_SESSION_ID": "7",
        }, clear=True))

    def test_direct_and_remote_desktop_cannot_take_over(self):
        with mock.patch.object(entry.ally, "check_session") as check:
            for marker in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SSH_CONNECTION", "SSH_TTY"):
                with self.subTest(marker=marker), mock.patch.dict(os.environ, {marker: "set"}):
                    with self.assertRaises(entry.Refused):
                        entry.check_local()
            check.assert_not_called()
            entry.check_local()
            check.assert_called_once_with()
        os.environ.update(WDECK_TRIAL="1", WDECK_MANAGED="1", WDECK_PERF_JOURNAL="test",
                          GAMESCOPE_WAYLAND_DISPLAY="old", STEAM_GAME_DISPLAY_0=":0")
        entry.clean_environment()
        self.assertEqual(os.environ["WDECK_PLATFORM"], "gamescope-x86_64")
        self.assertFalse(any(key in os.environ for key in (
            "WDECK_TRIAL", "WDECK_MANAGED", "WDECK_PERF_JOURNAL",
            "GAMESCOPE_WAYLAND_DISPLAY", "STEAM_GAME_DISPLAY_0")))

    def test_selection_refuses_previous_release_and_other_machine(self):
        base = self.directory / ".local/share/wdeck"
        base.mkdir(parents=True, mode=0o700)
        releases = base / "releases"
        releases.mkdir(mode=0o700)
        root = releases / "candidate"
        root.mkdir(mode=0o700)
        here = root / "platform/armada"
        here.mkdir(parents=True)
        current = base / "current"
        current.symlink_to(root)
        marker = here / "build-target"
        marker.write_text(entry.ally.PLATFORM)
        with mock.patch.object(entry, "ROOT", root), mock.patch.object(entry, "HERE", here), \
                mock.patch.object(os, "uname", return_value=mock.Mock(machine="x86_64")):
            entry.selected(self.directory)
            marker.write_text("armada-aarch64")
            with self.assertRaises(entry.Refused):
                entry.selected(self.directory)
            marker.write_text(entry.ally.PLATFORM)
            current.unlink()
            current.symlink_to(releases)
            with self.assertRaises(entry.Refused):
                entry.selected(self.directory)

    def test_preflight_only_uses_read_only_helpers(self):
        model = mock.Mock()
        model.name = "ROG Ally"
        with mock.patch.object(entry.ally, "detect", return_value=model), \
                mock.patch.object(entry, "trusted_binary"), mock.patch.object(entry, "executable", return_value=True), \
                mock.patch.object(entry, "invoke", return_value=True) as invoke, mock.patch("builtins.print"):
            entry.preflight(report=True)
            self.assertEqual([call.args[-1] for call in invoke.call_args_list],
                             ["check", "--check-login", "--check-runtime"])
        self.assertFalse((self.directory / "wdeck").exists())

    def test_login_lock_or_existing_session_prevents_restore(self):
        directory = self.directory / "wdeck"
        directory.mkdir(mode=0o700)
        with mock.patch.object(entry, "controller") as controller:
            for name in ("login.lock", "session.lock"):
                with self.subTest(name=name), entry.lock(directory / name):
                    with self.assertRaises(entry.Refused):
                        entry.session(recover=True)
            controller.assert_not_called()
            link = directory / "alias"
            link.symlink_to(directory / "login.lock")
            with self.assertRaises(OSError), entry.lock(link):
                self.fail("followed a symlink")

    def test_exit_allows_supervisor_to_finish_first(self):
        guard = entry.lock(self.directory / "session.lock")
        guard.__enter__()
        release = threading.Timer(.15, guard.__exit__, args=(None, None, None))
        release.start()
        try:
            with mock.patch.object(entry, "controller", return_value=True) as controller:
                entry.restore_if_idle(self.directory, wait=2)
                controller.assert_called_once_with("restore")
        finally:
            release.join()
        with entry.lock(self.directory / "session.lock"), mock.patch.object(entry, "controller") as controller:
            with self.assertRaisesRegex(entry.Refused, "--recover"):
                entry.restore_if_idle(self.directory, wait=.02)
            controller.assert_not_called()

    def test_crashed_display_retries_only_verified_lease(self):
        with mock.patch.object(entry, "check_local"), mock.patch.object(entry.ally, "check_session"), \
                mock.patch.object(entry, "controller", return_value=True) as controller, \
                mock.patch.object(entry, "preflight"), mock.patch.object(entry, "open_display", side_effect=OSError):
            with self.assertRaises(OSError):
                entry.session(recover=False)
        self.assertEqual(controller.call_args_list, [mock.call("restore"), mock.call("restore")])

    def test_outer_requires_finished_result_even_for_zero_status(self):
        with mock.patch.object(entry, "launch", return_value=0):
            with self.assertRaises(entry.Refused):
                entry.open_display(False)

    def test_preview_has_no_authority_or_desktop_profile(self):
        temp = self.directory / "login-preview"
        temp.mkdir()
        os.environ.update(WDECK_MANAGED="1", WDECK_CONTROLLER_PID="999",
                          WDECK_HEARTBEAT="/real", XDG_CONFIG_HOME="/real", DISPLAY=":321")
        with mock.patch.object(entry, "verify_inside"), mock.patch.object(entry, "launch_dir", return_value=temp), \
                mock.patch.object(entry.subprocess, "call", return_value=0) as call:
            self.assertEqual(entry.inner(True), 0)
        self.assertEqual(call.call_args.args[0], [entry.CORE, "--showcase"])
        profile = call.call_args.kwargs["env"]
        self.assertEqual(profile["HOME"], str(temp / "preview"))
        self.assertEqual(profile["DISPLAY"], ":321")
        self.assertFalse(set(profile) & {"WDECK_MANAGED", "WDECK_CONTROLLER_PID", "WDECK_HEARTBEAT",
                                        "XDG_CONFIG_HOME"})
        self.assertEqual((temp / "finished").read_text(), "ok")


class Compositor(unittest.TestCase):
    def test_process_and_socket_credentials(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket(socket.AF_UNIX) as sock:
            name = str(Path(directory) / "peer")
            sock.bind(name)
            sock.listen(1)
            self.assertEqual(display.peer(name), os.getpid())
        self.assertTrue(entry.ally.owned_process(os.getpid()))
        self.assertEqual(display.process(os.getpid())[0], os.getppid())

    def test_known_file_capability_is_narrow(self):
        bit = 1 << 23
        for permitted, inherited, extra, expected in (
            (bit, 0, 0, True), (bit, bit, 0, True), (bit, bit | 2, 0, False),
            (bit | 2, 0, 0, False), (bit, 0, 1, False), (0, bit, 0, False),
        ):
            value = struct.pack("<IIIII", 0x02000001, permitted, inherited, extra, 0)
            with mock.patch.object(os, "getxattr", return_value=value):
                self.assertEqual(display.nice_capability(Path("/unused")), expected)
        with mock.patch.object(display, "trusted_binary", return_value=(1, 2)), \
                mock.patch.object(Path, "samefile", return_value=False), \
                mock.patch.object(display, "nice_capability", return_value=True):
            with self.assertRaises(entry.Refused):
                display.check_binary(os.getpid(), Path("/wrong"), (1, 2))

    def test_wrong_wayland_or_xwayland_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory, socket.socket(socket.AF_UNIX) as sock, \
                mock.patch.dict(os.environ, DISPLAY=":75", STEAM_GAME_DISPLAY_0=":75",
                                WAYLAND_DISPLAY="display", GAMESCOPE_WAYLAND_DISPLAY="display"):
            path = Path(directory)
            sock.bind(str(path / "display"))
            sock.listen(1)
            with mock.patch.object(display, "peer", return_value=100):
                display.verify_display(100, path)
                os.environ["STEAM_GAME_DISPLAY_0"] = ":76"
                with self.assertRaises(entry.Refused):
                    display.verify_display(100, path)
                os.environ["STEAM_GAME_DISPLAY_0"] = ":75"
                with self.assertRaises(entry.Refused):
                    display.verify_display(200, path)
            with mock.patch.object(display, "peer", side_effect=[100, 200]), \
                    mock.patch.object(display, "below", return_value=False):
                with self.assertRaises(entry.Refused):
                    display.verify_display(100, path)

    def test_direct_child_and_grandchild_handshake_and_failures(self):
        python = Path("/usr/bin/python3")
        for kind in ("preview", "session", "out-of-order", "bad-display", "wrong-parent", "crash", "skip"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as directory, \
                    mock.patch.object(display, "GAMESCOPE", python), mock.patch.dict(os.environ, TEST_MODE=kind):
                directory = Path(directory)
                def launch():
                    return display.launch(directory, ["-I", "-B", SOURCE, "--compositor"], kind == "preview")
                if kind in ("session", "preview"):
                    self.assertEqual(launch(), 0)
                    self.assertEqual((directory / "finished").read_text(), "ok")
                else:
                    with self.assertRaises((entry.Refused, OSError)):
                        launch()
                    self.assertFalse((directory / "finished").exists())

    def test_start_hang_has_a_deadline(self):
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as listener, \
                subprocess.Popen(["/usr/bin/sleep", "1"]) as child:
            try:
                listener.bind("\0wdeck-timeout-" + str(os.getpid()))
                listener.listen(1)
                with self.assertRaises(entry.Refused):
                    display.wait_ready(listener, child, None, None, True, timeout=.04)
            finally:
                child.terminate()

class Supervisor(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.runtime = self.root / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.pipe = self.enterContext(socket.socket(socket.AF_UNIX))
        self.pipe.bind(str(self.runtime / "inside"))
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.platform = self.root / "platform/armada"
        self.platform.mkdir(parents=True)
        self.env = {"HOME": str(self.root), "XDG_RUNTIME_DIR": str(self.runtime),
                    "WDECK_PLATFORM": "gamescope-x86_64", "WDECK_RELEASE_DIR": str(self.root),
                    "WDECK_SESSION_ID": "t1", "DISPLAY": ":42", "GAMESCOPE_WAYLAND_DISPLAY": "inside",
                    "WDECK_HAS_BOTTOM": "0", "WDECK_FPS_EXCLUSIVE": "1", "PATH": "/usr/bin:/bin"}
        self.log = self.root / "trace"

        def write(dest, value):
            dest.write_text(value)
            dest.chmod(0o700)

        # Never call a system service, including when a fixture fails.
        script = (PLATFORM / "supervise").read_text()
        for name in ("systemd-run", "systemctl", "steamos-session-select"):
            script = script.replace("/usr/bin/" + name, str(self.bin / name))
        write(self.platform / "supervise", script)
        write(self.platform / "linux-entry.py", """import os, sys
with open(os.environ["HOME"] + "/trace", "a") as file:
    print(sys.argv[1], file=file)
last = sys.argv[1] == "--verify-seat" and os.environ.get("REFUSE") == "late" and (
    open(os.environ["HOME"] + "/trace").read().count("--verify-seat") == 2)
sys.exit(int(last or sys.argv[1] == os.environ.get("REFUSE")))
""")
        write(self.platform / "controller.sh", """
wdeck_prepare() { echo prepare >>"$HOME/trace"; }
wdeck_watch() { exec /usr/bin/sleep 30; }
wdeck_restore() { echo restore >>"$HOME/trace"; }
""")
        for name in ("systemctl", "steamos-session-select"):
            write(self.bin / name, '#!/usr/bin/bash\necho "action $*" >>"$HOME/trace"\n')
        write(self.bin / "systemd-run", """#!/usr/bin/bash
set -eu
echo "delegate $*" >>"$HOME/trace"
[[ "${SCOPE:-}" != missing ]] || exit 1
while [[ $1 != -- ]]; do shift; done
shift
[[ $1 == /usr/bin/true || "${SCOPE:-}" != lost ]] || exit 1
exec "$@"
""")
        write(self.bin / "wdeck-performance-recover", '#!/usr/bin/bash\necho unexpected >>"$HOME/trace"\n')
        write(self.bin / "wdeck-session", """#!/usr/bin/bash
set -eu
if (( $# > 0 )); then
    echo "$1" >>"$HOME/trace"
    [[ $1 != "${REFUSE:-}" ]]
    exit
fi
[[ -z ${WDECK_FPS_EXCLUSIVE:-} && -z ${WDECK_PERF_JOURNAL:-} && $WDECK_MANAGED == 1 ]]
[[ $WAYLAND_DISPLAY == inside ]]
kill -0 "$WDECK_CONTROLLER_PID"
echo core >>"$HOME/trace"
echo "$$ 1" > "$WDECK_HEARTBEAT"
sleep 1.2
exit "${STATUS:-0}"
""")

    def supervise(self, **updates):
        result = subprocess.run(["/usr/bin/bash", self.platform / "supervise"],
                                env={**self.env, **updates}, timeout=12,
                                capture_output=True, text=True)
        text = self.log.read_text()
        self.assertNotIn("PartOf", text)
        self.assertNotIn("unexpected", text)
        self.assertFalse((self.runtime / "gamescope-primary").exists())
        self.assertFalse((self.runtime / "wdeck/heartbeat").exists())
        return result.returncode, text

    def test_no_delegation_runs_once_and_releases(self):
        result, text = self.supervise(SCOPE="missing")
        self.assertEqual(result, 0, text)
        self.assertEqual(text.splitlines().count("core"), 1)
        self.assertLess(text.index("prepare"), text.index("core"))
        self.assertTrue(text.endswith("restore\n"))

    def test_no_fallback_after_scope_started(self):
        result, text = self.supervise(SCOPE="lost")
        self.assertNotEqual(result, 0)
        self.assertEqual(text.count("delegate "), 2)
        self.assertNotIn("core\n", text)
        self.assertTrue(text.endswith("restore\n"))

    def test_refuse_external_steam_before_controller(self):
        result, text = self.supervise(REFUSE="--check-login")
        self.assertNotEqual(result, 0)
        self.assertEqual(text, "--verify-inside\n--check-login\n")

    def test_no_implicit_desktop_transition(self):
        result, text = self.supervise(STATUS="90")
        self.assertNotEqual(result, 0)
        self.assertNotIn("action ", text)
        self.assertTrue(text.endswith("restore\n"))

    def test_verified_transition_checks_seat_after_update_guard(self):
        result, text = self.supervise(STATUS="92")
        self.assertEqual(result, 0)
        self.assertIn("restore\n--verify-seat\n--check-system-idle\n--verify-seat\n", text)
        self.assertTrue(text.endswith("action --no-ask-password reboot\n"))

    def test_lock_while_checking_updates_vetoes_the_transition(self):
        result, text = self.supervise(STATUS="91", REFUSE="late")
        self.assertEqual(result, 0)
        self.assertNotIn("action ", text)
        self.assertTrue(text.endswith("--check-system-idle\n--verify-seat\n"))

    def test_locked_session_drops_action(self):
        result, text = self.supervise(STATUS="91", REFUSE="--verify-seat")
        self.assertEqual(result, 0)
        self.assertNotIn("action ", text)
        self.assertTrue(text.endswith("--verify-seat\n"))


if __name__ == "__main__":
    if sys.argv[-1] in ("--child", "--compositor"):
        simulate()
    else:
        unittest.main()
