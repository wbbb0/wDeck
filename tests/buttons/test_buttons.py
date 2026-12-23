#!/usr/bin/env python3
"""Exercise chassis button policy with synthetic records and private file descriptors."""

import ctypes
import errno
import importlib.util
import io
import os
import queue
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "platform/armada/buttons.py"
SPEC = importlib.util.spec_from_file_location("wdeck_buttons", SCRIPT)
buttons = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = buttons
SPEC.loader.exec_module(buttons)

POWER, LID = buttons.POWER, buttons.LID
UP, DOWN = buttons.VOLUME_UP, buttons.VOLUME_DOWN


def ev(event_type, code, value, when):
    sec = int(when)
    micros = round((when - sec) * 1_000_000)
    return buttons.INPUT_EVENT.pack(sec, micros, event_type, code, value)


def record(source, value, when=None):
    when = buttons.boottime() if when is None else when
    return ev(source.event_type, source.code, value, when) + ev(buttons.EV_SYN, buttons.SYN_REPORT, 0, when)


class PolicyTest(unittest.TestCase):
    def setUp(self):
        self.actions = []
        self.policy = buttons.Buttons(self.actions.append)
        for source in (POWER, LID, UP, DOWN):
            self.policy.replace(source, False)

    def test_short_power_requires_a_fresh_press_and_release(self):
        self.policy.event(POWER, 0, 2)
        self.policy.event(POWER, 2, 3)
        self.policy.event(POWER, 1, 4)
        self.policy.event(POWER, 1, 4.5)
        self.assertEqual(self.actions, [])
        self.policy.event(POWER, 0, 4.9)
        self.policy.tick(8)
        self.assertEqual(self.actions, [b"suspend\n"])

    def test_long_power_fires_once_and_consumes_release(self):
        self.policy.event(POWER, 1, 2)
        self.policy.tick(2.99)
        self.assertEqual(self.actions, [])
        self.policy.tick(3)
        self.policy.event(POWER, 2, 4)
        self.policy.tick(5)
        self.policy.event(POWER, 0, 6)
        self.assertEqual(self.actions, [b"power-menu\n"])

    def test_buffered_long_release_uses_kernel_event_timestamp(self):
        self.policy.event(POWER, 1, 2)
        self.policy.event(POWER, 0, 3)
        self.policy.tick(4)
        self.assertEqual(self.actions, [b"power-menu\n"])

    def test_lid_close_cancels_power_and_requires_reopening(self):
        self.policy.event(POWER, 1, 2)
        self.policy.event(LID, 1, 2.5)
        self.policy.tick(4)
        self.policy.event(POWER, 0, 4)
        self.policy.event(LID, 1, 5)
        self.policy.event(POWER, 1, 6)
        self.policy.event(POWER, 0, 7)
        self.policy.event(LID, 0, 8)
        self.policy.event(LID, 1, 9)
        self.assertEqual(self.actions, [b"lid-close\n", b"lid-close\n"])

    def test_lid_queue_processed_first_cannot_enable_an_older_power_press(self):
        self.policy.event(LID, 1, 2)
        self.policy.event(LID, 0, 5)
        self.policy.event(POWER, 1, 3)
        self.policy.event(POWER, 0, 4)
        self.policy.event(POWER, 1, 6)
        self.policy.event(POWER, 0, 6.5)
        self.assertEqual(self.actions, [b"lid-close\n", b"suspend\n"])

    def test_held_startup_and_disconnection_do_not_emit(self):
        self.policy.replace(POWER, True)
        self.policy.tick(2)
        self.policy.event(POWER, 0, 3)
        self.policy.event(POWER, 1, 4)
        self.policy.replace(POWER)
        self.policy.tick(5)
        self.policy.replace(POWER, True)
        self.policy.event(POWER, 0, 6)
        self.policy.replace(LID, True)
        self.policy.event(LID, 1, 7)
        self.assertEqual(self.actions, [])

    def test_unavailable_lid_blocks_power_without_blocking_volume(self):
        self.policy.replace(LID)
        self.policy.event(POWER, 1, 2)
        self.policy.event(POWER, 0, 3)
        self.policy.event(DOWN, 1, 4)
        self.assertEqual(self.actions, [b"volume-down\n"])

    def test_volume_repeats_only_after_a_fresh_press_and_at_bounded_rate(self):
        self.policy.replace(UP, True)
        self.policy.event(UP, 2, 2)
        self.policy.event(UP, 0, 3)
        self.policy.event(UP, 1, 4)
        self.policy.event(UP, 2, 4.10)
        self.policy.event(UP, 1, 4.15)
        self.policy.event(DOWN, 1, 4.15)
        self.policy.event(UP, 2, 4.20)
        self.policy.event(UP, 0, 5)
        self.policy.event(UP, 2, 6)
        self.assertEqual(self.actions, [b"volume-up\n", b"volume-down\n", b"volume-up\n"])

    def test_resume_consumes_wake_press_and_leaves_volume_live(self):
        self.policy.event(POWER, 1, 2)
        self.policy.resumed(3)
        self.policy.tick(3)
        self.policy.event(POWER, 0, 3.1)
        self.policy.event(POWER, 1, 3.2)
        self.policy.event(POWER, 0, 4.2)
        self.policy.event(LID, 1, 3.3)
        self.policy.event(UP, 1, 3.4)
        self.policy.event(LID, 0, 4.5)
        self.policy.event(POWER, 1, 5)
        self.policy.event(POWER, 0, 5.5)
        self.assertEqual(self.actions, [b"volume-up\n", b"suspend\n"])


class DeviceTest(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.devices = buttons.LinuxDevices()
        self.devices.sys_input = root / "class"
        self.devices.sys_platform = root / "devices/platform"
        self.devices.directory = root / "input"
        self.devices.sys_input.mkdir()
        self.devices.directory.mkdir()

    def node(self, index, name, bus, capability="4000000000000 0", physical=True):
        path = self.devices.sys_platform if physical else self.devices.sys_platform.parent / "virtual"
        event_name = f"event{index}"
        device = path / f"test{index}" / "input"
        (device / event_name).mkdir(parents=True)
        (device / "name").write_text(name)
        (device / "id").mkdir()
        (device / "id/bustype").write_text(bus)
        (device / "capabilities").mkdir()
        (device / "capabilities/key").write_text(capability)
        (device / "capabilities/sw").write_text("1")
        (device / event_name / "dev").write_text(f"13:{index + 64}")
        (self.devices.sys_input / event_name).symlink_to(device / event_name)
        (self.devices.directory / event_name).touch()

    def metadata(self, path):
        index = int(path.name.removeprefix("event"))
        return SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=os.makedev(13, index + 64), st_ino=index)

    def test_scan_only_accepts_exact_platform_source_bus_and_capability(self):
        self.node(0, "pmic_pwrkey", "0000", "10000000000000 0")
        self.node(1, "pmic_resin", "0000")
        self.node(2, "gpio-keys", "0003", "8000000000000 0")
        self.node(3, "gpio-keys", "0019", "8000000000000 0", physical=False)
        self.node(4, "gpio-keys", "0019", "1 0")
        self.node(5, "gpio-keys-lid", "0019")
        self.node(6, "gpio-keys-like-device", "0019", "8000000000000 0")
        with patch.object(Path, "lstat", autospec=True, side_effect=self.metadata):
            found = self.devices.scan((POWER, LID, UP, DOWN))
        self.assertEqual(set(found), {POWER, LID, DOWN})
        self.assertEqual(found[POWER].path.name, "event0")

    def test_duplicate_sources_and_regular_nodes_are_rejected(self):
        self.node(0, "pmic_resin", "0000")
        self.node(1, "pmic_resin", "0000")
        self.assertEqual(self.devices.scan((DOWN,)), {})
        with patch.object(Path, "lstat", autospec=True, side_effect=self.metadata):
            self.assertEqual(self.devices.scan((DOWN,)), {})

    def test_open_is_readonly_confirms_identity_and_filters_only_requested_code(self):
        node = buttons.Node(Path("event5"), Path("sys_event5"), 66, 5)
        requests = []

        def ioctl(fd, request, arg):
            self.assertEqual(fd, 19)
            number = request & 0xFF
            requests.append(number)
            if number == 0x06:
                arg[: len(UP.name)] = UP.name.encode()
            elif number == 0x02:
                arg[:2] = UP.bus.to_bytes(2, sys.byteorder)
            elif number == 0x93:
                event_type, size, pointer = buttons.INPUT_MASK.unpack(arg)
                bit = UP.code if event_type == UP.event_type else UP.event_type
                self.assertIn(event_type, (UP.event_type, buttons.EV_SYN))
                if size % ctypes.sizeof(ctypes.c_ulong):
                    raise OSError(errno.EINVAL, "unaligned kernel bitmap")
                self.assertEqual(size, 16 if event_type == UP.event_type else 8)
                self.assertEqual(int.from_bytes(ctypes.string_at(pointer, size), sys.byteorder), 1 << bit)
            elif number == 0x18:
                self.assertEqual(len(arg), 16)
                arg[:] = (1 << UP.code).to_bytes(len(arg), sys.byteorder)

        file_stat = SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=66, st_ino=5)
        with patch.object(os, "open", return_value=19) as opening, patch.object(os, "fstat", return_value=file_stat), patch.object(buttons.fcntl, "ioctl", side_effect=ioctl):
            self.assertEqual(self.devices.open(UP, node), (19, True))
            self.assertEqual(opening.call_args.args, (node.path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW))
        self.assertEqual(requests, [0x06, 0x02, 0x93, 0x93, 0xA0, 0x18])

    def test_failed_mask_never_falls_back_to_unfiltered_read(self):
        node = buttons.Node(Path("event5"), Path("sys_event5"), 66, 5)
        file_stat = SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=66, st_ino=5)

        def ioctl(fd, request, arg):
            number = request & 0xFF
            if number == 0x06:
                arg[: len(POWER.name)] = POWER.name.encode()
            elif number == 0x93:
                raise OSError("test mask failure")

        with patch.object(os, "open", return_value=19), patch.object(os, "fstat", return_value=file_stat), patch.object(buttons.fcntl, "ioctl", side_effect=ioctl), patch.object(os, "close") as closing:
            with self.assertRaisesRegex(OSError, "test mask failure"):
                self.devices.open(POWER, node)
            closing.assert_called_once_with(19)

    def test_probe_reports_unavailable_sources_on_stderr_only(self):
        error = OSError(errno.EINVAL, "event code mask: Invalid argument")
        stderr, stdout = io.StringIO(), io.StringIO()
        with patch.object(self.devices, "scan", return_value={POWER: object()}), patch.object(self.devices, "open", side_effect=error), patch.object(sys, "stderr", stderr), patch.object(sys, "stdout", stdout):
            self.assertEqual(buttons.probe(self.devices, (POWER, LID)), 2)
        self.assertIn("pmic_pwrkey: [Errno 22] event code mask", stderr.getvalue())
        self.assertIn("gpio-keys-lid: discovery", stderr.getvalue())
        self.assertEqual(stdout.getvalue(), "")


class StreamTest(unittest.TestCase):
    def test_syn_dropped_snapshot_discards_the_rest_of_the_batch(self):
        actions = []
        policy = buttons.Buttons(actions.append)
        policy.replace(LID, False)
        policy.replace(POWER, False)
        rfd, wfd = os.pipe2(os.O_NONBLOCK)
        self.addCleanup(os.close, rfd)
        self.addCleanup(os.close, wfd)
        stream = buttons.EvdevStream(POWER, rfd, None)
        os.write(wfd, record(POWER, 1, 2))
        stream.consume(policy)
        os.write(wfd, ev(buttons.EV_SYN, buttons.SYN_DROPPED, 0, 2.5) + record(POWER, 0, 2.6) + record(POWER, 1, 3))
        with patch.object(buttons, "snapshot", return_value=True) as snapshot:
            stream.consume(policy)
            snapshot.assert_called_once_with(rfd, POWER)
        os.write(wfd, record(POWER, 0, 4) + record(POWER, 1, 5) + record(POWER, 0, 5.2))
        stream.consume(policy)
        self.assertEqual(actions, [b"suspend\n"])

    def test_unknown_events_do_not_contribute_to_the_action_stream(self):
        actions = []
        policy = buttons.Buttons(actions.append)
        policy.replace(UP, False)
        rfd, wfd = os.pipe()
        self.addCleanup(os.close, rfd)
        self.addCleanup(os.close, wfd)
        os.write(wfd, record(POWER, 1, 1) + record(DOWN, 1, 1) + ev(buttons.EV_KEY, 30, 1, 1) + record(UP, 1, 1))
        buttons.EvdevStream(UP, rfd, None).consume(policy)
        self.assertEqual(actions, [b"volume-up\n"])


class PipeDevices:
    def __init__(self, directory):
        self.directory = directory
        self.endpoints = {}
        self.opens = queue.Queue()
        self.scans = 0

    def insert(self, source, filename, initial=False):
        path = self.directory / filename
        read, write = os.pipe2(os.O_NONBLOCK)
        self.endpoints[source] = (path, read, write, initial)
        path.touch()
        return write

    def remove(self, source):
        path, read, write, _ = self.endpoints.pop(source)
        path.unlink()
        os.close(read)
        os.close(write)

    def scan(self, wanted):
        self.scans += 1
        return {source: Path(self.endpoints[source][0]) for source in wanted if source in self.endpoints}

    def open(self, source, node):
        _, read, _, initial = self.endpoints[source]
        self.opens.put(source)
        return os.dup(read), initial


class BridgeTest(unittest.TestCase):
    def setUp(self):
        path = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.devices = PipeDevices(path)
        self.addCleanup(self.cleanup_devices)
        self.actions = queue.Queue()
        self.parent = subprocess.Popen([sys.executable, "-I", "-c", "import time; time.sleep(30)"])
        self.addCleanup(self.stop_parent)
        self.parent_fd = os.pidfd_open(self.parent.pid)
        self.stdin, self.stdin_writer = os.pipe2(os.O_NONBLOCK)
        self.addCleanup(os.close, self.parent_fd)
        self.addCleanup(os.close, self.stdin)
        self.addCleanup(self.close_stdin)
        self.errors = queue.Queue()
        self.delta = 0.0
        self.thread = None

    def close_stdin(self):
        if self.stdin_writer is not None:
            os.close(self.stdin_writer)
            self.stdin_writer = None

    def stop_parent(self):
        self.parent.terminate()
        self.parent.wait(timeout=2)

    def cleanup_devices(self):
        for source in list(self.devices.endpoints):
            self.devices.remove(source)

    def start(self, wanted):
        self.bridge = buttons.Bridge(self.devices, wanted, self.actions.put, sleep_delta=lambda: self.delta)

        def run():
            try:
                self.bridge.run(self.stdin, self.parent_fd)
            except BaseException as error:
                self.errors.put(error)

        self.thread = threading.Thread(target=run, daemon=True)
        self.thread.start()
        self.addCleanup(self.finish)

    def finish(self):
        self.close_stdin()
        self.assert_stopped()

    def assert_stopped(self):
        self.thread.join(timeout=2)
        self.assertFalse(self.thread.is_alive())
        if not self.errors.empty():
            raise self.errors.get_nowait()

    def test_hotplug_replaces_held_device_and_recovers_without_busy_polling(self):
        previous = self.devices.insert(UP, "event1")
        self.start((UP,))
        self.assertIs(self.devices.opens.get(timeout=2), UP)
        os.write(previous, record(UP, 1))
        self.assertEqual(self.actions.get(timeout=2), b"volume-up\n")
        scans = self.devices.scans
        time.sleep(0.05)
        self.assertEqual(self.devices.scans, scans)
        self.devices.remove(UP)
        replacement = self.devices.insert(UP, "event7", initial=True)
        self.assertIs(self.devices.opens.get(timeout=2), UP)
        os.write(replacement, record(UP, 2) + record(UP, 0) + record(UP, 1))
        self.assertEqual(self.actions.get(timeout=2), b"volume-up\n")
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.05)

    def test_running_bridge_wakes_on_sparse_held_power_and_eof_cancels_pending(self):
        write = self.devices.insert(POWER, "event1")
        self.devices.insert(LID, "event2")
        self.start((POWER, LID))
        self.assertEqual({self.devices.opens.get(timeout=2), self.devices.opens.get(timeout=2)}, {POWER, LID})
        os.write(write, record(POWER, 1))
        self.assertEqual(self.actions.get(timeout=2), b"power-menu\n")
        os.write(write, record(POWER, 0) + record(POWER, 1))
        self.finish()
        self.assertTrue(self.actions.empty())

    def test_power_key_after_resume_is_consumed_by_the_event_loop(self):
        write = self.devices.insert(POWER, "event1")
        self.devices.insert(LID, "event2")
        volume = self.devices.insert(UP, "event3")
        self.start((POWER, LID, UP))
        for _ in range(3):
            self.devices.opens.get(timeout=2)
        self.delta = 2.0
        os.write(write, record(POWER, 1) + record(POWER, 0))
        os.write(volume, record(UP, 1))
        self.assertEqual(self.actions.get(timeout=2), b"volume-up\n")
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.05)

    def test_parent_death_stops_when_stdin_write_end_is_still_open(self):
        self.start((UP,))
        self.stop_parent()
        self.assert_stopped()
        self.assertIsNotNone(self.stdin_writer)


class EntryTest(unittest.TestCase):
    def test_explicit_groups_require_managed_environment_and_direct_parent(self):
        command = [sys.executable, "-I", "-B", str(SCRIPT)]
        env = dict(os.environ, WDECK_MANAGED="0")
        default = subprocess.run(command, input=b"", capture_output=True, env=env, timeout=3)
        blocked = subprocess.run(command + ["--power"], input=b"", capture_output=True, env=env, timeout=3)
        env["WDECK_MANAGED"] = "1"
        wrong_parent = subprocess.run(command + ["--volume", "--parent-pid", "1"], input=b"", capture_output=True, env=env, timeout=3)
        self.assertEqual((default.returncode, blocked.returncode, wrong_parent.returncode), (0, 2, 2))
        self.assertEqual(default.stdout + blocked.stdout + wrong_parent.stdout, b"")

    def test_closed_or_full_output_pipe_fails_without_waiting(self):
        rfd, wfd = os.pipe2(os.O_NONBLOCK)
        self.addCleanup(os.close, wfd)
        with patch.object(sys.stdout, "fileno", return_value=wfd):
            try:
                with self.assertRaises(BlockingIOError):
                    while True:
                        os.write(wfd, b"x" * 4096)
                with self.assertRaises(buttons.OutputClosed):
                    buttons.emit_request(b"volume-up\n")
            finally:
                os.close(rfd)
            with self.assertRaises(buttons.OutputClosed):
                buttons.emit_request(b"volume-up\n")


if __name__ == "__main__":
    unittest.main(verbosity=2)
