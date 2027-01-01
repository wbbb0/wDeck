"""Armada power lease regressions without system settings or device access."""
from configparser import ConfigParser
from contextlib import nullcontext
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, Mock, call, patch


loader = SourceFileLoader("power_lease", str(Path(__file__).with_name("lease")))
lease = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(lease)
cpu_loader = SourceFileLoader("cpu", str(Path(__file__).with_name("cpu.py")))
cpu = module_from_spec(spec_from_loader(cpu_loader.name, cpu_loader))
cpu_loader.exec_module(cpu)
for_board = runpy.run_path(str(Path(__file__).with_name("profiles.py")))["for_board"]

OWNER = [1000, 123, 456]
SETTINGS = {
    "profile.balanced": {
        "cpu_underclock": "custom", "cpu_max_policy0": "1200000", "cpu_max_policy6": "1800000",
        "gpu_min": "0.0", "gpu_max_mhz": "600", "fan_curve": "35:25,55:80",
    },
}
ORIGINAL = {
    "profile": "Balanced", "default_profile": "Eco", "gpu_level": "auto",
    "fan_mode": "managed", "suspended": "False", "cpu_underclock": "medium",
    "cpu_caps": {"policy0": 1700000, "policy6": 2000000}, "gpu_auto_max": "1000",
    "manual_gpu_clock": "800",
}
APPLIED = {
    **ORIGINAL, "cpu_underclock": "custom",
    "cpu_caps": {"policy0": 1200000, "policy6": 1800000}, "gpu_auto_max": "600",
}


class LeaseTest(unittest.TestCase):
    def setUp(self):
        temp = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(temp)
        self.state = self.root / "state"
        self.factory = self.root / "factory"
        self.override = self.root / "override"
        self.enterContext(patch.multiple(lease, STATE=self.state, FACTORY=self.factory,
                                        OVERRIDE=self.override))
        self.enterContext(patch.object(lease, "trusted", side_effect=lambda info, kind: (
            kind(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o022
        )))
        self.enterContext(patch.object(lease, "require_host_mounts"))
        lease.prepare_state()
        self.factory.write_text("# defaults\n", encoding="utf-8")
        self.contents = ("[general]\nlabel = My settings 100%\n\n"
                         "[profile.balanced]\ngpu_min_mhz = 345\nextra = retained\n"
                         "[profile.eco]\ngpu_min_mhz = 400\n[sleep]\nvalue = 3\n")
        self.override.write_text(self.contents, encoding="utf-8")

    def seed_lease(self):
        lease.save_record({"owner": OWNER, "before": ORIGINAL,
                           "original": lease.original_config()})
        lease.write_overlay(SETTINGS)

    def test_fan_grant_binds_the_board_and_lives_only_for_the_watch(self):
        self.seed_lease()
        with patch.object(lease.socket, "socket") as factory:
            sock = factory.return_value
            sock.getsockopt.return_value = lease.struct.pack("3i", 88, 0, 0)
            sock.recv.return_value = b"F1"
            with lease.fan_grant(OWNER, "ayaneo,pocketds", 88):
                saved = lease.record()
                self.assertEqual((saved["board"], saved["watch"]), ("ayaneo,pocketds", os.getpid()))
                self.assertEqual(saved["original"], lease.original_config())
                sock.sendall.assert_called_once_with(b"F1")
                sock.close.assert_not_called()
            sock.close.assert_called_once()
            sock.reset_mock()
            sock.connect.side_effect = ConnectionRefusedError()
            with self.assertRaises(ConnectionRefusedError), lease.fan_grant(OWNER, "ayaneo,pocketds", 88):
                self.fail()
            sock.close.assert_called_once()
            sock.sendall.assert_not_called()
            self.assertEqual(lease.record(), saved)

    def test_overlay_preserves_unrelated_settings_and_original_bytes(self):
        lease.write_overlay(SETTINGS)
        config = ConfigParser(interpolation=None)
        config.read(self.state / "profiles.conf")
        self.assertEqual(config["general"]["label"], "My settings 100%")
        self.assertEqual(config["sleep"]["value"], "3")
        self.assertEqual(config["profile.balanced"]["extra"], "retained")
        self.assertEqual(config["profile.balanced"]["gpu_max_mhz"], "600")
        self.assertEqual(config["profile.balanced"]["fan_curve"], "35:25,55:80")
        self.assertNotIn("gpu_min_mhz", config["profile.balanced"])
        self.assertEqual(config["profile.eco"]["gpu_min_mhz"], "400")
        self.assertEqual(self.override.read_text(encoding="utf-8"), self.contents)

    def test_new_fan_section_only_supplies_the_board_minimum(self):
        lease.write_overlay(for_board("ayaneo,pocketds"))
        config = ConfigParser(interpolation=None)
        config.read(self.state / "profiles.conf")
        self.assertEqual(dict(config["fan"]), {"min_pwm": "32"})
        self.assertFalse(config.has_section("suspend"))
        self.assertEqual(self.override.read_text(encoding="utf-8"), self.contents)

    def test_fan_floor_overlay_preserves_controller_and_restores_original_configuration(self):
        self.factory.write_text(
            "[fan]\nmin_pwm=51\nmax_pwm=255\nramp_up=36\nramp_down=6\nsmoothing=0.5\n"
            "pwm_quantum=8\ncharging_pwm=0\n[suspend]\nfan_low_pwm=51\n"
            "fan_safe_pwm=128\nfan_safe_above=55\n", encoding="utf-8")
        self.override.write_text(self.contents + "[fan]\nmin_pwm=64\ncharging_pwm=72\ngpu_min_mhz=300\n"
                                 "[suspend]\nfan_safe_above=54\n", encoding="utf-8")
        sources = (self.factory.read_bytes(), self.override.read_bytes())
        original = ConfigParser(interpolation=None)
        original.read([self.factory, self.override])
        lease.save_record({"owner": OWNER, "before": ORIGINAL,
                           "original": lease.original_config()})
        settings = for_board("ayn,odin3")
        lease.write_overlay(settings)
        applied = ConfigParser(interpolation=None)
        applied.read([self.factory, self.state / "profiles.conf"])
        self.assertEqual(dict(applied["fan"]), {**original["fan"], "min_pwm": "40"})
        self.assertEqual(dict(applied["suspend"]), dict(original["suspend"]))
        for name in ("profile.eco", "profile.balanced", "profile.performance"):
            self.assertEqual(applied[name]["fan_curve"], settings[name]["fan_curve"])
            self.assertNotIn("gpu_min_mhz", applied[name])
        with patch.multiple(lease, unmount_overlay=Mock(), run=Mock(),
                            daemon_pid=Mock(return_value=91), overlay_mounts=Mock(return_value=[]),
                            status=Mock(side_effect=[APPLIED, ORIGINAL])):
            lease.restore(OWNER)
            lease.run.assert_called_once_with(lease.ARMADA_POWER, "reload")
        self.assertIsNone(lease.record())
        self.assertFalse((self.state / "profiles.conf").exists())
        self.assertEqual((self.factory.read_bytes(), self.override.read_bytes()), sources)

    def test_checks_actual_current_limits_and_keeps_manual_clock(self):
        lease.check_applied(SETTINGS, ORIGINAL, APPLIED)
        for wrong in ({"cpu_caps": {}}, {"cpu_underclock": "medium"},
                      {"gpu_auto_max": "700"}, {"profile": "Eco"}, {"fan_mode": "manual"}):
            with self.subTest(wrong=wrong), self.assertRaises(lease.Refused):
                lease.check_applied(SETTINGS, ORIGINAL, {**APPLIED, **wrong})
        manual = {**ORIGINAL, "gpu_level": "manual"}
        with self.assertRaises(lease.Refused):
            lease.check_applied(SETTINGS, manual,
                                {**APPLIED, "gpu_level": "manual", "manual_gpu_clock": "600"})

    def test_stale_release_never_stops_or_restores_current_lease(self):
        self.seed_lease()
        with patch.object(lease, "service_busy", return_value=True) as busy:
            with self.assertRaisesRegex(lease.Refused, "another Armada power lease"):
                lease.release([1000, 123, 455])
        busy.assert_not_called()
        self.assertEqual(lease.record()["owner"], OWNER)

    def test_failed_recovery_during_acquire_still_blocks_new_supervisor_release(self):
        self.seed_lease()
        new_owner = [1000, 124, 457]
        with patch.multiple(
            lease, owner_event=Mock(return_value=nullcontext()),
            service_busy=Mock(return_value=False), unmount_overlay=Mock(),
            daemon_pid=Mock(side_effect=lease.Refused("Armada power service is unavailable")),
            run=Mock(),
        ):
            with self.assertRaisesRegex(lease.Refused, "service is unavailable"):
                lease.acquire(new_owner)
            self.assertEqual(lease.record()["owner"], OWNER)
            with self.assertRaisesRegex(lease.Refused, "another Armada power lease"):
                lease.release(new_owner)
            lease.service_busy.assert_called_once_with()
            lease.unmount_overlay.assert_called_once_with()
            lease.run.assert_not_called()
        self.assertTrue((self.state / "profiles.conf").exists())

    def test_release_rejects_unregistered_overlay(self):
        with patch.multiple(lease, service_busy=Mock(return_value=False),
                            overlay_mounts=Mock(return_value=[])):
            lease.release(OWNER)
        lease.write_overlay(SETTINGS)
        with self.assertRaisesRegex(lease.Refused, "unregistered power overlay"):
            lease.release(OWNER)
        self.assertTrue((self.state / "profiles.conf").exists())

    def test_unmount_precedes_reload_and_state_is_retained_if_restore_fails(self):
        self.seed_lease()
        steps = Mock()
        with patch.multiple(lease, unmount_overlay=steps.unmount, run=steps.run,
                            daemon_pid=Mock(return_value=91), status=Mock(return_value=APPLIED),
                            overlay_mounts=Mock(return_value=[])):
            with self.assertRaisesRegex(lease.Refused, "did not restore"):
                lease.restore(OWNER)
        self.assertEqual([call[0] for call in steps.mock_calls], ["unmount", "run"])
        self.assertEqual(lease.record()["owner"], OWNER)
        self.assertTrue((self.state / "profiles.conf").exists())

    def test_external_override_is_respected_at_exit(self):
        self.seed_lease()
        self.override.write_text("[profile.balanced]\ncpu_underclock = none\n", encoding="utf-8")
        updated = {**ORIGINAL, "cpu_underclock": "none"}
        with patch.multiple(lease, unmount_overlay=Mock(), run=Mock(),
                            daemon_pid=Mock(return_value=91), status=Mock(side_effect=[APPLIED, updated]),
                            overlay_mounts=Mock(return_value=[])):
            lease.restore(OWNER)
        self.assertIsNone(lease.record())
        self.assertFalse((self.state / "profiles.conf").exists())
        self.assertIn("cpu_underclock = none", self.override.read_text(encoding="utf-8"))

    def test_foreign_or_stacked_mount_is_not_removed(self):
        self.seed_lease()
        for mounts in (["foreign"], ["first", "second"]):
            with self.subTest(mounts=mounts), patch.multiple(
                lease, overlay_mounts=Mock(return_value=mounts), run=Mock(),
            ), patch.object(lease.ctypes, "CDLL") as libc:
                with self.assertRaisesRegex(lease.Refused, "foreign mount"):
                    lease.restore(OWNER)
            libc.assert_not_called()
            self.assertIsNotNone(lease.record())

    def test_pidfd_wakes_on_owner_kill_and_rejects_stale_start(self):
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        try:
            fields = Path(f"/proc/{child.pid}/stat").read_bytes().rsplit(b") ", 1)[1].split()
            owner = [os.getuid(), child.pid, int(fields[19])]
            with self.assertRaises(lease.Refused), lease.owner_event([*owner[:2], owner[2] + 1]):
                self.fail("accepted a different process start time")
            with lease.owner_event(owner) as event:
                self.assertFalse(event.poll(0))
                child.kill()
                self.assertTrue(event.poll(2000))
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=5)

    def test_monitor_is_quiet_until_a_change_and_revokes_on_seat_loss(self):
        poll = Mock()
        monitor = Mock()
        monitor.sd_login_monitor_get_fd.return_value = 9
        monitor.sd_login_monitor_flush.return_value = 0
        events = lease.SeatEvents(poll, OWNER, "5", monitor, object())
        poll.poll.side_effect = [[], [(9, 1)], [(2, 1)], [(9, 1), (2, 1)]]
        with patch.object(lease, "local_session", side_effect=["5", "7"]) as active:
            self.assertEqual(events.poll(0), [])
            active.assert_not_called()
            self.assertEqual(events.poll(), [(2, 1)])
            with self.assertRaises(lease.Refused):
                events.poll()
        self.assertEqual(monitor.sd_login_monitor_flush.call_count, 2)

    def test_live_fan_disconnect_wakes_watch_and_leaves_restore_evidence(self):
        lease.save_record({"owner": OWNER, "session": "5"})
        events = lease.select.poll()
        bounded = Mock()
        bounded.register = events.register
        bounded.poll.side_effect = lambda timeout=500: events.poll(timeout)
        left, right = lease.socket.socketpair()
        fuse = self.root / "latch"
        fuse.write_text(f"{os.getpid()}\n")
        with left, right, patch.multiple(
                lease, FUSE=fuse, watch_events=Mock(return_value=nullcontext(bounded)),
                trusted_directory=Mock(side_effect=lambda p: p), run=Mock(),
                daemon_pid=Mock(return_value=os.getpid()), settings_for_board=Mock(
                    return_value=("ayn,odin3", SETTINGS)), status=Mock(side_effect=[ORIGINAL, APPLIED]),
                overlay_mounts=Mock(return_value=[]), mount_overlay=Mock(), unmount_overlay=Mock(),
                owned_mount=Mock(return_value=True), fan_grant=Mock(return_value=nullcontext(left)),
                cpu_listener=Mock(return_value=None), notify_ready=Mock(side_effect=right.close)):
            with patch.object(Path, "exists", return_value=False):
                lease.watch(OWNER)
            lease.notify_ready.assert_called_once_with()
            self.assertIn(left.fileno(), [fd for fd, _ in events.poll(0)])
            self.assertEqual(lease.record()["before"], ORIGINAL)
            self.assertTrue((self.state / "profiles.conf").exists())

    def test_local_identity_includes_unlocked_active_gamescope(self):
        valid = "Seat=seat0\nUser=1000\nRemote=no\nActive=yes\nLockedHint=no\nDesktop=gamescope\n"
        for field in valid.splitlines():
            with self.subTest(field=field), patch.object(
                    lease, "run", side_effect=["2", valid.replace(field, "")]):
                with self.assertRaises(lease.Refused):
                    lease.local_session(1000)
        with patch.object(lease, "run", side_effect=["2", valid]):
            self.assertEqual(lease.local_session(1000), "2")

    def test_stop_post_and_queued_job_remain_busy_without_watcher(self):
        idle = dict(LoadState="loaded", ActiveState="inactive", Transient="yes",
                    FragmentPath="/run/systemd/transient/" + lease.UNIT, MainPID=0, ControlPID=0, Job="")
        for change in ({}, {"ControlPID": 42}, {"Job": 7}, {"MainPID": 42},
                       {"ActiveState": "deactivating"}):
            reply = "\n".join(f"{k}={v}" for k, v in (idle | change).items())
            with self.subTest(change=change), patch.object(lease, "run", return_value=reply):
                self.assertEqual(lease.service_busy(), bool(change))

    def test_new_helper_exposes_no_public_cli(self):
        with patch.object(lease.os, "geteuid", return_value=0), patch.object(lease.os, "umask"), \
                patch.object(lease, "prepare_state") as prepare, patch.dict(
                    os.environ, {"SUDO_UID": "1000"}, clear=True):
            for action in ("acquire", "release", "_watch", "_restore"):
                with self.subTest(action=action), self.assertRaises(lease.Refused):
                    lease.main([action, *map(str, OWNER if action.startswith("_") else OWNER[1:])])
            prepare.assert_not_called()

    def test_dynamic_profile_reads_typed_armada_status_and_rejects_bad_or_stale_data(self):
        state = {"profile": {"type": "s", "data": "Balanced"},
                 "suspended": {"type": "b", "data": False}}
        reply = {"type": "a{sv}", "data": [state]}
        with patch.object(lease, "run", return_value=lease.json.dumps(reply)) as run:
            self.assertEqual(lease.current_profile(), "balanced")
            run.assert_called_once_with("/usr/bin/busctl", "--system", "--json=short", "call",
                                        "org.armada.Power", "/org/armada/Power",
                                        "org.armada.Power1", "GetStatus", timeout=.16)
            for bad in (None, {}, {**reply, "type": "s"}, {**reply, "data": [state, state]},
                        {**reply, "data": []}, {**reply, "data": ["bad"]}):
                run.return_value = lease.json.dumps(bad)
                self.assertIsNone(lease.current_profile())
            for field, value in (("profile", {"type": "s", "data": "Unknown"}),
                                 ("profile", {"type": "b", "data": "Balanced"}),
                                 ("profile", {"type": "s", "data": 1}),
                                 ("suspended", {"type": "b", "data": 0}),
                                 ("suspended", {"type": "b", "data": True}),
                                 ("suspended", {"type": "s", "data": False})):
                run.return_value = lease.json.dumps({**reply, "data": [{**state, field: value}]})
                self.assertIsNone(lease.current_profile())
            run.return_value = "invalid"
            self.assertIsNone(lease.current_profile())
            run.side_effect = lease.Refused("timeout")
            self.assertIsNone(lease.current_profile())

    def test_cpu_socket_is_limited_to_the_supervisors_core(self):
        client, peer = lease.socket.socketpair()
        with client, peer, patch.object(
                lease.os, "readlink", return_value="/example/wdeck-session"):
            owner = [os.getuid(), os.getppid(), 0]
            self.assertTrue(lease.is_core(client, owner))
            self.assertFalse(lease.is_core(client, [owner[0] + 1, owner[1], 0]))
            self.assertFalse(lease.is_core(client, [owner[0], owner[1] + 1, 0]))
            lease.os.readlink.return_value = "/example/game"
            self.assertFalse(lease.is_core(client, owner))

    def test_cpu_disconnect_returns_to_static_profiles_without_ending_lease(self):
        for failure in ("eof", "broken-pipe", "bad-command", "readback"):
            with self.subTest(failure=failure):
                events, listener, client = Mock(), Mock(), MagicMock()
                listener.fileno.return_value = 4
                listener.accept.return_value = (client, None)
                client.fileno.return_value = 5
                client.recv.side_effect = [b"2", b"?" if failure == "bad-command" else b""]
                events.poll.side_effect = [
                    [(4, 1)], [(5, 1)], [(5, 1)], [], [(3, 1)]
                ]
                if failure in ("broken-pipe", "readback"):
                    events.poll.side_effect = [[(4, 1)], [(5, 1)], [], [(3, 1)]]
                if failure == "broken-pipe":
                    client.sendall.side_effect = [None, BrokenPipeError()]
                device = Mock()
                device.tick.side_effect = [True, failure != "readback", True]
                with patch.object(lease, "is_core", return_value=True), patch.dict(
                        sys.modules, cpu=Mock(AUTO=b"1", OFF=b"0", SUSTAINED=b"2", SAMPLE=.25)):
                    lease.serve_cpu(events, OWNER, listener, device)
                self.assertEqual(device.tick.call_args_list, [call(b"1"), call(b"2"), call(None)])
                self.assertEqual(events.poll.call_args_list[-2:], [call(0), call()])
                listener.close.assert_called_once_with()
                if failure == "readback":
                    client.sendall.assert_called_once_with(b"1")

    def test_cpu_ignores_transient_limits_while_owner_is_alive(self):
        client, events, device = Mock(), Mock(), Mock()
        client.fileno.return_value = 5
        events.poll.side_effect = [[], [], [(3, 1)]]
        device.tick.side_effect = [True, False, True]
        with patch.dict(sys.modules, cpu=Mock(AUTO=b"1", OFF=b"0", SUSTAINED=b"2", SAMPLE=.25)):
            lease.cpu_commands(events, client, device)
        self.assertEqual(device.tick.call_args_list, [call(b"1")] * 3)
        client.sendall.assert_called_once_with(b"1")
        client.recv.assert_not_called()

    def test_unconfirmed_command_timer_and_release_cannot_idle_on_an_old_read(self):
        self.seed_lease()
        for stage in ("command", "timer", "disconnect"):
            with self.subTest(stage=stage):
                events, listener, client = Mock(), Mock(), MagicMock()
                listener.fileno.return_value = 4
                listener.accept.return_value = (client, None)
                client.fileno.return_value = 5
                client.recv.return_value = b"0" if stage == "command" else b""
                events.poll.side_effect = [[(4, 1)], [] if stage == "timer" else [(5, 1)], []]
                device = Mock()
                device.tick.side_effect = [True, cpu.UnconfirmedCpuWrite()]
                with patch.object(lease, "is_core", return_value=True), patch.dict(
                        sys.modules, cpu=cpu), self.assertRaises(cpu.UnconfirmedCpuWrite):
                    lease.serve_cpu(events, OWNER, listener, device)
                client.sendall.assert_called_once_with(b"1")
                mode = {"command": b"0", "timer": b"1", "disconnect": None}[stage]
                self.assertEqual(device.tick.call_args_list, [call(b"1"), call(mode)])
                self.assertEqual(lease.record()["owner"], OWNER)

    def test_failed_cpu_release_hands_the_intact_record_to_stop_post(self):
        self.seed_lease()
        for failure in (False, OSError(), ValueError()):
            with self.subTest(failure=failure):
                events, listener, client = Mock(), Mock(), MagicMock()
                listener.fileno.return_value = 4
                listener.accept.return_value = (client, None)
                events.poll.side_effect = [[(4, 1)], []]
                device = Mock()
                device.tick.side_effect = [failure]
                with patch.object(lease, "is_core", return_value=True), patch.object(
                        lease, "cpu_commands", side_effect=BrokenPipeError()):
                    with self.assertRaisesRegex(lease.Refused, "CPU ceiling release unconfirmed"):
                        lease.serve_cpu(events, OWNER, listener, device)
                device.tick.assert_called_once_with(None)
                self.assertEqual(lease.record()["owner"], OWNER)
                self.assertTrue((self.state / "profiles.conf").exists())
                self.assertEqual(events.poll.call_args_list, [call(), call(0)])

    def test_supervisor_releases_after_per_game_restore_and_before_leaving(self):
        script = Path(__file__).resolve().parents[1] / "supervise"
        journal = self.root / "performance.json"
        journal.touch()
        fixture = r'''
source "$1"
HOME=$2 run_state=$2 WDECK_HEARTBEAT=$2/heartbeat WDECK_PERF_JOURNAL=$2/performance.json
oled_owner='' controller_prepared=0 created_oled_alias=0
core=/usr/bin/true perf_recover=/usr/bin/true transition=90
finish_controller_watch() { :; }
finish_child() { :; }
recover_stock_power() { :; }
timeout() {
    [[ $# == 6 && "$1:$2:$3:$4:$5:$6" == "-k:2s:20s:$perf_recover:$WDECK_PERF_JOURNAL:--exclusive-fps" ]] || return 64
    printf 'game recovery\n'
    [[ $release_result != timeout ]] || /usr/bin/timeout 0.05s /usr/bin/sleep 5
}
owns_current_seat() {
    if [[ $release_result == signal ]]; then kill -TERM "$$"; fi
    return 0
}
issue_system_action() { printf 'desktop\n'; }
unset WDECK_PLATFORM WDECK_HAS_BOTTOM
release_result=$3
release_power_profiles() {
    printf 'power restore\n'
    [[ $release_result != 1 ]]
}
cleanup_supervisor 0
'''
        for code, last in (("0", ["desktop"]), ("1", []), ("signal", []), ("timeout", [])):
            result = subprocess.run(["/usr/bin/bash", "-c", fixture, "test", str(script),
                                     str(self.root), code], capture_output=True,
                                    text=True, timeout=5)
            self.assertEqual(result.returncode, 90 if last else 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ["game recovery", "power restore"] + last)
            if code == "timeout":
                self.assertIn("performance recovery left a pending journal", result.stderr)
                self.assertTrue(journal.is_file())

    def test_generation_release_and_exit_share_performance_recovery(self):
        script = Path(__file__).resolve().parents[1] / "supervise"
        base = self.root / "platform/armada"
        base.mkdir(parents=True)
        (base / "core-supervisor.py").write_text(r'''import os

reader = os.fdopen(3, "rb", buffering=0)
writer = os.fdopen(4, "w", buffering=1)
for _ in range(2):
    writer.write("prepare\n")
    assert reader.read(1) == b"1"
    writer.write("release\n")
    assert reader.read(1) == b"1"
''', encoding="utf-8")
        (self.root / "performance.json").touch()
        fixture = r'''
source "$1"
HOME=$2 run_state=$2 WDECK_HEARTBEAT=$2/heartbeat WDECK_PERF_JOURNAL=$2/performance.json
resolved_release=$2 startup=2 stale=4 child_pid='' child_start=''
oled_owner='' controller_prepared=0 created_oled_alias=0 transition=0
core=/usr/bin/true perf_recover=/usr/bin/true power_owner_start='' generation=0 attempts=0
unset WDECK_PLATFORM WDECK_HAS_BOTTOM
finish_controller_watch() { :; }
recover_stock_power() { :; }
acquire_power_profiles() {
    generation=$((generation + 1))
    power_owner_start=$generation
    printf 'prepare %s\n' "$generation"
}
release_power_profiles() {
    [[ -n $power_owner_start ]] || return 0
    printf 'helper %s\n' "$generation"
    attempts=$((attempts + 1))
    if [[ $case == helper && $attempts == 1 ]]; then return 1; fi
}
timeout() {
    [[ $# == 6 && "$1:$2:$3:$4:$5:$6" == "-k:2s:20s:$perf_recover:$WDECK_PERF_JOURNAL:--exclusive-fps" ]] || return 64
    printf 'performance %s\n' "$generation"
    if [[ $case == timeout && $generation == 2 ]]; then
        /usr/bin/timeout 0.05s /usr/bin/sleep 5
    fi
}
case=$3
trap 'cleanup_supervisor "$?"' EXIT
supervise_generations
'''
        normal = ["prepare 1", "performance 1", "helper 1",
                  "prepare 2", "performance 2", "helper 2"]
        for case, code, expected in (
                ("normal", 0, normal), ("timeout", 1, normal),
                ("helper", 1, ["prepare 1", "performance 1", "helper 1", "helper 1"])):
            with self.subTest(case=case):
                result = subprocess.run(["/usr/bin/bash", "-c", fixture, "test", str(script),
                                         str(self.root), case], capture_output=True, text=True,
                                        timeout=5)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(result.stdout.splitlines(), expected, result.stderr)
                self.assertTrue((self.root / "performance.json").is_file())

    def test_supervisor_distinguishes_sudo_denial_from_uncertain_start(self):
        sudo = self.root / "sudo"
        sudo.write_text(r'''#!/usr/bin/bash
if [[ "$4" == acquire ]]; then
    printf '%s' "$RECEIPT"
    exit "$RESULT"
fi
printf 'released\n'
''', encoding="utf-8")
        sudo.chmod(0o700)
        script = Path(__file__).resolve().parents[1] / "supervise"
        copy = self.root / "supervise"
        copy.write_text(script.read_text(encoding="utf-8").replace("/usr/bin/sudo", str(sudo)),
                        encoding="utf-8")
        fixture = r'''
source "$1"
unset WDECK_PLATFORM WDECK_TRIAL
WDECK_RUN_DIR=$2 power_helper=$2/helper power_owner_start=''
trusted_power_helper() { :; }
acquire_power_profiles
release_power_profiles
'''
        for code, receipt, released in (("1", "", ""), ("1", "received", "released\n"),
                                        ("124", "", "released\n"), ("0", "received", "released\n")):
            with self.subTest(code=code, receipt=receipt):
                result = subprocess.run(
                    ["/usr/bin/bash", "-c", fixture, "test", str(copy), str(self.root)],
                    env={**os.environ, "RESULT": code, "RECEIPT": receipt}, check=True,
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.stdout, released)

    def test_managed_lease_uses_direct_noninteractive_bus_peer_and_never_falls_back(self):
        bus = self.root / "busctl"
        bus.write_text(r'''#!/usr/bin/bash
set -eu
[[ $PPID == "$SUPERVISOR" && $1 == --system && $2 == --timeout=48 &&
   $3 == --allow-interactive-authorization=no && $4 == call &&
   $5 == org.wdeck.System1 && $6 == /org/wdeck/System1 && $7 == "$5" &&
   $9 == ut && $# == 11 && ${10} == "$PPID" && ${11} =~ ^[0-9]+$ ]] || exit 3
echo "$8" >>"$TRACE"
if [[ $8 == Acquire ]]; then echo "$RECEIPT"; else echo "$RELEASE"; fi
''')
        bus.chmod(0o700)
        script = Path(__file__).resolve().parents[1] / "supervise"
        copy = self.root / "supervise"
        copy.write_text(script.read_text().replace("/usr/bin/sudo", "/does-not-exist")
                        .replace("/usr/bin/busctl", str(bus)))
        fixture = r'''
source "$1"
unset WDECK_PLATFORM WDECK_TRIAL
WDECK_RUN_DIR=$2 power_helper=$3 power_owner_start=''
export SUPERVISOR=$$
trusted_power_helper() { :; }
acquire_power_profiles
release_power_profiles
'''
        trace = self.root / "trace"
        for receipt, release in (("y 2", ""), ("y 1", "y 1"), ("y 0", "y 1"), ("", "y 0")):
            trace.write_text("")
            result = subprocess.run(["/usr/bin/bash", "-c", fixture, "test", str(copy),
                                     str(self.root), str(script.parent / "power/lease")],
                                    env={**os.environ, "RECEIPT": receipt, "RELEASE": release,
                                         "TRACE": str(trace)}, capture_output=True, timeout=5)
            expected = ["Acquire"] if receipt == "y 2" else ["Acquire", "Release"]
            self.assertEqual(trace.read_text().splitlines(), expected, result.stderr)
            self.assertEqual(result.returncode, int(release == "y 0"), result.stderr)


if __name__ == "__main__":
    unittest.main()
