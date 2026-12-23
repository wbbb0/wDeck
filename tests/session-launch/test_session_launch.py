"""Tests the one-shot launcher in a temporary home and spare runtime directory."""
import hashlib
import os
from pathlib import Path
import shutil
import socket
import signal
import subprocess
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "platform/armada"


class SessionLaunch(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        base = Path(temp.name)
        self.home = base / "home"
        self.runtime = base / "runtime"
        self.release = self.home / ".local/share/wdeck/releases/fixture"
        self.scripts = self.release / "platform/armada"
        self.scripts.mkdir(parents=True)
        self.runtime.mkdir(mode=0o700)
        (self.release / "bin").mkdir()
        (base / "tools").mkdir()
        self.log = base / "events"
        self.reload_fails = base / "reload-fails"
        self.environment = {
            **os.environ, "HOME": str(self.home), "XDG_RUNTIME_DIR": str(self.runtime),
            "PATH": f"{base / 'tools'}:/usr/bin:/bin", "WDECK_FIXTURE_LOG": str(self.log),
            "WDECK_FIXTURE_RELOAD_FAILS": str(self.reload_fails),
            "WDECK_SESSION_ID": "c7", "WDECK_RELEASE_DIR": str(self.release),
            "DISPLAY": ":88", "GAMESCOPE_WAYLAND_DISPLAY": "fixture-wayland",
        }
        self.environment.pop("WDECK_OLED_HELPER", None)
        for name in ("arm", "enter", "entry", "supervise", "buttons.py"):
            shutil.copyfile(SCRIPTS / name, self.scripts / name)
        self.make_executable(base / "tools/systemctl", '''#!/usr/bin/bash
printf 'reload\n' >>"$WDECK_FIXTURE_LOG"
[[ "$*" == '--user daemon-reload' && ! -f "$WDECK_FIXTURE_RELOAD_FAILS" ]]
''')
        self.make_executable(self.release / "bin/wdeck-performance-recover", '''#!/usr/bin/bash
printf 'recover:%s:%s\n' "$1" "$2" >>"$WDECK_FIXTURE_LOG"
rm -- "$1"
''')
        self.make_executable(self.release / "bin/wdeck-session", "#!/usr/bin/bash\nexit 13\n")
        self.make_executable(self.scripts / "controller.py", "raise SystemExit(0)\n")
        source = self.scripts / "controller.py"
        (self.release / "SHA256SUMS").write_text(
            f"{hashlib.sha256(source.read_bytes()).hexdigest()}  platform/armada/controller.py\n"
        )
        self.drop_in = self.runtime / "systemd/user/gamescope-session-plus@steam.service.d/90-wdeck-once.conf"
        self.ticket = self.runtime / "wdeck/once"
        self.results = self.runtime / "wdeck/once-results"

    @staticmethod
    def make_executable(file, contents):
        file.write_text(contents, encoding="utf-8")
        file.chmod(0o700)

    def shell(self, source, body, *args, timeout=10):
        return subprocess.run(["/usr/bin/bash", "-c", 'source "$1"; shift\n' + body, "test",
                               str(source), *args], env=self.environment, capture_output=True,
                              text=True, timeout=timeout)

    def arm(self, action):
        return self.shell(self.scripts / "arm", '''
verify_vendor() { return 0; }
find_oled() { return 1; }
arm_main "$@"
''', action)

    def entry(self, token):
        return self.shell(self.scripts / "entry", '''
verify_vendor() { return 0; }
stock_fallback() { printf 'stock:%s\n' "$1"; exit 0; }
local_session() { printf 'c7\n'; }
prepare_vendor() {
    printf '%s\n' 'printf "launch:%s:%s\\n" "$WDECK_SESSION_ID" "$WDECK_SUPERVISOR"' >"$3/launcher"
    : >"$3/steam"
}
entry_main "$@"
''', token)

    def start_enter(self, hooks="", mode=()):
        body = r'''
source "$1"; shift
export PATH="$WDECK_FIXTURE_PATH"
verify_vendor() { return 0; }
find_oled() { return 1; }
check_seat() { active_seat=c7; }
check_idle() { steam_identity='123 456'; }
steam_process() { printf '%s\n' '123 456'; }
send_steam_exit() { printf 'shutdown\n' >>"$WDECK_FIXTURE_LOG"; }
''' + hooks + '\nmain "$@"\n'
        child = subprocess.Popen(
            ["/usr/bin/bash", "-c", body, "test", str(self.scripts / "enter"), *mode],
            env={**self.environment, "WDECK_FIXTURE_PATH": self.environment["PATH"]},
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        def reap():
            if child.poll() is None:
                child.kill()
            child.communicate()
        self.addCleanup(reap)
        return child

    def finish_enter(self, child, status):
        stdout, stderr = child.communicate(timeout=8)
        self.assertEqual(child.returncode, status, stdout + stderr)
        return stdout + stderr

    def wait_for(self, predicate):
        for _ in range(60):
            if predicate():
                return
            time.sleep(0.05)
        self.fail("timed out waiting for fixture state")

    def sent_shutdown(self):
        return self.log.exists() and "shutdown" in self.log.read_text().splitlines()

    def attempt(self):
        token = self.ticket.read_text().splitlines()[0]
        return token, hashlib.sha256(token.encode()).hexdigest()

    def supervisor(self, startup=2, stale=2):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as display:
            display.bind(str(self.runtime / "fixture-wayland"))
            return self.shell(self.scripts / "supervise", 'supervise_with_lock "$@"',
                              str(startup), str(stale), timeout=10)

    def assert_command(self, result, code=0):
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)

    def test_arm_cancel_and_duplicate_ticket(self):
        self.assert_command(self.arm("once"))
        token, entry, oled, mode, version = self.ticket.read_text().splitlines()
        identifier = hashlib.sha256(token.encode()).hexdigest()
        self.assertEqual(len(token), 32)
        self.assertEqual(entry, str(self.scripts / "entry"))
        self.assertEqual(oled, "")
        self.assertEqual((mode, version), ("once", "2"))
        self.assertIn(f'ExecStart=:/usr/bin/bash "{entry}" {identifier}', self.drop_in.read_text())
        self.assertNotIn(token, self.drop_in.read_text())
        self.assert_command(self.arm("once"), 1)
        self.assertEqual(self.ticket.read_text().splitlines()[0], token)
        self.assert_command(self.arm("cancel"))
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(self.ticket.exists())
        self.assertEqual(self.log.read_text().splitlines(), ["reload", "reload"])

    def test_foreign_override_preserved_and_failed_reload_unpublishes(self):
        self.assert_command(self.arm("once"))
        owned = self.drop_in.read_text()
        self.drop_in.write_text("[Service]\nEnvironment=FOREIGN=1\n")
        self.assert_command(self.arm("cancel"), 1)
        self.assertIn("FOREIGN=1", self.drop_in.read_text())
        self.assertTrue(self.ticket.exists())
        self.drop_in.write_text(owned)
        self.assert_command(self.arm("cancel"))
        self.reload_fails.touch()
        self.assert_command(self.arm("once"), 1)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())

    def test_entry_consumes_before_launch_and_uses_stock_without_ticket(self):
        self.assert_command(self.arm("once"))
        _, identifier = self.attempt()
        start = self.entry(identifier)
        self.assert_command(start)
        self.assertIn(f"launch:c7:{self.scripts / 'supervise'}", start.stdout)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(list((self.runtime / "wdeck").glob("session.*")))
        self.assertEqual((self.results / identifier).read_text(), "ended\n")
        retry = self.entry(identifier)
        self.assert_command(retry)
        self.assertIn("stock:", retry.stdout)

    def test_entry_removes_only_its_orphaned_override(self):
        self.assert_command(self.arm("once"))
        _, identifier = self.attempt()
        self.ticket.unlink()
        self.assertIn("stock:", self.entry("a" * 64).stdout)
        self.assertTrue(self.drop_in.exists())
        self.assertIn("stock:", self.entry(identifier).stdout)
        self.assertFalse(self.drop_in.exists())
        self.assertEqual((self.results / identifier).read_text(), "failed\n")

    def test_enter_rejects_unknown_candidates_without_control(self):
        for candidate in ('printf "%s\n%s\n" "$$" 1', 'printf "%s\n" "$$"'):
            with self.subTest(candidate=candidate):
                (self.home / ".local/share/Steam").mkdir(parents=True, exist_ok=True)
                fixture = Path(self.environment["PATH"].split(":", 1)[0]) / "systemctl"
                self.make_executable(fixture, '#!/bin/sh\nexit 0\n')
                hooks = f'''
unset -f check_idle steam_process
source "$WDECK_RELEASE_DIR/platform/armada/enter"
export PATH="$WDECK_FIXTURE_PATH"
check_seat() {{ active_seat=c7; }}
verify_vendor() {{ return 0; }}
pgrep() {{ {candidate}; }}
send_steam_exit() {{ printf 'shutdown\n' >>"$WDECK_FIXTURE_LOG"; }}
'''
                message = self.finish_enter(self.start_enter(hooks, mode=("--trial",)), 1)
                self.assertIn("请先回到原版", message)
                self.assertFalse(self.ticket.exists())
                self.assertFalse(self.sent_shutdown())

    def test_candidate_change_during_second_check_cancels_without_control(self):
        child = self.start_enter('''
check_idle() {
    if [[ -f "$XDG_RUNTIME_DIR/wdeck/once" ]]; then steam_identity='789 012'
    else steam_identity='123 456'; fi
}
''')
        self.assertIn("Steam 状态变化", self.finish_enter(child, 1))
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(self.sent_shutdown())

    def test_enter_signal_after_arm_before_ticket_read_removes_own_request(self):
        child = self.start_enter('''
eval "$(declare -f arm_once | sed '1s/arm_once/fixture_arm_once/')"
arm_once() {
    fixture_arm_once "$@" || return
    kill -TERM "$$"
}
''')
        self.finish_enter(child, 143)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(self.sent_shutdown())

    def test_enter_signal_interrupts_post_arm_verification(self):
        child = self.start_enter('''
confirm_idle() {
    printf 'second check\n' >>"$WDECK_FIXTURE_LOG"
    exec /usr/bin/sleep 20
}
''')
        self.wait_for(lambda: self.log.exists() and "second check" in self.log.read_text())
        child.send_signal(signal.SIGTERM)
        self.finish_enter(child, 143)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(self.sent_shutdown())

    def test_enter_sigint_during_wait_preserves_a_different_ticket(self):
        child = self.start_enter()
        self.wait_for(self.sent_shutdown)
        self.assert_command(self.arm("cancel"))
        self.assert_command(self.arm("trial"))
        contents = self.ticket.read_bytes()
        override = self.drop_in.read_bytes()
        if child.poll() is None:
            child.send_signal(signal.SIGINT)
        stdout, stderr = child.communicate(timeout=8)
        self.assertIn(child.returncode, (1, 130), stdout + stderr)
        self.assertEqual(self.ticket.read_bytes(), contents)
        self.assertEqual(self.drop_in.read_bytes(), override)

    def test_enter_sigint_during_wait_cancels_its_pending_ticket(self):
        child = self.start_enter()
        self.wait_for(self.sent_shutdown)
        child.send_signal(signal.SIGINT)
        self.finish_enter(child, 130)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())

    def test_cancelled_and_failed_requests_do_not_report_ready(self):
        started = self.start_enter()
        self.wait_for(self.sent_shutdown)
        self.assert_command(self.arm("cancel"))
        self.assertIn("已取消", self.finish_enter(started, 1))
        self.log.unlink()
        started = self.start_enter()
        self.wait_for(self.sent_shutdown)
        _, identifier = self.attempt()
        self.make_executable(self.release / "bin/fake-stock", "#!/usr/bin/bash\nexit 0\n")
        failed = self.shell(self.scripts / "entry", '''
verify_vendor() { return 1; }
stock_launcher="$WDECK_RELEASE_DIR/bin/fake-stock"
entry_main "$@"
''', identifier)
        self.assertIn("starting the original Steam session", failed.stderr)
        self.assertIn("未通过启动检查", self.finish_enter(started, 1))
        self.assertEqual((self.results / identifier).read_text(), "failed\n")

    def test_timeout_removes_own_pending_request(self):
        child = self.start_enter('''
eval "$(declare -f wait_for_request | sed '1s/wait_for_request/fixture_wait/')"
wait_for_request() { fixture_wait "$1" 2; }
''')
        self.assertIn("就绪超时", self.finish_enter(child, 1))
        self.assertTrue(self.sent_shutdown())
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())

    def test_enter_accepts_only_live_heartbeat_for_its_own_run(self):
        core = self.release / "bin/wdeck-session"
        shutil.copyfile("/usr/bin/sleep", core)
        core.chmod(0o700)
        stale = subprocess.Popen([str(core), "10"], env={
            **self.environment, "WDECK_RUN_DIR": str(self.runtime / "wdeck/session.Stale123"),
            "WDECK_MANAGED": "1",
        })
        self.addCleanup(lambda: (stale.terminate(), stale.wait(timeout=3)))
        child = self.start_enter(mode=("--trial",))
        self.wait_for(self.sent_shutdown)
        token, identifier = self.attempt()
        self.make_executable(self.release / "bin/fake-launcher", r'''#!/usr/bin/bash
set -euo pipefail
[[ "$WDECK_TRIAL" == 1 && "$WDECK_TIMING" == 1 ]]
while [[ ! -f "$XDG_RUNTIME_DIR/go" ]]; do sleep 0.05; done
WDECK_MANAGED=1 "$WDECK_RELEASE_DIR/bin/wdeck-session" 2 &
pid=$!
printf '%s 1\n' "$pid" >"$XDG_RUNTIME_DIR/wdeck/heartbeat"
wait "$pid"
''')
        entry = subprocess.Popen([
            "/usr/bin/bash", "-c", r'''
source "$1"; shift
verify_vendor() { return 0; }
local_session() { printf 'c7\n'; }
prepare_vendor() {
    cp -- "$WDECK_RELEASE_DIR/bin/fake-launcher" "$3/launcher"
    : >"$3/steam"
}
entry_main "$@"
''', "test", str(self.scripts / "entry"), identifier,
        ], env={**self.environment, "ticket_token": "inherited", "arm_owned_token": "inherited"},
           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        def reap():
            if entry.poll() is None:
                entry.kill()
            entry.communicate()
        self.addCleanup(reap)
        result = self.results / identifier
        self.wait_for(lambda: result.exists() and result.read_text().startswith("starting\n"))
        self.assertFalse(self.ticket.exists())
        heartbeat = self.runtime / "wdeck/heartbeat"
        heartbeat.write_text(f"{stale.pid} 10\n")
        time.sleep(0.65)
        self.assertIsNone(child.poll())
        (self.runtime / "go").touch()
        output = self.finish_enter(child, 0)
        self.assertIn("会话已就绪", output)
        self.assertNotIn(token, output)
        core_pid = heartbeat.read_text().split()[0]
        environ = Path(f"/proc/{core_pid}/environ").read_bytes().split(b"\0")
        self.assertFalse(any(token.encode() in value or identifier.encode() in value for value in environ))
        self.assertNotIn(b"ticket_token=inherited", environ)
        stdout, stderr = entry.communicate(timeout=5)
        self.assertEqual(entry.returncode, 0, stdout + stderr)

    def test_unsafe_runtime_paths_and_lock_are_rejected(self):
        (self.runtime / "wdeck").mkdir(mode=0o755)
        self.assert_command(self.arm("once"), 1)
        (self.runtime / "wdeck").chmod(0o700)
        (self.runtime / "wdeck/arm.lock").symlink_to(self.log)
        self.assert_command(self.arm("once"), 1)
        (self.runtime / "wdeck/arm.lock").unlink()
        alias = self.runtime.parent / "alias"
        alias.symlink_to(self.runtime, target_is_directory=True)
        self.environment["XDG_RUNTIME_DIR"] = str(alias)
        self.assert_command(self.arm("once"), 1)
        self.assertFalse(self.ticket.exists())
        self.environment["XDG_RUNTIME_DIR"] = str(self.runtime)
        (self.runtime / "systemd").mkdir(mode=0o755)
        (self.runtime / "systemd").chmod(0o777)
        self.assert_command(self.arm("once"), 1)
        self.assertFalse(self.ticket.exists())

    def test_local_session_uses_current_seat_instead_of_stale_manager_environment(self):
        self.environment["XDG_SESSION_ID"] = "old"
        fixture = Path(self.environment["PATH"].split(":", 1)[0]) / "loginctl"
        self.make_executable(fixture, '''#!/usr/bin/bash
case "$1 $2" in
    'show-seat seat0') printf 'c7\n';;
    'show-session c7') printf 'User=%s\nSeat=seat0\nRemote=no\nActive=yes\n' "$UID";;
    *) exit 1;;
esac
''')
        current = self.shell(self.scripts / "entry", "local_session")
        self.assert_command(current)
        self.assertEqual(current.stdout.strip(), "c7")

    def test_patches_verified_vendor_scripts_without_running_them(self):
        configured = os.environ.get("WDECK_VENDOR_FIXTURES")
        if configured is None:
            self.skipTest("set WDECK_VENDOR_FIXTURES to the read-only Armada launch scripts")
        vendor = Path(configured)
        run = self.runtime / "patch"
        run.mkdir()
        result = self.shell(self.scripts / "entry", '''
prepare_vendor "$1/gamescope-session-plus" "$1/steam" "$2" "$stock_launcher_hash" "$stock_session_hash"
/usr/bin/bash -n "$2/launcher"
/usr/bin/bash -n "$2/steam"
''', str(vendor), str(run))
        self.assert_command(result)
        main = (run / "launcher").read_text()
        steam = (run / "steam").read_text()
        self.assertNotIn("mangoapp\n\tdone", main)
        self.assertNotIn("steam_notif_daemon &", steam)
        self.assertNotIn("SteamAppData.vdf", steam)
        self.assertNotIn("kwriteconfig6", steam)
        self.assertIn('GAMESCOPE_MODE_SAVE_FILE="$WDECK_RUN_DIR/modes.cfg"', main)
        self.assertIn('/usr/bin/bash "$WDECK_SUPERVISOR"', main)
        self.assertIn("--lease-connector", main)
        digest = subprocess.check_output(["sha256sum", str(vendor / "steam")], text=True).split()[0]
        self.assertEqual(digest, "5769b231a7e51f831d8b0fffac288245741ac9c726cf52f707b54c3509de141c")

    def test_core_heartbeat_and_ordered_cleanup(self):
        self.make_executable(self.scripts / "controller.sh", '''
wdeck_prepare() { printf 'prepare\n' >>"$WDECK_FIXTURE_LOG"; }
wdeck_restore() { printf 'restore\n' >>"$WDECK_FIXTURE_LOG"; }
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
set -euo pipefail
[[ $# == 0 && "$WDECK_MANAGED:$WDECK_SESSION_ID:$WDECK_FPS_EXCLUSIVE:$WAYLAND_DISPLAY" == 1:c7:1:fixture-wayland ]]
for fd in /proc/$$/fd/*; do
    [[ $(readlink -- "$fd" 2>/dev/null || true) != "$XDG_RUNTIME_DIR/wdeck/session.lock" ]]
done
printf 'core\n' >>"$WDECK_FIXTURE_LOG"
printf '%s 1\n' "$$" >"$WDECK_HEARTBEAT.tmp"
mv -- "$WDECK_HEARTBEAT.tmp" "$WDECK_HEARTBEAT"
touch -- "$WDECK_PERF_JOURNAL"
sleep 1.5
''')
        self.assert_command(self.supervisor(stale=4))
        self.assertFalse((self.runtime / "wdeck/heartbeat").exists())
        self.assertEqual(self.log.read_text().splitlines(), ["prepare", "core",
                         f"recover:{self.runtime / 'wdeck/performance.json'}:--exclusive-fps", "restore"])

    def test_controller_watcher_is_reaped_before_stock_restore(self):
        self.make_executable(self.scripts / "controller.sh", '''
wdeck_prepare() { printf 'prepare\n' >>"$WDECK_FIXTURE_LOG"; }
wdeck_watch() {
    exec /usr/bin/python3 -I -B "$WDECK_RELEASE_DIR/platform/armada/fake-watch.py" "$1"
}
wdeck_restore() { printf 'restore\n' >>"$WDECK_FIXTURE_LOG"; }
''')
        self.make_executable(self.scripts / "fake-watch.py", r'''
import os
import signal
import sys
from pathlib import Path

assert os.getppid() == int(sys.argv[1])
log = Path(os.environ["WDECK_FIXTURE_LOG"])
lock = os.environ["XDG_RUNTIME_DIR"] + "/wdeck/session.lock"
for fd in Path("/proc/self/fd").iterdir():
    try:
        assert str(fd.readlink()) != lock
    except FileNotFoundError:
        pass
def stop(*args):
    with log.open("a") as output:
        output.write("watch stopped\n")
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
with log.open("a") as output:
    output.write("watch ready\n")
signal.pause()
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
set -euo pipefail
printf '%s 1\n' "$$" >"$WDECK_HEARTBEAT"
for attempt in {1..15}; do
    if grep -qx 'watch ready' "$WDECK_FIXTURE_LOG"; then
        sleep 1.2
        exit 0
    fi
    sleep 0.1
done
exit 12
''')
        self.assert_command(self.supervisor(startup=3, stale=4))
        self.assertEqual(self.log.read_text().splitlines(), ["prepare", "watch ready", "watch stopped", "restore"])

    def test_startup_timeout_requires_matching_pid_and_crash_code_is_preserved(self):
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
printf '1 55\n' >"$WDECK_HEARTBEAT"
exec /usr/bin/sleep 20
''')
        failed = self.supervisor(startup=1)
        self.assert_command(failed, 124)
        self.assertIn("did not signal readiness", failed.stderr)
        (self.runtime / "fixture-wayland").unlink()
        self.make_executable(self.release / "bin/wdeck-session", "#!/usr/bin/bash\nexit 13\n")
        self.assert_command(self.supervisor(), 13)

    def test_stale_counter_triggers_recovery(self):
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
printf '%s 1\n' "$$" >"$WDECK_HEARTBEAT"
exec /usr/bin/sleep 20
''')
        result = self.supervisor(stale=1)
        self.assert_command(result, 124)
        self.assertIn("session ready", result.stderr)
        self.assertIn("heartbeat expired", result.stderr)

    def test_oled_requires_usb_and_restores_only_its_own_protection(self):
        helper = self.release / "bin/pds-oled"
        self.make_executable(helper, '''#!/usr/bin/bash
if [[ "$1" == status ]]; then
    printf 'mode: inactive brightness: 42 actual: 42 DPMS: On guard: False saved: - USB: 1\n'
else
    printf 'oled:%s\n' "$*" >>"$WDECK_FIXTURE_LOG"
fi
''')
        self.environment["WDECK_OLED_HELPER"] = str(helper)
        self.assert_command(self.supervisor(), 13)
        self.assertEqual(self.log.read_text().splitlines(), ["oled:off ac", "oled:on"])
        self.assertFalse((self.runtime / "gamescope-primary").is_symlink())


if __name__ == "__main__":
    unittest.main(verbosity=2)
