#!/usr/bin/env python3
"""Exercise chassis button policy with synthetic records and private file descriptors."""

import ctypes
import errno
import importlib.util
import io
import json
import os
import queue
import signal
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

CONTROLLER_SPEC = importlib.util.spec_from_file_location("wdeck_controller", SCRIPT.with_name("controller.py"))
controller = importlib.util.module_from_spec(CONTROLLER_SPEC)
CONTROLLER_SPEC.loader.exec_module(controller)

POWER, LID = buttons.POWER, buttons.LID
UP, DOWN = buttons.VOLUME_UP, buttons.VOLUME_DOWN


def event_us(when):
    sec = int(when)
    return sec * 1_000_000 + round((when - sec) * 1_000_000)


def power_down(when):
    return f"power-down {event_us(when)}\n".encode("ascii")


def ev(event_type, code, value, when):
    sec, micros = divmod(event_us(when), 1_000_000)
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

    def event(self, source, value, when):
        self.policy.event(source, value, event_us(when))

    def test_short_power_requires_a_fresh_press_and_release(self):
        self.event(POWER, 0, 2)
        self.event(POWER, 2, 3)
        self.event(POWER, 1, 4)
        self.event(POWER, 1, 4.5)
        self.assertEqual(self.actions, [power_down(4)])
        self.event(POWER, 0, 4.9)
        self.policy.tick(8)
        self.assertEqual(self.actions, [power_down(4), b"power-up\n"])

    def test_long_power_fires_once_and_consumes_release(self):
        self.event(POWER, 1, 2)
        self.policy.tick(2.99)
        self.assertEqual(self.actions, [power_down(2)])
        self.policy.tick(3)
        self.event(POWER, 2, 4)
        self.policy.tick(5)
        self.event(POWER, 0, 6)
        self.assertEqual(self.actions, [power_down(2), b"power-menu\n"])

    def test_buffered_long_release_uses_kernel_event_timestamp(self):
        self.event(POWER, 1, 2)
        self.event(POWER, 0, 3)
        self.policy.tick(4)
        self.assertEqual(self.actions, [power_down(2), b"power-menu\n"])

    def test_lid_close_cancels_power_and_requires_reopening(self):
        self.event(POWER, 1, 2)
        self.event(LID, 1, 2.5)
        self.policy.tick(4)
        self.event(POWER, 0, 4)
        self.event(LID, 1, 5)
        self.event(POWER, 1, 6)
        self.event(POWER, 0, 7)
        self.event(LID, 0, 8)
        self.event(LID, 1, 9)
        self.assertEqual(self.actions, [power_down(2), b"power-cancel\n", b"lid-close\n", b"lid-close\n"])

    def test_lid_queue_processed_first_cannot_enable_an_older_power_press(self):
        self.event(LID, 1, 2)
        self.event(LID, 0, 5)
        self.event(POWER, 1, 3)
        self.event(POWER, 0, 4)
        self.event(POWER, 1, 6)
        self.event(POWER, 0, 6.5)
        self.assertEqual(self.actions, [b"lid-close\n", power_down(6), b"power-up\n"])

    def test_held_startup_and_disconnection_do_not_emit(self):
        self.policy.replace(POWER, True)
        self.policy.tick(2)
        self.event(POWER, 0, 3)
        self.event(POWER, 1, 4)
        self.policy.replace(POWER)
        self.policy.tick(5)
        self.policy.replace(POWER, True)
        self.event(POWER, 0, 6)
        self.policy.replace(LID, True)
        self.event(LID, 1, 7)
        self.assertEqual(self.actions, [power_down(4), b"power-cancel\n"])

    def test_unavailable_lid_blocks_power_without_blocking_volume(self):
        self.policy.replace(LID)
        self.event(POWER, 1, 2)
        self.event(POWER, 0, 3)
        self.event(DOWN, 1, 4)
        self.assertEqual(self.actions, [b"volume-down 4000000\n"])

    def test_volume_timer_is_the_only_repeat_source_and_never_catches_up(self):
        for kernel_repeat in (False, True):
            with self.subTest(kernel_repeat=kernel_repeat):
                actions = []
                policy = buttons.Buttons(actions.append, clock=lambda: 10)
                policy.replace(UP, False)
                policy.event(UP, 1, event_us(2))
                self.assertEqual(actions, [b"volume-up 2000000\n"])
                self.assertAlmostEqual(policy.volume_deadline, 10.36)
                if kernel_repeat:
                    for at in (10.1, 10.2, 10.3, 10.35):
                        policy.event(UP, 2, event_us(at))
                        policy.event(UP, 1, event_us(at))
                policy.tick(10.359)
                self.assertEqual(actions, [b"volume-up 2000000\n"])
                policy.tick(policy.volume_deadline)
                self.assertAlmostEqual(policy.volume_deadline, 10.48)
                policy.tick(10.479)
                self.assertEqual(actions, [b"volume-up 2000000\n", b"volume-repeat 10360000\n"])
                policy.tick(90)
                policy.tick(90)
                self.assertAlmostEqual(policy.volume_deadline, 90.12)
                policy.event(UP, 0, event_us(90.12))
                policy.tick(91)
                self.assertIsNone(policy.volume_deadline)
                self.assertEqual(actions, [b"volume-up 2000000\n", b"volume-repeat 10360000\n",
                                           b"volume-repeat 90000000\n", b"volume-stop\n"])

    def test_volume_startup_and_direction_change_require_a_fresh_press(self):
        self.policy.replace(UP, True)
        self.event(UP, 2, 2)
        self.policy.tick(2)
        self.event(UP, 0, 3)
        self.event(UP, 1, 4)
        self.event(UP, 2, 4.10)
        self.event(UP, 1, 4.15)
        self.event(DOWN, 1, 4.15)
        self.event(UP, 2, 4.20)
        self.policy.tick(4.36)
        self.assertEqual(self.actions, [b"volume-up 4000000\n", b"volume-down 4150000\n"])
        self.policy.tick(4.52)
        self.event(DOWN, 0, 5)
        self.event(UP, 2, 6)
        self.policy.tick(6)
        self.assertIsNone(self.policy.volume_deadline)
        self.event(UP, 0, 6.1)
        self.event(UP, 1, 6.2)
        self.assertEqual(self.actions, [b"volume-up 4000000\n", b"volume-down 4150000\n",
                                        b"volume-repeat 4520000\n", b"volume-stop\n", b"volume-up 6200000\n"])

    def test_volume_resume_discards_buffered_and_still_held_presses(self):
        self.event(UP, 1, 2)
        self.policy.resumed(5)
        self.event(UP, 2, 5.1)
        self.event(DOWN, 1, 4)
        self.policy.tick(6)
        self.assertEqual(self.actions, [b"volume-up 2000000\n", b"volume-lost\n"])
        self.event(DOWN, 0, 6.1)
        self.event(DOWN, 1, 6.2)
        self.event(UP, 0, 6.3)
        self.policy.tick(7)
        self.event(LID, 1, 7.1)
        self.policy.tick(8)
        self.assertEqual(self.actions[2:], [b"volume-down 6200000\n", b"volume-repeat 7000000\n",
                                           b"volume-stop\n", b"lid-close\n"])

    def test_resume_consumes_wake_press_and_leaves_volume_live(self):
        self.event(POWER, 1, 2)
        self.policy.resumed(3)
        self.policy.tick(3)
        self.event(POWER, 0, 3.1)
        self.event(POWER, 1, 3.2)
        self.event(POWER, 0, 4.2)
        self.event(LID, 1, 3.3)
        self.event(UP, 1, 3.4)
        self.event(LID, 0, 4.5)
        self.event(POWER, 1, 5)
        self.event(POWER, 0, 5.5)
        self.assertEqual(self.actions, [power_down(2), b"power-cancel\n", b"volume-lost\n",
                                        b"volume-up 3400000\n", power_down(5), b"power-up\n"])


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
    def test_power_down_keeps_the_raw_kernel_microsecond_timestamp(self):
        actions = []
        policy = buttons.Buttons(actions.append, require_lid=False)
        policy.replace(POWER, False)
        rfd, wfd = os.pipe()
        self.addCleanup(os.close, rfd)
        self.addCleanup(os.close, wfd)
        # At this uptime a conversion through float loses the original microsecond.
        os.write(wfd, buttons.INPUT_EVENT.pack(9_000_000_000, 1, buttons.EV_KEY, POWER.code, 1))
        buttons.EvdevStream(POWER, rfd, None).consume(policy)
        self.assertEqual(actions, [b"power-down 9000000000000001\n"])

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
        self.assertEqual(actions, [power_down(2), b"power-cancel\n", power_down(5), b"power-up\n"])

    def test_unknown_events_do_not_contribute_to_the_action_stream(self):
        actions = []
        policy = buttons.Buttons(actions.append)
        policy.replace(UP, False)
        rfd, wfd = os.pipe()
        self.addCleanup(os.close, rfd)
        self.addCleanup(os.close, wfd)
        os.write(wfd, record(POWER, 1, 1) + record(DOWN, 1, 1) + ev(buttons.EV_KEY, 30, 1, 1) + record(UP, 1, 1))
        buttons.EvdevStream(UP, rfd, None).consume(policy)
        self.assertEqual(actions, [b"volume-up 1000000\n"])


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

    def start(self, wanted, power_handoff=False, *, power_sources=(POWER, LID)):
        self.bridge = buttons.Bridge(
            self.devices, wanted, self.actions.put,
            sleep_delta=lambda: self.delta, power_handoff=power_handoff, power_sources=power_sources,
        )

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

    def expect_volume(self, action):
        message = self.actions.get(timeout=2)
        self.assertRegex(message, b"^" + action + rb" [0-9]+\n$")

    def test_hotplug_replaces_held_device_and_recovers_without_busy_polling(self):
        previous = self.devices.insert(UP, "event1")
        self.start((UP,))
        self.assertIs(self.devices.opens.get(timeout=2), UP)
        os.write(previous, record(UP, 1))
        self.expect_volume(b"volume-up")
        scans = self.devices.scans
        time.sleep(0.05)
        self.assertEqual(self.devices.scans, scans)
        self.devices.remove(UP)
        replacement = self.devices.insert(UP, "event7", initial=True)
        self.assertIs(self.devices.opens.get(timeout=2), UP)
        self.assertEqual(self.actions.get(timeout=2), b"volume-lost\n")
        os.write(replacement, record(UP, 2) + record(UP, 0) + record(UP, 1))
        self.expect_volume(b"volume-up")
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.05)

    def test_sparse_volume_hold_wakes_selector_and_release_cancels(self):
        write = self.devices.insert(DOWN, "event1")
        self.start((DOWN,))
        self.devices.opens.get(timeout=2)
        os.write(write, record(DOWN, 1))
        self.expect_volume(b"volume-down")
        self.expect_volume(b"volume-repeat")
        os.write(write, record(DOWN, 0))
        self.assertEqual(self.actions.get(timeout=2), b"volume-stop\n")
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.18)

    def test_volume_release_past_first_read_wins_deadline(self):
        write = self.devices.insert(UP, "event1")
        now = 1.0
        bridge = buttons.Bridge(self.devices, (UP,), self.actions.put, clock=lambda: now)
        with buttons.selectors.DefaultSelector() as selector:
            bridge.scan(selector)
            try:
                bridge.buttons.event(UP, 1, event_us(1))
                now = 3.0
                os.write(write, record(UP, 2, 2) * 64 + record(UP, 0, 3))
                take = selector.select
                def ready(timeout):
                    if bridge.buttons.volume_deadline is None:
                        return [(SimpleNamespace(data="parent"), None)]
                    return take(timeout)
                with patch.object(selector, "select", ready):
                    bridge.loop(selector, self.stdin)
                self.assertEqual(list(self.actions.queue), [b"volume-up 1000000\n", b"volume-stop\n"])
            finally:
                bridge.close_stream(selector, UP)
                bridge.close_watch(selector)

    def test_volume_drop_requires_release_after_resync(self):
        write = self.devices.insert(UP, "event1")
        self.start((UP,))
        self.devices.opens.get(timeout=2)
        os.write(write, record(UP, 1))
        self.expect_volume(b"volume-up")
        with patch.object(buttons, "snapshot", return_value=True):
            os.write(write, ev(buttons.EV_SYN, buttons.SYN_DROPPED, 0, 1)
                     + record(UP, 0) + record(UP, 1))
            self.assertEqual(self.actions.get(timeout=2), b"volume-lost\n")
            with self.assertRaises(queue.Empty):
                self.actions.get(timeout=0.4)
        os.write(write, record(UP, 2) + record(UP, 0) + record(UP, 1))
        self.expect_volume(b"volume-up")

    def test_prequeued_quick_taps_across_both_fds_follow_kernel_order(self):
        up = self.devices.insert(UP, "event1")
        down = self.devices.insert(DOWN, "event2")
        os.write(up, record(UP, 1, 1) + record(UP, 0, 1.1) + record(UP, 1, 1.4) + record(UP, 0, 1.5))
        os.write(down, record(DOWN, 1, 1.2) + record(DOWN, 0, 1.3))
        self.start((UP, DOWN))
        for action in (b"volume-up 1000000\n", b"volume-down 1200000\n", b"volume-up 1400000\n"):
            self.assertEqual(self.actions.get(timeout=2), action)
            self.assertEqual(self.actions.get(timeout=2), b"volume-stop\n")

    def test_running_bridge_wakes_on_sparse_held_power_and_eof_cancels_pending(self):
        write = self.devices.insert(POWER, "event1")
        self.devices.insert(LID, "event2")
        self.start((POWER, LID))
        self.assertEqual({self.devices.opens.get(timeout=2), self.devices.opens.get(timeout=2)}, {POWER, LID})
        pressed = buttons.boottime()
        os.write(write, record(POWER, 1, pressed))
        self.assertEqual(self.actions.get(timeout=2), power_down(pressed))
        self.assertEqual(self.actions.get(timeout=2), b"power-menu\n")
        pressed = buttons.boottime()
        os.write(write, record(POWER, 0, pressed) + record(POWER, 1, pressed))
        self.assertEqual(self.actions.get(timeout=2), power_down(pressed))
        self.finish()
        self.assertEqual(self.actions.get(timeout=2), b"power-cancel\n")
        self.assertTrue(self.actions.empty())

    def test_power_key_after_resume_is_consumed_by_the_event_loop(self):
        write = self.devices.insert(POWER, "event1")
        self.devices.insert(LID, "event2")
        volume = self.devices.insert(UP, "event3")
        self.start((POWER, LID, UP))
        for _ in range(3):
            self.devices.opens.get(timeout=2)
        os.write(volume, record(UP, 1))
        self.expect_volume(b"volume-up")
        self.delta = 2.0
        os.write(write, record(POWER, 1) + record(POWER, 0))
        self.assertEqual(self.actions.get(timeout=2), b"volume-lost\n")
        os.write(volume, record(UP, 0) + record(UP, 1))
        self.expect_volume(b"volume-up")
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.05)

    def test_parent_death_stops_when_stdin_write_end_is_still_open(self):
        self.start((UP,))
        self.stop_parent()
        self.assert_stopped()
        self.assertIsNotNone(self.stdin_writer)

    def test_leased_bridge_stops_when_its_lid_source_is_lost(self):
        self.devices.insert(POWER, "event1")
        self.devices.insert(LID, "event2")
        self.start((POWER, LID), power_handoff=True)
        for _ in range(2):
            self.devices.opens.get(timeout=2)
        self.assertEqual(self.actions.get(timeout=2), b"power-ready\n")
        self.devices.remove(LID)
        self.assertIsInstance(self.errors.get(timeout=2), buttons.HandoffLost)
        self.assert_stopped()
        self.assertEqual(self.actions.get_nowait(), b"power-lost\n")
        self.assertTrue(self.actions.empty())

    def test_missing_required_source_never_grants_a_power_wake_path(self):
        self.devices.insert(POWER, "event1")
        self.start((POWER, LID), power_handoff=True)
        self.assertIsInstance(self.errors.get(timeout=2), buttons.HandoffLost)
        self.assert_stopped()
        self.assertTrue(self.actions.empty())

    def test_odin_bridge_emits_short_and_long_press_and_stops_when_power_is_lost(self):
        write = self.devices.insert(POWER, "event1", initial=True)
        self.start((POWER,), power_handoff=True, power_sources=(POWER,))
        self.assertIs(self.devices.opens.get(timeout=2), POWER)
        self.assertEqual(self.actions.get(timeout=2), b"power-ready\n")
        pressed = buttons.boottime()
        os.write(write, record(POWER, 0, pressed) + record(POWER, 1, pressed) + record(POWER, 0, pressed))
        self.assertEqual(self.actions.get(timeout=2), power_down(pressed))
        self.assertEqual(self.actions.get(timeout=2), b"power-up\n")
        pressed = buttons.boottime()
        os.write(write, record(POWER, 1, pressed))
        self.assertEqual(self.actions.get(timeout=2), power_down(pressed))
        self.assertEqual(self.actions.get(timeout=2), b"power-menu\n")
        self.delta = 2.0
        os.write(write, record(POWER, 0) + record(POWER, 1) + record(POWER, 0))
        with self.assertRaises(queue.Empty):
            self.actions.get(timeout=0.05)
        self.devices.remove(POWER)
        self.assertIsInstance(self.errors.get(timeout=2), buttons.HandoffLost)
        self.assert_stopped()
        self.assertEqual(self.actions.get_nowait(), b"power-lost\n")
        self.assertTrue(self.actions.empty())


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

    def test_probe_requires_lid_only_for_pocket_ds_and_rejects_unknown_handheld(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        devices = PipeDevices(directory)
        for index, source in enumerate((POWER, UP, DOWN), 1):
            devices.insert(source, f"event{index}")
            self.addCleanup(devices.remove, source)
        self.enterContext(patch.dict(os.environ, WDECK_MANAGED="1"))
        self.enterContext(patch.object(sys, "argv", [str(SCRIPT), "--probe", "--power", "--volume"]))
        self.enterContext(patch.object(sys, "stdout", io.StringIO()))
        self.enterContext(patch.object(buttons, "LinuxDevices", return_value=devices))
        for device, status, diagnostic in (
            (buttons.handheld.ODIN_3, 0, ""),
            (buttons.handheld.POCKET_DS, 2, "gpio-keys-lid: discovery"),
        ):
            with (self.subTest(device=device.name),
                  patch.object(buttons.handheld, "detect", return_value=device),
                  patch.object(sys, "stderr", io.StringIO()) as stderr):
                self.assertEqual(buttons.main(), status)
                if diagnostic:
                    self.assertIn(diagnostic, stderr.getvalue())
                else:
                    self.assertEqual(stderr.getvalue(), "")
        with (patch.object(buttons.handheld, "detect", side_effect=RuntimeError("unrecognized board")),
              patch.object(sys, "stderr", io.StringIO()) as stderr):
            self.assertEqual(buttons.main(), 2)
            self.assertIn("unrecognized board", stderr.getvalue())
        self.assertEqual(devices.scans, 2)
        self.assertEqual(sys.stdout.getvalue(), "")

    def test_handoff_probes_required_power_sources_and_preserves_pocket_ds_volume_fallback(self):
        directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        devices = PipeDevices(directory)
        devices.insert(POWER, "event1")
        self.addCleanup(devices.remove, POWER)
        parent = os.getppid()
        self.enterContext(patch.dict(os.environ, WDECK_MANAGED="1"))
        self.enterContext(patch.object(sys, "argv", [
            str(SCRIPT), "--power", "--volume", "--lease", "--parent-pid", str(parent),
        ]))
        read_fd, write_fd = os.pipe()
        stdin = self.enterContext(os.fdopen(read_fd, "rb"))
        stdout = self.enterContext(os.fdopen(write_fd, "wb"))
        self.enterContext(patch.object(sys, "stdin", stdin))
        self.enterContext(patch.object(sys, "stdout", stdout))
        self.enterContext(patch.object(sys, "stderr", io.StringIO()))
        self.enterContext(patch.object(buttons, "LinuxDevices", return_value=devices))
        for device, power_sources, wanted, handoff in (
            (buttons.handheld.ODIN_3, (POWER,), (POWER, UP, DOWN), True),
            (buttons.handheld.POCKET_DS, (POWER, LID), (UP, DOWN), False),
        ):
            with self.subTest(device=device.name):
                with (patch.object(buttons.handheld, "detect", return_value=device),
                      patch.object(buttons, "PowerLease") as lease,
                      patch.object(buttons, "Bridge") as bridge,
                      patch.object(buttons, "emit_request") as emit):
                    lease.return_value.acquire.return_value = True
                    lease.return_value.close.return_value = True
                    self.assertEqual(buttons.main(), 0)
                    lease.assert_called_once_with(require_lid=device.lid)
                    self.assertEqual(lease.return_value.acquire.call_count, int(handoff))
                    self.assertTrue(lease.return_value.close.called)
                    bridge.assert_called_once_with(devices, wanted, emit, power_handoff=handoff,
                                                   power_sources=power_sources)
                    if handoff:
                        emit.assert_not_called()
                    else:
                        emit.assert_called_once_with(b"stock-power\n")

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


class PowerLeaseTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.stock = self.root / "stock"
        self.stock.write_text("active")
        self.calls = []

    def lease(self):
        lease = buttons.PowerLease(self.root)

        def systemctl(verb, *args):
            self.calls.append(verb)
            if verb == "start":
                self.stock.write_text("active")
            return subprocess.CompletedProcess(args, 0, self.stock.read_bytes())

        lease.systemctl = systemctl
        self.addCleanup(lease.close)
        return lease

    def test_sigkill_releases_lock_and_recovers_vendor_before_next_lease(self):
        original = self.lease()
        read, write = os.pipe()
        pid = os.fork()
        if pid == 0:
            try:
                os.close(read)
                original.lock()
                original.write_marker()
                self.stock.write_text("inactive")
                os.write(write, b"y")
                time.sleep(30)
            finally:
                os._exit(2)
        os.close(write)
        with os.fdopen(read, "rb") as ready:
            try:
                self.assertEqual(ready.read(1), b"y")
                replacement = self.lease()
                with self.assertRaises(BlockingIOError):
                    replacement.lock()
                self.assertEqual(original.read_marker()["pid"], pid)
                self.assertEqual(self.stock.read_text(), "inactive")
            finally:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
        replacement = self.lease()
        self.assertTrue(replacement.recover())
        self.assertEqual(self.stock.read_text(), "active")
        self.assertFalse(replacement.marker.exists())
        self.assertEqual(self.calls, ["start", "show"])

    def test_failed_restore_leaves_original_marker_for_the_next_attempt(self):
        original = self.lease()
        original.lock()
        original.write_marker()
        original.systemctl = lambda *args: subprocess.CompletedProcess(args, 1, b"")
        self.assertFalse(original.close())
        record = original.read_marker()
        self.assertEqual(record["pid"], os.getpid())
        replacement = self.lease()
        self.assertFalse(replacement.recover())
        self.assertEqual(replacement.read_marker(), record)
        self.assertEqual(self.calls, [])

    def test_legacy_recovery_requires_explicit_opt_in(self):
        lease = self.lease()
        lease.marker.write_text("active\n")
        lease.marker.chmod(0o600)
        with self.assertRaises(ValueError):
            lease.recover()
        lease.close()
        self.assertTrue(lease.marker.exists())
        self.assertTrue(lease.recover(legacy=True))
        self.assertFalse(lease.marker.exists())
        self.assertEqual(self.calls, ["start", "show"])


class ControllerEvidenceTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.sys = self.root / "sys"
        self.dev = self.root / "dev"
        self.virtual = self.root / "virtual"
        self.sys.mkdir()
        self.dev.mkdir()
        self.virtual.mkdir()
        self.node_meta = Path("/dev/null").stat()
        self.nodes = {}

    def add(self, number, kind, parent):
        name, vendor, product = controller.EVDEV_TARGETS[kind]
        event = f"event{number}"
        node = parent / f"input{number}"
        sys_event = node / event
        sys_event.mkdir(parents=True)
        (node / "id").mkdir()
        (node / "name").write_text(name + "\n")
        (node / "id/vendor").write_text(f"{vendor:04x}\n")
        (node / "id/product").write_text(f"{product:04x}\n")
        dev = self.node_meta.st_rdev
        (sys_event / "dev").write_text(f"{os.major(dev)}:{os.minor(dev)}\n")
        (self.sys / event).symlink_to(sys_event)
        self.nodes[self.dev / event] = self.node_meta

    def scan(self):
        return controller.evdev_targets(self.sys, self.dev, self.virtual)

    def test_only_new_gamepad_and_unique_virtual_keyboard_can_be_published(self):
        self.add(9, "keyboard", self.virtual)
        self.add(11, "xb360", self.root / "physical-usb")
        descriptions = [("keyboard", "InputPlumber Keyboard"), ("mouse", None),
                        ("xb360", "Microsoft X-Box 360 pad")]
        device = SimpleNamespace(model="AYANEO Pocket DS", read=lambda key: {
            "Name": "AYANEO Pocket DS", "InterceptMode": 0, "ProfileName": controller.PROFILE,
        }[key], target_descriptions=lambda: descriptions)
        lstat = Path.lstat
        with patch.object(Path, "lstat", lambda path: self.nodes[path] if path in self.nodes else lstat(path)):
            before = self.scan()
            self.assertEqual(before["xb360"], [])
            self.add(12, "xb360", self.virtual)
            evidence = controller.match_targets(device, before, self.scan)
            self.assertIn("keyboard event9 ", evidence)
            self.assertIn("xb360 event12 ", evidence)
            with self.assertRaisesRegex(RuntimeError, "unique"):
                controller.match_targets(device, self.scan(), self.scan, wait=0.01)
            self.add(13, "xb360", self.virtual)
            with self.assertRaisesRegex(RuntimeError, "unique"):
                controller.match_targets(device, before, self.scan, wait=0.01)

    def test_matching_virtual_name_with_another_id_is_ambiguous(self):
        self.add(9, "keyboard", self.virtual)
        self.add(11, "keyboard", self.virtual)
        (self.virtual / "input11/id/product").write_text("0012\n")
        self.add(12, "xb360", self.virtual)
        lstat = Path.lstat
        with patch.object(Path, "lstat", lambda path: self.nodes[path] if path in self.nodes else lstat(path)):
            self.assertFalse(controller.unique_nodes(self.scan()))


class ControllerReconnectTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.classes = self.root / "class"
        self.platform = self.root / "platform"
        self.journal = self.root / "controller.json"
        self.targets = self.root / "controller-targets"
        self.token = "b" * 32
        self.yaml = f"name: {controller.PROFILE}\ndescription: wdeck-{self.token}\n"
        self.values = {"Name": "AYANEO Pocket DS", "InterceptMode": 0,
                       "PersistentId": "synthetic-pocket-ds", "ProfileName": controller.PROFILE,
                       "ProfilePath": "", "TargetDevices": ["keyboard0", "gamepad0", "mouse0"]}
        self.set_sources(1)
        self.device = SimpleNamespace(
            model="AYANEO Pocket DS", owner=":1.2", bus_id="synthetic-bus",
            properties=lambda: dict(self.values), close=lambda: None,
            profile_yaml=lambda: self.yaml, still_owns_bus=lambda: True,
            target_descriptions=lambda paths: [
                ("keyboard", "InputPlumber Keyboard"), ("mouse", None),
                ("xb360", "Microsoft X-Box 360 pad")],
        )
        self.scan = {
            "keyboard": [("event9", "/sys/devices/virtual/input/input11/event9", 3, 42, 2)],
            "xb360": [("event13", "/sys/devices/virtual/input/input52/event13", 3, 97, 6)],
        }
        source_identity = controller.device_identity
        normalized = lambda device, values: source_identity(device, values, self.classes, self.platform)
        self.enterContext(patch.object(controller, "device_identity", normalized))
        self.lease = {"v": 2, **normalized(self.device, self.values), "token": self.token,
                      "restoring": False, "digest": None}
        self.lease["digest"] = controller.profile_digest(self.device, self.values, self.lease)
        controller.publish(self.journal, json.dumps(self.lease))
        controller.publish(self.targets, "old")

    def set_sources(self, generation, *, different_port=False):
        first = self.platform / "usb/port1"
        second = self.platform / ("usb/external" if different_port else "usb/port2")
        native = first / f"0003:1C4F:0002.{generation:04X}"
        control = second / f"0003:4001:0428.{generation:04X}"
        paths = []
        for n, base, device_name in [(5, native, "AYANEO DEVICE"), (6, control, "AYANEO Controller")]:
            node = base / "input" / f"input{n + generation}"
            node.mkdir(parents=True)
            (node / "name").write_text(device_name)
            event = f"event{n + generation}"
            handle = self.classes / "input" / event
            handle.mkdir(parents=True)
            (handle / "device").symlink_to(node)
            paths.append("/dev/input/" + event)
        hid = f"hidraw{generation}"
        handle = self.classes / "hidraw" / hid
        handle.mkdir(parents=True)
        (handle / "device").symlink_to(control)
        self.values["SourceDevicePaths"] = paths + ["/dev/" + hid]

    def refresh(self, alive=lambda: True):
        return controller.refresh_targets(self.journal, self.targets, self.lease, alive,
                                          lambda: self.device, lambda: self.scan)

    def test_pocket_idle_proof_keeps_sources_bound_to_the_current_lease(self):
        nodes = {self.root / "dev/input" / Path(path).name
                 for path in self.values["SourceDevicePaths"] if path.startswith("/dev/input/")}
        fake = SimpleNamespace(st_mode=stat.S_IFCHR, st_dev=7, st_ino=100, st_rdev=3397)
        original_stat = Path.lstat
        before = (self.journal.read_bytes(), self.targets.read_bytes())
        with (patch.object(controller, "manifest_current", return_value=True),
              patch.object(Path, "lstat", lambda path: fake if path in nodes else original_stat(path))):
            proof = controller.idle_sources(self.device, self.journal, self.targets,
                                            self.classes / "input", self.root / "dev/input")
            self.assertEqual(len(proof.splitlines()), 2)
            self.assertIn("source event6 ", proof)
            self.assertIn("source event7 ", proof)
            self.device.owner = ":1.99"
            with self.assertRaisesRegex(controller.OwnershipChanged, "owner changed"):
                controller.idle_sources(self.device, self.journal, self.targets)
        self.assertEqual((self.journal.read_bytes(), self.targets.read_bytes()), before)

    def test_pocket_imu_is_optional_but_bound_to_the_lease(self):
        node = self.root / "virtual/misc/fastrpc-adsp"
        node.mkdir(parents=True)
        misc = self.classes / "misc/fastrpc-adsp"
        misc.parent.mkdir()
        misc.symlink_to(node)
        paths = self.values["SourceDevicePaths"]
        legacy = controller.device_identity(self.device, self.values)
        paths.insert(1, "/dev/fastrpc-adsp")
        updated = controller.device_identity(self.device, self.values)
        self.assertNotEqual(legacy["sources"], updated["sources"])
        with self.assertRaises(controller.OwnershipChanged):
            controller.demand_identity(self.device, self.values, self.lease)
        lease = {**self.lease, **updated}
        self.set_sources(4)
        with self.assertRaises(controller.OwnershipChanged):
            controller.demand_identity(self.device, self.values, lease)
        self.values["SourceDevicePaths"].append("/dev/fastrpc-adsp")
        controller.demand_identity(self.device, self.values, lease)
        misc.unlink()
        misc.symlink_to(self.platform)
        with self.assertRaisesRegex(controller.OwnershipChanged, "FastRPC"):
            controller.device_identity(self.device, self.values)

    def test_pocket_extra_sources_cannot_replace_the_controller(self):
        original = self.values["SourceDevicePaths"]
        for extra in [["/dev/fastrpc-adsp-secure"], ["/dev/other"], [original[0]],
                      ["/dev/fastrpc-adsp"] * 2]:
            with self.subTest(extra=extra), self.assertRaises(controller.OwnershipChanged):
                controller.device_identity(self.device, {**self.values, "SourceDevicePaths": original + extra})
        with self.assertRaises(controller.SourcesIncomplete):
            controller.device_identity(self.device, {**self.values, "SourceDevicePaths": original[:2]})

    def test_renumbered_nodes_reconnect_with_same_lease_and_sources(self):
        self.set_sources(4)
        self.assertTrue(self.refresh())
        self.assertIn("xb360 event13 /sys/devices/virtual/input/input52/event13", self.targets.read_text())
        self.assertEqual(controller.read_lease(self.journal), self.lease)

    def test_different_owner_profile_sources_or_persistent_id_never_rebind(self):
        for key, alternate in [("PersistentId", "synthetic-other"), ("ProfileName", "Another Profile"),
                               ("InterceptMode", 1)]:
            with self.subTest(key=key):
                old = self.values[key]
                self.values[key] = alternate
                self.assertIsNone(self.refresh())
                self.assertFalse(self.targets.exists())
                self.values[key] = old
                controller.publish(self.targets, "old")
        self.device.owner = ":1.99"
        self.assertIsNone(self.refresh())
        self.assertFalse(self.targets.exists())
        self.device.owner = ":1.2"
        self.device.bus_id = "replacement-bus"
        controller.publish(self.targets, "old")
        self.assertIsNone(self.refresh())
        self.assertFalse(self.targets.exists())
        self.device.bus_id = "synthetic-bus"
        self.yaml += "mapping: []\n"
        controller.publish(self.targets, "old")
        self.assertIsNone(self.refresh())
        self.assertFalse(self.targets.exists())
        self.yaml = self.yaml.replace("mapping: []\n", "")
        self.set_sources(4, different_port=True)
        controller.publish(self.targets, "old")
        self.assertIsNone(self.refresh())
        self.assertFalse(self.targets.exists())

    def test_busy_missing_and_ambiguous_targets_leave_existing_manifest_untouched(self):
        with controller.controller_lock(self.root):
            with self.assertRaises(BlockingIOError):
                self.refresh()
        self.assertIsNone(self.refresh(alive=lambda: False))
        self.assertEqual(self.targets.read_text(), "old")
        self.scan["xb360"].append(self.scan["xb360"][0])
        self.assertFalse(self.refresh())
        self.assertEqual(self.targets.read_text(), "old")
        self.scan["xb360"].clear()
        self.assertFalse(self.refresh())
        self.assertEqual(self.targets.read_text(), "old")
        controller.publish(self.journal, json.dumps({**self.lease, "restoring": True}), replace=True)
        self.assertIsNone(self.refresh())
        self.assertEqual(self.targets.read_text(), "old")

    def test_stock_restore_checks_profile_before_making_changes(self):
        calls = []
        kinds = list(controller.LEASE)
        self.device.read = self.values.__getitem__
        self.device.targets = lambda: tuple(kinds)

        def revert():
            self.assertTrue(controller.read_lease(self.journal)["restoring"])
            calls.append("revert")
            self.values.update(ProfileName="Default", ProfilePath=controller.DEFAULT)

        def set_targets(new_kinds):
            calls.append("targets")
            kinds[:] = new_kinds

        self.device.revert = revert
        self.device.set_targets = set_targets
        self.yaml += "mapping: []\n"
        with self.assertRaises(controller.OwnershipChanged):
            controller.restore(self.device, self.journal)
        self.assertEqual(calls, [])
        self.assertEqual(controller.read_lease(self.journal), self.lease)
        self.yaml = self.yaml.replace("mapping: []\n", "")
        controller.restore(self.device, self.journal)
        self.assertEqual(calls, ["revert", "targets"])
        self.assertFalse(self.journal.exists())

    def test_watch_checks_only_on_input_events_and_stops_when_parent_exits(self):
        checks, attempts = queue.Queue(), queue.Queue()
        stale = threading.Event()
        read_fd, write_fd = os.pipe()
        directory = self.root / "input"
        directory.mkdir()
        event_fd = controller.input_watch(directory)
        self.addCleanup(os.close, read_fd)
        self.addCleanup(os.close, write_fd)
        self.addCleanup(os.close, event_fd)

        def current():
            checks.put(True)
            return not stale.is_set()

        def refresh():
            attempts.put(True)
            return True

        watch = threading.Thread(target=controller.watch_loop, args=(read_fd, event_fd, current, refresh), daemon=True)
        watch.start()
        checks.get(timeout=2)
        with self.assertRaises(queue.Empty):
            checks.get(timeout=0.25)
        (directory / "unrelated").touch()
        checks.get(timeout=2)
        self.assertTrue(attempts.empty())
        stale.set()
        (directory / "event18").touch()
        attempts.get(timeout=2)
        os.write(write_fd, b"x")
        watch.join(timeout=2)
        self.assertFalse(watch.is_alive())


if __name__ == "__main__":
    unittest.main(verbosity=2)
