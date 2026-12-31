#!/usr/bin/python3
"""Offline manager lifecycle checks. No real user/system services are changed."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import runpy
import select
import signal
import socket
import subprocess
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
API = runpy.run_path(str(ROOT / "platform/armada/manager-session.py"))
G = API["main"].__globals__


def service(**extra):
    value = dict.fromkeys(API["PROPERTIES"], "")
    value.update(Id=API["UNIT"], LoadState="loaded", ActiveState="active", SubState="running",
                 UnitFileState="enabled", FragmentPath="/usr/lib/systemd/user/steamos-manager.service",
                 Type="notify-reload", BusName=API["BUS"], CanStart="yes", CanStop="yes", MainPID="42",
                 ExecStart="{ path=/usr/lib/steamos-manager ; argv[]=/usr/lib/steamos-manager ; ignore_errors=no ; start_time=[n/a] ; pid=0 ; }",
                 InvocationID="original", InactiveEnterTimestampMonotonic="0")
    return value | extra


class Manager(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.root.chmod(0o700)
        self.addCleanup(patch.stopall)
        patch.dict(os.environ, {"XDG_RUNTIME_DIR": str(self.root)}).start()
        self.lease = API["directory"]()
        self.owner = (123, 456)

    def saved(self, **extra):
        value = {"owner": list(self.owner), "configuration": "a" * 64, "invocation": "original", "inactive": "0"} | extra
        API["save"](self.lease, value)
        return value

    def mocks(self, **functions):
        patch.dict(G, functions).start()

    def test_native_probe_uses_only_owned_system_endpoint_and_actual_profile_names(self):
        read = Mock(side_effect=['s ":1.7"', 'as 3 "Eco" "Balanced" "Performance"', 's "Balanced"', 's ":1.7"'])
        self.mocks(bus_call=read)
        API["native_profiles"]()
        self.assertTrue(all(call.kwargs == {"system": True} for call in read.call_args_list))
        self.assertNotIn(API["BUS"], [arg for call in read.call_args_list for arg in call.args])
        for values in (['s ":1.7"', 'as 3 "power-saver" "balanced" "performance"', 's "balanced"'],
                       ['s ":1.7"', 'as 3 "Eco" "Balanced" "Performance"', 's "Balanced"', 's ":1.8"']):
            read.side_effect = values
            with self.assertRaises(API["Pending"]):
                API["native_profiles"]()

    def test_completed_inactive_oneshots_and_empty_job_are_accepted(self):
        finished = dict(LoadState="loaded", ActiveState="inactive", SubState="dead", Result="success",
                        ExecMainStatus="0", ExecMainStartTimestampMonotonic="78456620123", Job="")
        unit = service()
        read = Mock(side_effect=[finished, finished, unit, unit])
        self.mocks(fields=read, configuration=lambda _: "a" * 64, active=lambda _: (":1.2", 42, 3, "original"), native_profiles=lambda: None)
        self.assertEqual(API["candidate"]()[0], unit)
        for key, bad in (("Job", "123"), ("ExecMainStartTimestampMonotonic", "0"),
                         ("Result", "exit-code"), ("SubState", "running"), ("ActiveState", "activating")):
            read.side_effect = [finished | {key: bad}]
            with self.assertRaises(API["Pending"]):
                API["candidate"]()
        for job in ("", "0"):
            self.assertTrue(API["no_job"](job))

    def test_pending_performance_journal_refuses_acquisition(self):
        (self.root / "wdeck/performance.json").touch()
        done = dict(LoadState="loaded", ActiveState="inactive", SubState="dead", Result="success",
                    ExecMainStatus="0", ExecMainStartTimestampMonotonic="1", Job="")
        self.mocks(fields=lambda *_: done, native_profiles=Mock())
        with self.assertRaisesRegex(API["Pending"], "performance"):
            API["candidate"]()
        G["native_profiles"].assert_not_called()

    def test_configuration_ignores_exec_runtime_but_rejects_unknown_overrides(self):
        self.mocks(trusted=lambda *_: None)
        before = API["configuration"](service())
        after = service(ExecStart=service()["ExecStart"].replace("[n/a]", "Thu 2026-12-31 10:00:00 UTC").replace("pid=0", "pid=42"))
        self.assertEqual(before, API["configuration"](after))
        for value in (service(DropInPaths="/tmp/unsafe.conf"), service(UnitFileState="disabled"),
                      service(ExecStart="{ path=/bin/false ; argv[]=/bin/false ; }"), service(Type="simple")):
            with self.assertRaises(API["Pending"]):
                API["configuration"](value)

    def test_current_user_resource_overrides_are_validated_but_not_restoration_identity(self):
        self.mocks(trusted=lambda *_: None)
        # The runtime files are owned by the current UID, including non-root device users.
        for key in ("CPUWeight", "IOWeight"):
            path = self.root / f"systemd/user.control/steamos-manager.service.d/50-{key}.conf"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"# systemd runtime property\n[Service]\n{key}=100\n")
            with patch.dict(G, {"os": Mock(wraps=os)}):
                G["os"].getuid.return_value = 1000
                G["os"].environ = os.environ
                self.assertEqual(API["configuration"](service()), API["configuration"](service(DropInPaths=str(path))))
                path.write_text("[Service]\nExecStop=/bin/false\n")
                with self.assertRaises(API["Pending"]):
                    API["configuration"](service(DropInPaths=str(path)))

    def test_record_and_lock_reject_symlink_permissions_and_hardlinks(self):
        self.saved()
        self.assertEqual((self.lease / "lease").stat().st_mode & 0o777, 0o600)
        for kind in ("mode", "hardlink", "symlink"):
            with self.subTest(kind=kind):
                path = self.lease / "lease"
                if kind == "mode":
                    path.chmod(0o644)
                elif kind == "hardlink":
                    path.chmod(0o600)
                    os.link(path, self.lease / "other")
                else:
                    path.unlink()
                    path.symlink_to(self.lease / "other")
                with self.assertRaises((API["Pending"], OSError)):
                    API["read_record"](self.lease)
        with API["locked"](self.lease):
            with self.assertRaises(BlockingIOError):
                with API["locked"](self.lease):
                    self.fail("duplicate recovery owner")

    def test_recovery_starts_only_owned_inactive_instance_once(self):
        self.saved()
        inactive = service(ActiveState="inactive", SubState="dead", MainPID="0", InvocationID="")
        running = service(InvocationID="new")
        read = Mock(side_effect=[inactive, running, running])
        command = Mock()
        self.mocks(fields=read, configuration=lambda _: "a" * 64, active=lambda _: ("new", 42), ctl=command)
        API["restore"](self.lease, self.owner)
        command.assert_called_once_with("start", API["UNIT"], timeout=50)
        self.assertIsNone(API["read_record"](self.lease))
        API["restore"](self.lease, self.owner)
        self.assertEqual(command.call_count, 1)

    def test_reactivation_and_external_stop_disable_and_configuration_changes_are_retained(self):
        for mode in ("active", "disabled", "changed", "stopped", "later-stop"):
            with self.subTest(mode=mode):
                self.saved(inactive="100")
                value = service()
                proof = "a" * 64
                if mode == "disabled":
                    value["UnitFileState"] = "disabled"
                elif mode == "changed":
                    proof = "b" * 64
                elif mode == "stopped":
                    value.update(ActiveState="inactive", InvocationID="external")
                elif mode == "later-stop":
                    value.update(ActiveState="inactive", InactiveEnterTimestampMonotonic="200")
                def config(item):
                    if item["UnitFileState"] != "enabled":
                        raise API["Pending"]("disabled")
                    return proof
                command = Mock()
                self.mocks(fields=lambda *_: value, configuration=config, active=lambda _: ("owner", 42), ctl=command)
                API["restore"](self.lease, self.owner)
                command.assert_not_called()
                self.assertIsNone(API["read_record"](self.lease))

    def test_failed_start_or_pending_job_preserves_evidence(self):
        self.saved()
        command = Mock(side_effect=subprocess.TimeoutExpired("start", 50))
        self.mocks(fields=lambda *_: service(ActiveState="inactive", InvocationID=""),
                   configuration=lambda _: "a" * 64, ctl=command)
        with self.assertRaises(subprocess.TimeoutExpired):
            API["restore"](self.lease, self.owner)
        self.assertIsNotNone(API["read_record"](self.lease))
        self.mocks(fields=lambda *_: service(Job="77"))
        with patch.dict(G, {"time": Mock(monotonic=Mock(side_effect=[0, 51]))}):
            with self.assertRaisesRegex(API["Pending"], "pending"):
                API["restore"](self.lease, self.owner)
        self.assertEqual(command.call_count, 1)

    def test_own_failed_start_with_new_invocation_and_timestamp_remains_recoverable(self):
        self.saved(inactive="100")
        failed = service(ActiveState="failed", SubState="failed", InvocationID="own-failed-start",
                         InactiveEnterTimestampMonotonic="200")
        command = Mock(side_effect=subprocess.CalledProcessError(1, "start"))
        self.mocks(fields=lambda *_: failed, configuration=lambda _: "a" * 64, ctl=command)
        for _ in range(2):
            with self.assertRaises(subprocess.CalledProcessError):
                API["restore"](self.lease, self.owner)
            self.assertIsNotNone(API["read_record"](self.lease))
        self.assertEqual(command.call_count, 2)

    def test_completed_attempt_cannot_pause_again_after_guard_restart(self):
        value = self.saved()
        (self.lease / "lease").unlink()
        API["save"](self.lease, value, "attempt")
        self.mocks(notify=Mock(), candidate=Mock())
        API["watch"](self.lease, self.owner)
        G["candidate"].assert_not_called()

    def test_missing_guard_launches_only_explicit_recovery_and_no_new_signal(self):
        self.saved()
        command = Mock()
        def launch(owner, *, recovering):
            self.assertEqual(owner, self.owner)
            self.assertTrue(recovering)
            (self.lease / "lease").unlink()
            return "recovery.service"
        self.mocks(fields=lambda *_: {"MainPID": "0", "ActiveState": "inactive"}, launch=Mock(side_effect=launch), ctl=command)
        API["release"](self.lease, self.owner)
        G["launch"].assert_called_once()
        command.assert_not_called()

    def test_recover_command_with_disappeared_record_never_acquires(self):
        self.mocks(notify=Mock(), candidate=Mock())
        API["main"](["recover", *map(str, self.owner)])
        G["candidate"].assert_not_called()
        G["notify"].assert_called_once()

    def test_wrong_live_owner_cannot_release_another_login(self):
        self.saved(owner=[456, 789])
        command = Mock()
        self.mocks(live=lambda _: True, ctl=command)
        with self.assertRaisesRegex(API["Pending"], "another live"):
            API["release"](self.lease, self.owner)
        command.assert_not_called()

    def test_release_uses_pidfd_and_signal_without_starting_a_second_worker(self):
        self.saved()
        worker = subprocess.Popen(["/usr/bin/sleep", "15"])
        self.addCleanup(lambda: (worker.kill(), worker.wait()) if worker.poll() is None else None)
        def kill(*args, **kwargs):
            self.assertEqual(args, ("kill", "--kill-whom=main", "--signal=SIGUSR1", API["unit"](self.owner)))
            (self.lease / "lease").unlink()
            worker.terminate()
        self.mocks(fields=lambda *_: {"MainPID": str(worker.pid), "ActiveState": "active"}, ctl=Mock(side_effect=kill))
        API["release"](self.lease, self.owner)
        worker.wait(timeout=2)
        G["ctl"].assert_called_once()

    def test_watcher_recovery_path_never_repeats_stop(self):
        self.saved()
        restore = Mock(side_effect=lambda root, owner: (root / "lease").unlink())
        self.mocks(notify=Mock(), restore=restore, candidate=Mock())
        API["watch"](self.lease, self.owner)
        restore.assert_called_once_with(self.lease, self.owner)
        G["candidate"].assert_not_called()

    def test_launch_is_formal_only_and_service_is_independent_and_bounded(self):
        self.mocks(directory=lambda: self.lease, release=Mock(), live=lambda _: True, run=Mock())
        with patch("runpy.run_path", return_value={"detect": lambda: None}):
            for environment in ({"WDECK_PLATFORM": "gamescope-x86_64"}, {"WDECK_TRIAL": "1"}, {"WDECK_RUN_DIR": ""}):
                with patch.dict(os.environ, {"WDECK_PLATFORM": "armada-aarch64", "WDECK_MANAGED": "1", "WDECK_RUN_DIR": "formal", "WDECK_TRIAL": "0"} | environment):
                    with self.assertRaises(API["Pending"]):
                        API["main"](["acquire", *map(str, self.owner)])
            with patch.dict(os.environ, {"WDECK_PLATFORM": "armada-aarch64", "WDECK_MANAGED": "1", "WDECK_RUN_DIR": "formal", "WDECK_TRIAL": "0"}):
                API["main"](["acquire", *map(str, self.owner)])
        args = G["run"].call_args.args
        self.assertIn("--user", args)
        for item in ("--property=Type=notify", "--property=Slice=background.slice", "--property=StartLimitBurst=3",
                     "--property=TimeoutStartSec=65s", "--property=TimeoutStopSec=55s"):
            self.assertIn(item, args)
        self.assertFalse(any("PartOf" in item or "infinity" in item or "--scope" == item for item in args))

    def test_supervisor_routes_formal_trial_and_linux_and_keeps_generation_cache_empty(self):
        script = r'''
source "$1/platform/armada/supervise"
resolved_release=$1 core=/unused run_state=$2 WDECK_PERF_JOURNAL=$2/performance.json
perf_recover=$2/recover performance_recovery_result='' WDECK_RUN_DIR=formal WDECK_TRIAL=0
process_start() { printf '1\n'; }
linux_entry() { [[ $mode == linux ]]; }
mode=$3
[[ $mode != trial ]] || WDECK_TRIAL=1
prepare_user_manager || say 'pause skipped'
restore_user_manager
[[ -z $performance_recovery_result ]]
'''
        # Substitute only the launched coordinator, leaving shell branch and recovery execution real.
        body = (ROOT / "platform/armada/supervise").read_text().replace('/usr/bin/python3 -I -B "$resolved_release/platform/armada/manager-session.py"', 'printf "manager\\n"; :')
        release = self.root / "release/platform/armada"
        release.mkdir(parents=True)
        (release / "manager-session.py").touch()
        (release / "supervise").write_text(body)
        recover = self.root / "recover"
        recover.write_text('#!/bin/sh\nprintf "recover\\n"\nrm "$1"\n')
        recover.chmod(0o700)
        for mode, expected in (("formal", ["recover", "manager", "manager"]), ("trial", []), ("linux", [])):
            journal = self.root / "performance.json"
            journal.touch()
            result = subprocess.run(["bash", "-c", script, "test", str(release.parents[1]), str(self.root), mode], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), expected)
        recover.write_text('#!/bin/sh\nexit 1\n')
        result = subprocess.run(["bash", "-c", script, "test", str(release.parents[1]), str(self.root), "formal"], capture_output=True, text=True)
        self.assertEqual(result.stdout.splitlines(), ["manager"])
        source = (ROOT / "platform/armada/supervise").read_text()
        self.assertIn("prepare_user_manager || say", source)

    def test_cleanup_hands_off_only_after_manager_restore_and_desktop_acceptance(self):
        script = r'''
source "$1/platform/armada/supervise"
run_state=$2 HOME=$2 WDECK_HEARTBEAT=$2/heartbeat WDECK_HAS_BOTTOM=0
resolved_release=$1 core=/usr/bin/true oled_owner='' controller_prepared=1
created_oled_alias=0 transition=90 manager_status=$3 desktop_status=$4
linux_entry() { return 1; }
finish_controller_watch() { :; }
finish_child() { :; }
recover_stock_power() { :; }
restore_performance() { echo performance; }
wdeck_restore() { echo controller; }
restore_user_manager() { echo manager; return "$manager_status"; }
owns_current_seat() { echo seat; }
issue_system_action() { echo "action $1"; return "$desktop_status"; }
cleanup_supervisor 0
'''
        for manager, desktop, code in ((0, 0, 90), (0, 1, 0), (0, 124, 0), (1, 0, 1)):
            with self.subTest(manager=manager, desktop=desktop):
                process = subprocess.run(["bash", "-c", script, "test", str(ROOT), str(self.root),
                                          str(manager), str(desktop)], capture_output=True, text=True, timeout=5)
                self.assertEqual(process.returncode, code, process.stderr)
                expected = ["performance", "controller", "manager"]
                if not manager:
                    expected.extend(["seat", "action 90"])
                self.assertEqual(process.stdout.splitlines(), expected)


# Run the actual event loop, pidfd and signal self-pipe in an isolated process.
RUNNER = r'''
from contextlib import contextmanager
import os, runpy, select, sys, time
from pathlib import Path
api = runpy.run_path(sys.argv[1]); g = api['main'].__globals__
root = Path(sys.argv[2]); owner = (int(sys.argv[3]), int(sys.argv[4])); mode = sys.argv[5]
@contextmanager
def event(owner):
    fd = os.pidfd_open(owner[0])
    try: yield fd
    finally: os.close(fd)
value = dict(ActiveState='inactive', Job='', InvocationID='', InactiveEnterTimestampMonotonic='0')
def command(*args, **kwargs):
    with (root/'trace').open('a') as log: print(args[0], file=log, flush=True)
    if mode == 'inflight':
        (root/'stopping').touch(); time.sleep(.5)
    if mode == 'timeout':
        import subprocess
        raise subprocess.TimeoutExpired('stop', 50)
def restore(root, owner):
    with (root/'trace').open('a') as log: print('restore', file=log, flush=True)
    if mode == 'failed-recovery': raise api['Pending']('temporary recovery failure')
    (root/'lease').unlink()
def notify():
    if mode == 'notify-failure': raise api['Pending']('ready lost after stop')
    (root/'ready').touch()
g.update(owner_event=event, candidate=lambda: ({'InvocationID':'original'}, 'a'*64, 'identity'),
         fields=lambda *_: {'InvocationID':'original'} if not (root/'lease').exists() else value,
         active=lambda _: 'identity', ctl=command, restore=restore, notify=notify)
api['watch'](root, owner)
'''


class Events(unittest.TestCase):
    def scenario(self, mode, kill_owner=False):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            root.chmod(0o700)
            runner = root / "runner.py"
            runner.write_text(RUNNER)
            supervisor = subprocess.Popen(["/usr/bin/sleep", "15"])
            worker = None
            try:
                start = API["start_time"](supervisor.pid)
                worker = subprocess.Popen(["/usr/bin/python3", "-I", "-B", str(runner),
                    str(ROOT / "platform/armada/manager-session.py"), str(root), str(supervisor.pid), str(start), mode], stderr=subprocess.PIPE, text=True)
                ready = root / ("stopping" if mode == "inflight" else "ready")
                until = time.monotonic() + 3
                while not ready.exists() and worker.poll() is None and time.monotonic() < until:
                    time.sleep(.01)
                if mode not in {"timeout", "notify-failure"}:
                    self.assertTrue(ready.exists(), worker.stderr.read() if worker.poll() is not None else mode)
                    # Core generations do not participate in this lifetime.
                    subprocess.run(["/usr/bin/true"], check=True)
                    if kill_owner:
                        supervisor.kill()
                        supervisor.wait(timeout=2)
                    else:
                        worker.send_signal(signal.SIGUSR1)
                _, error = worker.communicate(timeout=4)
                expected = 1 if mode in {"failed-recovery", "timeout", "notify-failure"} else 0
                self.assertEqual(worker.returncode, expected, error)
                self.assertEqual((root / "trace").read_text().splitlines(), ["stop", "restore"])
                self.assertEqual((root / "lease").exists(), mode == "failed-recovery")
            finally:
                if worker is not None and worker.poll() is None:
                    worker.kill(); worker.communicate()
                if supervisor.poll() is None:
                    supervisor.kill(); supervisor.wait()

    def test_normal_exit_and_core_generations_share_one_pause(self):
        self.scenario("normal")

    def test_supervisor_sigkill_triggers_pidfd_restore(self):
        self.scenario("normal", kill_owner=True)

    def test_owner_death_during_stop_and_stop_timeout_still_restore(self):
        self.scenario("inflight", kill_owner=True)
        self.scenario("timeout")

    def test_stopped_service_with_lost_ready_is_restored(self):
        self.scenario("notify-failure")

    def test_failed_recovery_preserves_durable_responsibility(self):
        self.scenario("failed-recovery")


if __name__ == "__main__":
    unittest.main()
