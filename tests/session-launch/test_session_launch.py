"""Tests the one-shot launcher in a temporary home and spare runtime directory."""
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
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
        for name in ("arm", "entry", "supervise"):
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
        self.drop_in = self.runtime / "systemd/user/gamescope-session-plus@steam.service.d/90-wdeck-once.conf"
        self.ticket = self.runtime / "wdeck/once"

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

    def supervisor(self, startup=2, stale=2):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as display:
            display.bind(str(self.runtime / "fixture-wayland"))
            return self.shell(self.scripts / "supervise", 'supervise_with_lock "$@"',
                              str(startup), str(stale), timeout=10)

    def assert_command(self, result, code=0):
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)

    def test_arm_cancel_and_duplicate_ticket(self):
        self.assert_command(self.arm("once"))
        token, entry, oled = self.ticket.read_text().splitlines()
        self.assertEqual(len(token), 32)
        self.assertEqual(entry, str(self.scripts / "entry"))
        self.assertEqual(oled, "")
        self.assertIn(f'ExecStart=:/usr/bin/bash "{entry}" {token}', self.drop_in.read_text())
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
        token = self.ticket.read_text().splitlines()[0]
        start = self.entry(token)
        self.assert_command(start)
        self.assertIn(f"launch:c7:{self.scripts / 'supervise'}", start.stdout)
        self.assertFalse(self.ticket.exists())
        self.assertFalse(self.drop_in.exists())
        self.assertFalse(list((self.runtime / "wdeck").glob("session.*")))
        retry = self.entry(token)
        self.assert_command(retry)
        self.assertIn("stock:", retry.stdout)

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
