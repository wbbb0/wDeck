"""Tests the one-shot launcher in a temporary home and spare runtime directory."""
import hashlib
import os
from pathlib import Path
import runpy
import shutil
import socket
import signal
import subprocess
import tempfile
import time
import unittest
from unittest import mock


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
            "WDECK_HAS_BOTTOM": "1", "DISPLAY": ":88", "GAMESCOPE_WAYLAND_DISPLAY": "fixture-wayland",
        }
        self.environment["XDG_CONFIG_HOME"] = str(self.home / ".config")
        self.environment.pop("WDECK_OLED_HELPER", None)
        self.environment.pop("WDECK_RUN_DIR", None)
        for name in ("arm", "enter", "entry", "startup", "supervise", "buttons.py", "handheld.py"):
            shutil.copyfile(SCRIPTS / name, self.scripts / name)
        self.make_executable(base / "tools/systemctl", '''#!/usr/bin/bash
printf 'reload\n' >>"$WDECK_FIXTURE_LOG"
[[ "$*" == '--user daemon-reload' && ! -f "$WDECK_FIXTURE_RELOAD_FAILS" ]]
''')
        self.make_executable(self.release / "bin/wdeck-performance-recover", '''#!/usr/bin/bash
printf 'recover:%s:%s\n' "$1" "$2" >>"$WDECK_FIXTURE_LOG"
rm -- "$1"
''')
        self.updating = self.runtime / "updating"
        self.make_executable(self.release / "bin/wdeck-session", r'''#!/usr/bin/bash
if [[ "$*" == --check-steam-idle ]]; then
    echo "core $DISPLAY" >>"$WDECK_FIXTURE_LOG"
    exit 0
fi
[[ "$*" == --check-system-idle ]] || exit 13
[[ -e "$XDG_RUNTIME_DIR/updating" ]] || exit 0
echo blocked >>"$WDECK_FIXTURE_LOG"
echo '系统正在更新' >&2
exit 1
''')
        self.make_executable(self.release / "bin/stock", '#!/usr/bin/bash\necho "stock:$1"\n')
        self.make_executable(self.scripts / "controller.py", "raise SystemExit(0)\n")
        source = self.scripts / "controller.py"
        (self.release / "SHA256SUMS").write_text(
            f"{hashlib.sha256(source.read_bytes()).hexdigest()}  platform/armada/controller.py\n"
        )
        # Launcher tests intentionally use shell stand-ins rather than a full
        # ELF release. The real verifier is covered by test_install/test_format.
        (self.scripts / "install-armada.py").write_text('''import subprocess, sys
assert sys.argv[1] == "--verify-tree" and len(sys.argv) == 3
raise SystemExit(subprocess.run(["/usr/bin/sha256sum", "--status", "--check", "SHA256SUMS"],
                                cwd=sys.argv[2]).returncode)
''')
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
arm_main "$@"
''', action)

    def entry(self, token, *, dual=True):
        return self.shell(self.scripts / "entry", '''
model=$2
verify_vendor() { panel_layout=$model; }
stock_launcher="$WDECK_RELEASE_DIR/bin/stock"
local_session() { printf 'c7\n'; }
prepare_vendor() {
    printf '%s\n' 'printf "launch:%s:%s\\n" "$WDECK_SESSION_ID" "$WDECK_SUPERVISOR"' >"$3/launcher"
    : >"$3/steam"
}
entry_main "$1"
''', token, "dual" if dual else "single")

    def start_enter(self, hooks="", mode=(), *, real_idle=False):
        body = r'''
source "$1"; shift
export PATH="$WDECK_FIXTURE_PATH"
verify_vendor() { return 0; }
check_seat() { active_seat=c7; }
plasma_owner() { [[ "$1" == c7 ]]; }
steam_process() { printf '%s\n' '123 456 :0'; }
send_steam_exit() { printf 'shutdown\n' >>"$WDECK_FIXTURE_LOG"; }
'''
        if not real_idle:
            body += "check_idle() { steam_identity='123 456 :0'; }\n"
        body += hooks + '\nmain "$@"\n'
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

    def prepare_policy(self):
        root = self.release.parents[1]
        self.boot = root / "last-startup-boot"
        (root / "current").symlink_to(self.release)
        (self.scripts / "controller.sh").touch()
        self.policy = self.home / ".config/systemd/user" / self.drop_in.parent.name / "80-wdeck-startup.conf"

    def startup(self, action, *, dual=True):
        return self.shell(self.scripts / "arm", '''
source "$WDECK_RELEASE_DIR/platform/armada/startup"
verify_vendor() { panel_layout=$model; }
model=$2
startup_main "$1"
''', action, "dual" if dual else "single")

    def new_boot(self):
        self.boot.write_text("00000000-0000-0000-0000-000000000000\n")

    def test_single_panel_default_follows_the_same_boot_policy(self):
        self.prepare_policy()
        self.assert_command(self.startup("wdeck", dual=False))
        self.assertEqual(self.startup("status", dual=False).stdout, "wdeck\n")
        self.assertIn("stock:steam", self.entry("default", dual=False).stdout)
        self.new_boot()
        self.assertIn("launch:c7:", self.entry("default", dual=False).stdout)
        self.assertIn("stock:steam", self.entry("default", dual=False).stdout)
        self.assert_command(self.startup("steam", dual=False))
        self.assertFalse(self.policy.exists())

    def test_persistent_policy_survives_release_changes(self):
        self.prepare_policy()
        self.assert_command(self.startup("wdeck"))
        current = self.policy.read_bytes()
        # Keep new preferences readable by the original fallback entry.
        self.assertEqual(hashlib.sha256(current).hexdigest(),
                         "f35cacb09b69ee096de0f08a57caee11b69a7744780280e36d4217b4e75ff0e6")
        alternate = current.replace(b'(cd -- "$d" && timeout 12 sha256sum --status --check SHA256SUMS)',
                                    b'timeout 12 /usr/bin/python3 -IB "$d/platform/armada/install-armada.py" --verify-tree "$d"')
        self.assertEqual(hashlib.sha256(alternate).hexdigest(),
                         "69a490e6fb8e33662a5c69df2bb73085b427670f59aee146aa2c7adccdd5ee5b")
        for policy in (current, alternate):
            self.policy.write_bytes(policy)
            self.assertEqual(self.startup("status").stdout, "wdeck\n")
            self.assert_command(self.startup("wdeck"))
            self.assertEqual(self.policy.read_bytes(), policy)
            self.new_boot()
            self.assertIn("launch:c7:", self.entry("default").stdout)
            self.assertIn("stock:steam", self.entry("default").stdout)
            self.policy.write_bytes(policy + b"\n")
            self.assert_command(self.startup("status"), 1)
            self.assert_command(self.startup("steam"), 1)
            self.assertEqual(self.policy.read_bytes(), policy + b"\n")
        self.policy.write_bytes(alternate)
        self.assert_command(self.startup("steam"))
        self.assertFalse(self.policy.exists())

    def test_default_and_return_to_steam_once_per_boot(self):
        self.prepare_policy()
        self.assertEqual(self.startup("status").stdout, "steam\n")
        self.assert_command(self.startup("wdeck"))
        self.assertEqual(self.startup("status").stdout, "wdeck\n")
        self.assertIn("ExecStart=:/usr/bin/bash", self.policy.read_text())
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.new_boot()
        launched = self.entry("default")
        self.assert_command(launched)
        self.assertIn("launch:c7:", launched.stdout)
        shutil.rmtree(self.runtime)
        self.runtime.mkdir(mode=0o700)
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.assertTrue(self.policy.exists())
        self.updating.touch()
        self.assert_command(self.startup("steam", dual=False))
        self.assertFalse(self.policy.exists())
        self.assertIn("stock:steam", self.entry("default").stdout)

    def test_default_yields_to_manual_entry_and_never_retries_failed_boot(self):
        self.prepare_policy()
        self.assert_command(self.startup("wdeck"))
        self.new_boot()
        self.assert_command(self.arm("trial"))
        _, identifier = self.attempt()
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.assertIn("launch:c7:", self.entry(identifier).stdout)
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.new_boot()
        self.updating.touch()
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.updating.unlink()
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.assert_command(self.arm("once"))
        self.assert_command(self.arm("cancel"))
        self.new_boot()
        self.assertIn("launch:c7:", self.entry("default").stdout)
        self.new_boot()
        (self.scripts / "controller.py").write_text("raise SystemExit(1)\n")
        self.assertIn("stock:steam", self.entry("default").stdout)

    def test_default_rechecks_updater_after_controller_probe(self):
        self.prepare_policy()
        self.assert_command(self.startup("wdeck"))
        self.new_boot()
        (self.scripts / "controller.py").write_text(
            "import pathlib,os\n(pathlib.Path(os.environ['XDG_RUNTIME_DIR']) / 'updating').touch()\n"
        )
        source = self.scripts / "controller.py"
        (self.release / "SHA256SUMS").write_text(
            f"{hashlib.sha256(source.read_bytes()).hexdigest()}  platform/armada/controller.py\n"
        )
        self.assertIn("stock:steam", self.entry("default").stdout)
        self.assertTrue(self.updating.exists())

    def test_default_rollback_foreign_override_and_no_missing_release_loop(self):
        self.prepare_policy()
        self.reload_fails.touch()
        self.assert_command(self.startup("wdeck"), 1)
        self.assertFalse(self.policy.exists())
        self.reload_fails.unlink()
        self.assert_command(self.startup("wdeck"))
        self.reload_fails.touch()
        self.assert_command(self.startup("steam"), 1)
        self.assertEqual(self.startup("status").stdout, "wdeck\n")
        self.reload_fails.unlink()
        command = self.policy.read_text().split(" -c '", 1)[1].rstrip().removesuffix("'")
        command = command.replace("/usr/share/gamescope-session-plus/gamescope-session-plus",
                                  str(self.release / "bin/stock"))
        for broken in (self.release / "SHA256SUMS", self.scripts / "startup"):
            self.new_boot()
            saved = broken.read_bytes()
            broken.unlink()
            result = subprocess.run(["/usr/bin/bash", "-c", command], env=self.environment,
                                    capture_output=True, text=True, timeout=8)
            self.assert_command(result)
            self.assertEqual(result.stdout.strip(), "stock:steam")
            broken.write_bytes(saved)
            self.assertIn("stock:steam", self.entry("default").stdout)
        self.policy.write_text("[Service]\nEnvironment=FOREIGN=1\n")
        for action in ("wdeck", "steam", "status"):
            self.assert_command(self.startup(action), 1)
            self.assertIn("FOREIGN=1", self.policy.read_text())
        self.policy.unlink()
        self.policy.symlink_to(self.log)
        self.assert_command(self.startup("steam"), 1)
        self.assertTrue(self.policy.is_symlink())

    def test_update_blocks_arming_but_never_cancel(self):
        self.updating.touch()
        result = self.arm("once")
        self.assert_command(result, 1)
        self.assertIn("系统正在更新", result.stderr)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.updating.unlink()
        self.assert_command(self.arm("trial"))
        _, identifier = self.attempt()
        self.updating.touch()
        self.assert_command(self.arm("cancel"))
        self.assertEqual((self.results / identifier).read_text(), "cancelled\n")
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertEqual(self.log.read_text().splitlines(), ["blocked", "reload", "reload"])

    def test_failed_or_stalled_update_probe_cannot_arm(self):
        for action in ("exit 2", "exec /usr/bin/sleep 20"):
            with self.subTest(action=action):
                self.make_executable(self.release / "bin/wdeck-session",
                                     "#!/usr/bin/bash\n" + action + "\n")
                result = self.arm("once")
                self.assert_command(result, 1)
                self.assertIn("无法确认更新状态", result.stderr)
                self.assertFalse(self.ticket.exists())
                self.assertFalse(self.drop_in.exists())

    def test_update_after_claim_restores_stock_and_fails_receipt(self):
        self.assert_command(self.arm("once"))
        _, identifier = self.attempt()
        self.updating.touch()
        result = self.entry(identifier)
        self.assert_command(result)
        self.assertEqual(result.stdout.strip(), "stock:steam")
        self.assertEqual((self.results / identifier).read_text(), "failed\n")
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(list((self.runtime / "wdeck").glob("session.*")))
        self.assertEqual(self.log.read_text().splitlines(), ["reload", "reload", "blocked"])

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

    def test_steam_display_accepts_only_one_complete_local_display(self):
        path = self.runtime / "environ"
        def parse(data):
            path.write_bytes(data)
            return self.shell(self.scripts / "enter", 'steam_display "$1"', str(path))

        for value in (b":0", b":1", b":12345"):
            result = parse(b"OTHER=private\0DISPLAY=" + value + b"\0BINARY=\xff\0")
            self.assert_command(result)
            self.assertEqual(result.stdout, value.decode("ascii") + "\n")
            self.assertEqual(result.stderr, "")
        for data in (b"", b"XDISPLAY=:0\0", b"OTHER=private\nDISPLAY=:0\0", b"DISPLAY=\0",
                     b"DISPLAY=:1", b"DISPLAY=:1\0OTHER=truncated", b"DISPLAY=:1\n\0",
                     b"DISPLAY=host:0\0", b"DISPLAY=:1.0\0", b"DISPLAY=:123456\0",
                     b"DISPLAY=:1;echo private\0", b"DISPLAY=:\xff\0", b"DISPLAY=:\xd9\xa1\0",
                     b"DISPLAY=:1\0DISPLAY=:1\0", b"DISPLAY=:1\0DISPLAY=bad\0",
                     b"DISPLAY=bad\0DISPLAY=:1\0", b"DISPLAY=:0\0" + b"\0" * (1024 * 1024)):
            with self.subTest(size=len(data), prefix=data[:32]):
                result = parse(data)
                self.assert_command(result, 1)
                self.assertEqual((result.stdout, result.stderr), ("", ""))

    def run_display_check(self, display, change=0, fail=0, scan=1, status=1):
        tools = Path(self.environment["PATH"].split(":", 1)[0])
        self.make_executable(tools / "xprop", r'''#!/usr/bin/bash
[[ "$*" == "-root GAMESCOPE_FOCUSABLE_APPS" ]] || exit 1
echo "xprop $DISPLAY" >>"$WDECK_FIXTURE_LOG"
echo 'GAMESCOPE_FOCUSABLE_APPS(CARDINAL) = 769'
''')
        # Each identity read runs in a command substitution, including the
        # reads in the two interruptible subprocesses. Share a file counter.
        self.environment.update(STEAM_DISPLAY=display, CHANGE_AT=str(change),
                                FAIL_AT=str(fail), GAME_SCAN=str(scan))
        counter = self.runtime / "identity-reads"
        counter.write_text("0\n")
        self.log.write_text("")
        hooks = r'''
pgrep() { return "$GAME_SCAN"; }
steam_process() {
    local reads path="$XDG_RUNTIME_DIR/identity-reads" display="$STEAM_DISPLAY"
    read -r reads <"$path" || return 1
    reads=$((reads + 1))
    echo "$reads" >"$path"
    if (( CHANGE_AT && reads >= CHANGE_AT )); then display=:0; fi
    printf '123 456 %s\n' "$display"
    [[ "$reads" != "$FAIL_AT" ]]
}
send_steam_exit() { echo "shutdown $DISPLAY" >>"$WDECK_FIXTURE_LOG"; }
wait_for_request() { echo "caller $DISPLAY" >>"$WDECK_FIXTURE_LOG"; }
'''
        self.finish_enter(self.start_enter(hooks, real_idle=True), status)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        return int(counter.read_text()), self.log.read_text().splitlines()

    def test_both_idle_checks_and_shutdown_use_the_verified_steam_display(self):
        for display in (":0", ":1"):
            with self.subTest(display=display):
                reads, log = self.run_display_check(display, status=0)
                self.assertEqual(reads, 5)
                checks = [f"xprop {display}", f"core {display}"]
                self.assertEqual(log, checks + ["reload"] + checks +
                                 [f"shutdown {display}", "caller :88", "reload"])

    def test_changed_display_or_failed_identity_read_never_exits_steam(self):
        for change, fail, expected in [(2, 0, 2), (3, 0, 4), (4, 0, 4), (5, 0, 5), (0, 5, 5)]:
            with self.subTest(change=change, fail=fail):
                before = set(self.results.glob("*"))
                reads, log = self.run_display_check(":1", change=change, fail=fail)
                self.assertEqual(reads, expected)
                self.assertFalse(any(event.startswith("shutdown") for event in log))
                self.assertEqual([e for e in log if e.startswith("xprop")],
                                 ["xprop :1"] + ([] if change == 2 else
                                    ["xprop :0" if change == 3 else "xprop :1"]))
                receipts = set(self.results.glob("*")) - before
                self.assertEqual([r.read_text() for r in receipts],
                                 [] if change == 2 else ["cancelled\n"])

    def test_game_scan_requires_explicit_no_match(self):
        for status in (0, 2, 3):
            with self.subTest(status=status):
                self.assertEqual(self.run_display_check(":1", scan=status), (1, []))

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

    def plasma_fixture(self):
        tools = Path(self.environment["PATH"].split(":", 1)[0])
        self.make_executable(tools / "loginctl", '''#!/usr/bin/bash
printf 'Desktop=KDE\nType=wayland\nLockedHint=no\n'
''')
        self.make_executable(tools / "pgrep", "#!/usr/bin/bash\nexit 1\n")
        self.make_executable(tools / "systemctl", '''#!/usr/bin/bash
case "$*" in
    '--user show gamescope-session-plus@steam.service -p ActiveState --value') echo inactive ;;
    '--user is-active --quiet plasma-workspace.target'|'--user daemon-reload') exit 0 ;;
    *) exit 1 ;;
esac
''')
        return tools

    def test_plasma_preflight_rejects_wrong_session_or_running_game(self):
        tools = self.plasma_fixture()
        hooks = "switch_from_plasma() { exit 9; }"
        self.finish_enter(self.start_enter(hooks, ("--check-desktop",)), 0)
        for args, extra in [(("--from-plasma","old"),""),
                            (("--from-plasma","c7"),"ARMADA_PLASMA_NESTED=123"),
                            (("--check-desktop",),"ARMADA_PLASMA_NESTED=123")]:
            self.finish_enter(self.start_enter(hooks + "\n" + extra, args), 1)
            self.assertFalse(self.ticket.exists())
        for status in (0,2):
            self.make_executable(tools/"pgrep", f"#!/usr/bin/bash\nexit {status}\n")
            self.finish_enter(self.start_enter(hooks, ("--from-plasma","c7")), 1)
        self.make_executable(tools / "pgrep", "#!/usr/bin/bash\nexit 1\n")
        self.make_executable(tools / "loginctl", "#!/usr/bin/bash\necho Desktop=gamescope\necho Type=wayland\n")
        self.finish_enter(self.start_enter(hooks, ("--check-desktop",)), 1)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.sent_shutdown())

    def test_update_during_controller_check_blocks_every_preflight(self):
        tools = self.plasma_fixture()
        self.make_executable(tools / "kdialog", '#!/usr/bin/bash\necho "$3" >>"$WDECK_FIXTURE_LOG"\n')
        hooks = r'''
check_controller() { touch "$XDG_RUNTIME_DIR/updating"; }
arm_once() { echo unexpected-arm >>"$WDECK_FIXTURE_LOG"; return 1; }
switch_from_plasma() { echo unexpected-switch >>"$WDECK_FIXTURE_LOG"; return 1; }
systemd-run() { echo unexpected-service >>"$WDECK_FIXTURE_LOG"; return 1; }
'''
        for mode in ((), ("--check",), ("--trial",), ("--check-desktop",),
                     ("--from-plasma", "c7"), ("--desktop",)):
            with self.subTest(mode=mode):
                self.updating.unlink(missing_ok=True)
                self.log.write_text("")
                message = self.finish_enter(self.start_enter(hooks, mode), 1)
                self.assertIn("系统正在更新", message)
                self.assertFalse(self.ticket.exists())
                self.assertFalse(self.drop_in.exists())
                expected = ["blocked", "--sorry"] if mode == ("--desktop",) else ["blocked"]
                self.assertEqual(self.log.read_text().splitlines(), expected)

    def test_update_after_arming_revokes_both_requests_before_exit(self):
        self.plasma_fixture()
        hooks = r'''
steam_process() { touch "$XDG_RUNTIME_DIR/updating"; echo '123 456 :0'; }
plasma_idle() {
    if [[ -f "$XDG_RUNTIME_DIR/wdeck/once" ]]; then touch "$XDG_RUNTIME_DIR/updating"; fi
}
switch_from_plasma() { echo unexpected-switch >>"$WDECK_FIXTURE_LOG"; return 1; }
'''
        for mode in ((), ("--from-plasma", "c7")):
            with self.subTest(mode=mode):
                self.updating.unlink(missing_ok=True)
                self.log.write_text("")
                before = set(self.results.glob("*"))
                message = self.finish_enter(self.start_enter(hooks, mode), 1)
                self.assertIn("系统正在更新", message)
                self.assertEqual(self.log.read_text().splitlines(), ["blocked"])
                receipt, = set(self.results.glob("*")) - before
                self.assertEqual(receipt.read_text(), "cancelled\n")
                self.assertFalse(self.ticket.exists())
                self.assertFalse(self.drop_in.exists())

    def test_desktop_rejects_controller_failure_before_logout_or_ticket(self):
        tools = self.plasma_fixture()
        self.make_executable(tools / "kdialog", "#!/usr/bin/bash\necho \"$3\" >>\"$WDECK_FIXTURE_LOG\"\n")
        source = self.scripts / "controller.py"
        source.write_text("raise SystemExit(1)\n")
        (self.release / "SHA256SUMS").write_text(
            f"{hashlib.sha256(source.read_bytes()).hexdigest()}  platform/armada/controller.py\n"
        )
        for mode in (("--check-desktop",), ("--from-plasma", "c7"), ("--desktop",)):
            hooks = r'''
switch_from_plasma() { echo unexpected >>"$WDECK_FIXTURE_LOG"; }
systemd-run() { echo unexpected >>"$WDECK_FIXTURE_LOG"; }
'''
            self.finish_enter(self.start_enter(hooks, mode), 1)
            self.assertFalse(self.ticket.exists())
            self.assertFalse(self.drop_in.exists())
        self.assertEqual(self.log.read_text().splitlines(), ["--sorry"])

    def test_anonymous_plasma_requires_unlocked_login_and_matching_compositor(self):
        tools = self.plasma_fixture()
        for desktop, locked, owner, expected in [
            ("", "no", 0, 0), ("", "no", 1, 1), ("", "yes", 0, 1),
            ("gamescope", "no", 0, 1), ("KDE", "no", 1, 1),
        ]:
            self.make_executable(tools / "loginctl",
                f"#!/usr/bin/bash\nprintf 'Desktop={desktop}\\nType=wayland\\nLockedHint={locked}\\n'\n")
            hook = f"plasma_owner() {{ return {owner}; }}"
            self.finish_enter(self.start_enter(hook, ("--check-desktop",)), expected)
        self.assertFalse(self.ticket.exists())

    def test_desktop_shortcut_confirms_before_starting_a_detached_service(self):
        tools = self.plasma_fixture()
        self.make_executable(tools / "kdialog", r'''#!/usr/bin/bash
printf 'prompt %s\n' "$*" >>"$WDECK_FIXTURE_LOG"
exit "${ANSWER:-1}"
''')
        self.make_executable(tools / "systemd-run", r'''#!/usr/bin/bash
printf 'service %s\n' "$*" >>"$WDECK_FIXTURE_LOG"
exit "${SERVICE_STATUS:-0}"
''')
        self.finish_enter(self.start_enter("", ("--desktop",)), 0)
        self.assertEqual(len(self.log.read_text().splitlines()), 1)
        self.assertIn("--yesno", self.log.read_text())
        self.finish_enter(self.start_enter("export ANSWER=0", ("--desktop",)), 0)
        last = self.log.read_text().splitlines()[-1]
        self.assertIn("service --user --collect --quiet --wait --unit=wdeck-desktop-entry", last)
        self.assertTrue(last.endswith(f"{self.scripts}/enter --from-plasma c7"))
        self.finish_enter(self.start_enter("export ANSWER=0 SERVICE_STATUS=1", ("--desktop",)), 1)
        self.assertIn("--error", self.log.read_text().splitlines()[-1])
        self.assertFalse(self.ticket.exists())

    def test_desktop_switch_failure_or_changed_ownership_revokes_ticket(self):
        self.plasma_fixture()
        hooks = r'''
switch_from_plasma() {
    printf 'desktop request\n' >>"$WDECK_FIXTURE_LOG"
    return 1
}
'''
        self.finish_enter(self.start_enter(hooks, ("--from-plasma","c7")), 1)
        self.assertEqual(self.log.read_text().splitlines(), ["desktop request"])
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        hooks += 'plasma_idle() { [[ ! -e "$XDG_RUNTIME_DIR/wdeck/once" ]]; }\n'
        self.finish_enter(self.start_enter(hooks, ("--from-plasma","c7")), 1)
        self.assertEqual(self.log.read_text().splitlines(), ["desktop request"])
        self.assertFalse(self.drop_in.exists())

    def test_standalone_desktop_arms_a_normal_login_only_and_waits_for_receipt(self):
        self.plasma_fixture()
        hooks = r'''
switch_from_plasma() { printf 'desktop request\n' >>"$WDECK_FIXTURE_LOG"; }
'''
        started = self.start_enter(hooks, ("--from-plasma","c7"))
        self.wait_for(lambda: self.log.exists() and "desktop request" in self.log.read_text())
        self.assertEqual(self.ticket.read_text().splitlines()[3:], ["once","2"])
        self.assertFalse(self.sent_shutdown())
        self.assert_command(self.arm("cancel"))
        self.assertIn("已取消", self.finish_enter(started, 1))
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())

    def test_candidate_change_during_second_check_cancels_without_control(self):
        child = self.start_enter('''
check_idle() {
    if [[ -f "$XDG_RUNTIME_DIR/wdeck/once" ]]; then steam_identity='789 012 :0'
    else steam_identity='123 456 :0'; fi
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
        # Keep a real executable at the checked /proc/<pid>/exe path.
        child = self.start_enter("check_system_idle() { return 0; }", mode=("--trial",))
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
check_system_idle() { return 0; }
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
        # Explicit mode also exercises the refusal under a private caller umask.
        (self.runtime / "wdeck").mkdir()
        (self.runtime / "wdeck").chmod(0o755)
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

    def test_enter_and_entry_require_current_unlocked_seat_despite_stale_environment(self):
        self.environment["XDG_SESSION_ID"] = "old"
        self.environment["WDECK_FIXTURE_PATH"] = self.environment["PATH"]
        fixture = Path(self.environment["PATH"].split(":", 1)[0]) / "loginctl"
        self.make_executable(fixture, r'''#!/usr/bin/bash
case "$1 $2" in
    'show-seat seat0') printf 'c7\n';;
    'show-session c7')
        [[ "$*" == *LockedHint* ]] || exit 1
        printf 'User=%s\nSeat=seat0\nRemote=no\nActive=yes\n%s\n' "$UID" "$LOCK_STATUS";;
    *) exit 1;;
esac
''')
        for script, body in [("entry", "local_session"), ("enter", 'check_seat && echo "$active_seat"')]:
            for locked in ("LockedHint=no", "LockedHint=yes", "", "LockedHint=no\nLockedHint=yes"):
                with self.subTest(script=script, locked=locked):
                    self.environment["LOCK_STATUS"] = locked
                    current = self.shell(self.scripts / script, 'export PATH="$WDECK_FIXTURE_PATH"\n' + body)
                    allowed = locked == "LockedHint=no"
                    self.assert_command(current, 0 if allowed else 1)
                    self.assertEqual(current.stdout.strip(), "c7" if allowed else "")

    def test_handheld_board_and_name_must_match(self):
        import runpy
        api = runpy.run_path(str(self.scripts / "handheld.py"))
        dt = self.runtime / "dt"
        dt.mkdir()
        for board in api["SUPPORTED"]:
            (dt / "model").write_bytes(board.name.encode() + b"\0")
            (dt / "compatible").write_bytes(board.compatible.encode() + b"\0qcom,other\0")
            self.assertEqual(api["detect"](dt), board)
            (dt / "compatible").write_bytes(b"unknown\0" + board.compatible.encode() + b"\0")
            with self.assertRaises(RuntimeError):
                api["detect"](dt)

    def test_patches_verified_vendor_scripts_without_running_them(self):
        old = os.environ.get("WDECK_VENDOR_FIXTURES")
        new = os.environ.get("WDECK_VENDOR_FIXTURES_BETA")
        if not old and not new:
            self.skipTest("provide the stock Armada scripts for either reviewed build")
        for vendor in filter(None, (old, new)):
            for layout in ("single", "dual"):
                with self.subTest(vendor=vendor, layout=layout):
                    self.check_patches(Path(vendor), layout)
        if old and new:
            for a, b in ((old, new), (new, old)):
                self.assertNotEqual(self.shell(self.scripts / "entry", '''
armada_dir="$WDECK_RELEASE_DIR/platform/armada"
stock_launcher="$1/gamescope-session-plus"
stock_session="$2/steam"
verify_vendor
''', a, b).returncode, 0)

    def check_patches(self, vendor, layout):
        self.make_executable(self.scripts / "handheld.py", f'print("{layout}")\n')
        run = Path(tempfile.mkdtemp(dir=self.runtime))
        result = self.shell(self.scripts / "entry", '''
armada_dir="$WDECK_RELEASE_DIR/platform/armada"
stock_launcher="$1/gamescope-session-plus"
stock_session="$1/steam"
verify_vendor
prepare_vendor "$stock_launcher" "$stock_session" "$2" "$stock_launcher_hash" "$stock_session_hash" "$panel_layout"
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
        self.assertNotIn("gamescope-environment", steam)
        self.assertIn("unset GAMESCOPE_COMPANION_WAIT_FOR_LOCK\n$GAMESCOPECMD &", main)
        self.assertLess(main.index("export FADE_OUT_DURATION_MS=0"),
                        main.index("--fade-out-duration $FADE_OUT_DURATION_MS"))
        self.assertIn(f"export WDECK_HAS_BOTTOM={int(layout == 'dual')}", main)
        self.assertEqual("unset ARMADA_SECONDARY_CONNECTOR ARMADA_SECONDARY_TOUCHSCREEN" in main,
                         layout == "single")
        self.assertLess(main.index("export WDECK_HAS_BOTTOM"), main.index("LEASE_CONNECTOR_OPTION="))
        self.assertLess(main.index('"/.config/environment.d/'), main.index("export WDECK_HAS_BOTTOM"))

    def test_generated_launcher_leaves_gamescope_to_an_accepted_desktop_switch(self):
        # Exercise the generated launcher even without copies of the vendor scripts.
        launcher = self.runtime / "stock-launcher"
        launcher.write_text(r'''export GAMESCOPE_MODE_SAVE_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/gamescope/modes.cfg"
export GAMESCOPE_PATCHED_EDID_FILE="${XDG_CONFIG_HOME:-$HOME/.config}/gamescope/edid.bin"
for i in ${CLIENT_CONFIG_DIR_USR}/${CLIENT} ${CLIENT_CONFIG_DIR_ETC}/${CLIENT} ${CLIENT_CONFIG_DIR_LOCAL}/${CLIENT}; do
	[[ -f "${i}" ]] && . "${i}"
done
# Setup socket for gamescope
short_session_tracker_file="/tmp/chimeraos-short-session-tracker"
GAMESCOPECMD=:
$GAMESCOPECMD &
gamescope_pid=fixture
post_client_shutdown() { echo shutdown; }
kill() { echo "kill $*"; }
# If we have mangoapp binary start it
# Handle Galileo Mura Correction
# For compatibility with older user configuration overrides
exit 111
if [[ "$SECONDS" -lt "$short_session_duration" ]]; then
    :
fi
post_client_shutdown
kill $gamescope_pid
# Catch reboot and powerof sentinels here
# Wait for gamescope or the sleep
''')
        steam = self.runtime / "stock-steam"
        steam.write_text('''function short_session_recover {
# Show VRR controls in Steam
# Set up first time bootstrap status
# Support for gamescope tearing
export QT_IM_MODULE=steam
export GTK_IM_MODULE=Steam
if command -v kwriteconfig6 >/dev/null; then
export GAMESCOPE_FALLBACK_APPID=0
CLIENTCMD='/usr/libexec/armada/launch-steam -gamepadui'
# If we have steam_notif_daemon binary start it
if command -v steam_notif_daemon > /dev/null; then
    steam_notif_daemon &
fi
''')
        digests = [hashlib.sha256(path.read_bytes()).hexdigest() for path in (launcher, steam)]
        self.assert_command(self.shell(self.scripts / "entry", 'prepare_vendor "$@"',
                                       str(launcher), str(steam), str(self.runtime), *digests, "single"))
        stub = self.runtime / "supervisor"
        stub.write_text('echo supervisor\nexit "$STATUS"\n')
        for status in (90, 0, 1, 91, 92, 93, 143):
            with self.subTest(status=status):
                result = subprocess.run(
                    ["/usr/bin/bash", str(self.runtime / "launcher")],
                    env={**self.environment, "WDECK_RUN_DIR": str(self.runtime),
                         "WDECK_PATCHED_STEAM": str(self.runtime / "steam"),
                         "WDECK_SUPERVISOR": str(stub), "STATUS": str(status)},
                    capture_output=True, text=True, timeout=5)
                self.assert_command(result)
                tail = [] if status == 90 else ["shutdown", "kill fixture"]
                self.assertEqual(result.stdout.splitlines(), ["supervisor", *tail])

    def test_core_heartbeat_and_ordered_cleanup(self):
        self.make_executable(self.scripts / "controller.sh", '''
wdeck_prepare() { printf 'prepare\n' >>"$WDECK_FIXTURE_LOG"; }
wdeck_restore() { printf 'restore\n' >>"$WDECK_FIXTURE_LOG"; }
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
set -euo pipefail
[[ $# == 0 && "$WDECK_PLATFORM:$WDECK_MANAGED:$WDECK_SESSION_ID:$WDECK_FPS_EXCLUSIVE:$WAYLAND_DISPLAY" == armada-aarch64:1:c7:1:fixture-wayland ]]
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

    def test_supervisor_checks_active_seat_and_restores_before_system_action(self):
        # The fixtures override every OS action and never invoke loginctl or systemctl.
        controller = self.scripts / "controller.sh"
        self.make_executable(controller, r'''
wdeck_prepare() { echo prepare >>"$WDECK_FIXTURE_LOG"; }
wdeck_restore() { echo restore >>"$WDECK_FIXTURE_LOG"; return "$RESTORE"; }
owns_current_seat() { echo seat >>"$WDECK_FIXTURE_LOG"; return "$SEAT"; }
issue_system_action() {
    [[ ! -L "$XDG_RUNTIME_DIR/gamescope-primary" && ! -e "$WDECK_HEARTBEAT" ]] || return 1
    echo "action $1" >>"$WDECK_FIXTURE_LOG"
}
''')
        self.make_executable(self.release / "bin/wdeck-session", r'''#!/usr/bin/bash
if [[ "$*" == --check-system-idle ]]; then
    echo probe >>"$WDECK_FIXTURE_LOG"
    exit "$PROBE"
fi
printf '%s 1\n' "${READY_PID:-$$}" >"$WDECK_HEARTBEAT"
exit "$STATUS"
''')
        for status, restore, seat, pid, probe, code, expected in [
            (90, 0, 0, "", 0, 90, ["seat", "probe", "action 90"]),
            (90, 0, 0, "1", 0, 1, []),
            (91, 0, 0, "", 0, 0, ["seat", "probe", "action 91"]),
            (92, 0, 0, "", 0, 0, ["seat", "probe", "action 92"]),
            (90, 0, 0, "", 1, 0, ["seat", "probe"]),
            (91, 0, 0, "", 2, 0, ["seat", "probe"]),
            (92, 0, 0, "", 1, 0, ["seat", "probe"]),
            (90, 1, 0, "", 0, 0, []),
            (91, 0, 1, "", 0, 0, ["seat"]),
            (92, 0, 0, "1", 0, 1, []),
            (93, 0, 0, "", 0, 93, []),
        ]:
            self.log.write_text("")
            self.environment.update(RESTORE=str(restore), SEAT=str(seat), STATUS=str(status),
                                    READY_PID=pid, PROBE=str(probe))
            result = self.supervisor()
            self.assert_command(result, code)
            if probe:
                self.assertIn("已取消系统操作", result.stderr)
            self.assertEqual(self.log.read_text().splitlines(), ["prepare", "restore"] + expected)
            (self.runtime / "fixture-wayland").unlink()

    def test_primary_alias_is_available_without_oled_and_preserves_other_owners(self):
        alias = self.runtime / "gamescope-primary"
        socket = self.runtime / "fixture-wayland"
        self.make_executable(self.release / "bin/wdeck-session", """#!/usr/bin/bash
test "$XDG_RUNTIME_DIR/gamescope-primary" -ef "$XDG_RUNTIME_DIR/fixture-wayland" || exit 4
exit 13
""")
        self.assert_command(self.supervisor(), 13)
        self.assertFalse(alias.is_symlink())
        socket.unlink()
        alias.symlink_to(socket.name)
        self.assert_command(self.supervisor(), 13)
        self.assertEqual(alias.readlink(), Path(socket.name))
        socket.unlink()
        alias.unlink()
        alias.symlink_to("foreign")
        self.assert_command(self.supervisor(), 1)
        self.assertEqual(alias.readlink(), Path("foreign"))

    def test_single_panel_ignores_old_bottom_journal_and_oled_helper(self):
        self.environment["WDECK_HAS_BOTTOM"] = "0"
        self.environment["WDECK_OLED_HELPER"] = str(self.release / "bin/wrong-helper")
        state = self.runtime / "wdeck"
        state.mkdir(mode=0o700, exist_ok=True)
        (state / "bottom.json").write_text("unrelated")
        self.make_executable(self.release / "bin/wdeck-session", """#!/usr/bin/bash
if [[ "$*" == --recover-bottom ]]; then echo touched >>"$WDECK_FIXTURE_LOG"; fi
exit 13
""")
        self.assert_command(self.supervisor(), 13)
        self.assertFalse(self.log.exists() and "touched" in self.log.read_text())
        self.assertEqual((state / "bottom.json").read_text(), "unrelated")

    def test_oled_lease_revokes_before_waiting_and_alias_cleanup(self):
        self.make_executable(self.scripts / "armada-oled", '''#!/usr/bin/bash
[[ "$1" == _await && "$2" == "$WDECK_DEBUG_DARK_OWNER" &&
   ! -e "$XDG_RUNTIME_DIR/wdeck/debug-dark-owner" &&
   -S "$XDG_RUNTIME_DIR/gamescope-primary" ]] || exit 1
echo retired >>"$WDECK_FIXTURE_LOG"
rm -- "$XDG_RUNTIME_DIR/wdeck/debug-dark-$2.active"
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
[[ "$WDECK_DEBUG_DARK_OWNER" =~ ^[0-9]+-[0-9]+$ &&
   $(<"$XDG_RUNTIME_DIR/wdeck/debug-dark-owner") == "$WDECK_DEBUG_DARK_OWNER" ]] || exit 14
: >"$XDG_RUNTIME_DIR/wdeck/debug-dark-$WDECK_DEBUG_DARK_OWNER.active"
exit 13
''')
        for has_bottom in ("0", "1"):
            with self.subTest(has_bottom=has_bottom):
                self.environment["WDECK_HAS_BOTTOM"] = has_bottom
                self.assert_command(self.supervisor(), 13)
                self.assertFalse((self.runtime / "gamescope-primary").is_symlink())
                self.assertFalse((self.runtime / "wdeck/debug-dark-owner").exists())
                (self.runtime / "fixture-wayland").unlink()
        self.assertEqual(self.log.read_text().splitlines(), ["retired", "retired"])

    def test_oled_trial_does_not_start_automatic_monitor(self):
        self.environment["WDECK_TRIAL"] = "1"
        self.make_executable(self.scripts / "armada-oled", '''#!/usr/bin/bash
echo unexpected >>"$WDECK_FIXTURE_LOG"
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
[[ ! -v WDECK_DEBUG_DARK_OWNER && ! -e "$XDG_RUNTIME_DIR/wdeck/debug-dark-owner" ]] || exit 14
exit 13
''')
        self.assert_command(self.supervisor(), 13)
        self.assertFalse(self.log.exists())

    def test_oled_restore_failure_keeps_the_gamescope_alias(self):
        self.make_executable(self.scripts / "armada-oled", '''#!/usr/bin/bash
exit 1
''')
        self.make_executable(self.release / "bin/wdeck-session", '''#!/usr/bin/bash
: >"$XDG_RUNTIME_DIR/wdeck/debug-dark-$WDECK_DEBUG_DARK_OWNER.active"
exit 13
''')
        result = self.supervisor()
        self.assert_command(result, 13)
        self.assertIn("automatic OLED recovery is pending", result.stderr)
        self.assertTrue((self.runtime / "gamescope-primary").is_symlink())

    def load_oled_helper(self):
        (self.runtime / "wdeck").mkdir()
        with (mock.patch.object(Path, "read_bytes", return_value=b"AYN Odin 3\0"),
              mock.patch.object(Path, "glob", return_value=[self.runtime / "dpms"]),
              mock.patch.dict(os.environ, XDG_RUNTIME_DIR=str(self.runtime))):
            helper = runpy.run_path(str(ROOT / "tools/armada-oled"))
        return helper["main"].__globals__

    def test_oled_automatic_readiness_failure_revokes_exact_request(self):
        helper = self.load_oled_helper()
        owner = "1-2"
        token = "1" * 32
        other = "2" * 32
        request = helper["request_path"](owner, token)
        other_request = helper["request_path"](owner, other)
        request.touch()
        other_request.touch()
        helper["owner_active"] = lambda _: True
        helper["active"] = lambda _: False
        with (mock.patch.object(helper["sys"], "argv", ["oled", "off", "ac", "--auto-owner", owner, token]),
              mock.patch.object(helper["time"], "sleep"),
              mock.patch.object(helper["sp"], "run") as run,
              self.assertRaises(SystemExit)):
            helper["main"]()
        self.assertFalse(helper["request_active"](owner, token))
        self.assertTrue(helper["request_active"](owner, other))
        self.assertEqual(len(run.call_args_list), 1)
        self.assertEqual(run.call_args.args[0][0], "systemd-run")

    def test_oled_automatic_restore_requires_the_matching_receipt(self):
        helper = self.load_oled_helper()
        owner = "1-2"
        token = "1" * 32
        other = "2" * 32
        receipt = helper["receipt"](owner)
        receipt.write_text(token + "\n")
        helper["STATE"].write_text("42")
        writes = []
        helper["set_level"] = writes.append
        helper["level"] = lambda *_: 42
        helper["restore"](owner, other)
        self.assertEqual(writes, [])
        self.assertTrue(receipt.exists())
        helper["restore"](owner, token)
        self.assertEqual(writes, [42])
        self.assertFalse(receipt.exists())
        self.assertFalse(helper["STATE"].exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
