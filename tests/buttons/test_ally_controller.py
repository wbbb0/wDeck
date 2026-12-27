#!/usr/bin/env python3
"""Isolated Ally controller evidence, lease, and signal regression tests."""
import contextlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "platform/armada"))
import ally
import controller


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(value + "\n")


def link(path, target):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.symlink_to(target)


class Sysfs:
    def __init__(self, sys):
        self.sys = sys
        self.bus = sys / "devices/pci0000:00/usb1"
        self.usb_bus = sys / "bus/usb/devices"
        self.asus = sys / "bus/hid/drivers/asus"
        self.xpad = sys / "bus/usb/drivers/xpad"
        self.asus.mkdir(parents=True)
        self.xpad.mkdir(parents=True)

    def usb(self, port, vid, pid, removable="fixed"):
        root = self.bus / port
        write(root / "idVendor", f"{vid:04x}")
        write(root / "idProduct", f"{pid:04x}")
        write(root / "removable", removable)
        link(self.usb_bus / port, root)
        return root, vid, pid

    def interface(self, usb, number, hid=True):
        root, vid, pid = usb
        interface = root / f"{root.name}:1.{number}"
        write(interface / "bInterfaceNumber", f"{number:02x}")
        link(self.usb_bus / interface.name, interface)
        if not hid:
            link(interface / "driver", self.xpad)
            return interface
        device = interface / f"0003:{vid:04X}:{pid:04X}.0001"
        device.mkdir()
        link(device / "driver", self.asus)
        return device

    def evdev(self, device, event, vid, pid, *, xpad=False):
        input_node = device / f"input/input{event}"
        write(input_node / "name", "Microsoft X-Box 360 pad" if xpad else "ROG Ally controller")
        write(input_node / "phys", "usb-0000:00:14.0-1/input0")
        for key, value in (("bustype", 3), ("vendor", vid), ("product", pid)):
            write(input_node / "id" / key, f"{value:04x}")
        node = input_node / f"event{event}"
        write(node / "dev", f"13:{event + 64}")
        link(self.sys / f"class/input/event{event}", node)
        return f"/dev/input/event{event}"

    def hidraw(self, device, index):
        link(self.sys / f"class/hidraw/hidraw{index}/device", device)
        return f"/dev/hidraw{index}"

    def model(self, board):
        root = self.sys / "dmi"
        write(root / "sys_vendor", "ASUSTeK COMPUTER INC.")
        write(root / "board_name", board)
        return ally.detect(root)

    def ally_generation(self, board, base=3, legacy=False):
        model = self.model(board)
        usb = self.usb("1-2", model.usb_vendor, model.usb_product)
        interface = self.interface(usb, 2)
        paths = [
            self.hidraw(interface, base),
            self.evdev(interface, base + 2, model.usb_vendor, model.usb_product),
        ]
        if legacy:
            pad = self.usb("1-3", 0x045e, 0x028e)
            paths.append(self.evdev(self.interface(pad, 0, False), 20, 0x045e, 0x028e, xpad=True))
        else:
            paths.append(self.hidraw(self.interface(usb, 5), base + 1))
        return model, interface, paths

    def aux(self, controller_device):
        leds = self.sys / "class/leds"
        name = "ally:rgb:joystick_rings"
        node = controller_device / "leds" / name
        node.mkdir(parents=True)
        link(leds / name, node)
        link(node / "subsystem", leds)
        imu_parent = self.sys / "devices/platform/AMDI0010/i2c-0/i2c-BOSC0200:00"
        imu = imu_parent / "iio:device0"
        write(imu / "name", "bmi323-imu")
        driver = self.sys / "bus/i2c/drivers/bmi323"
        driver.mkdir(parents=True)
        link(imu_parent / "driver", driver)
        link(self.sys / "bus/iio/devices/iio:device0", imu)
        return "", "/dev/iio:device0"


class PhysicalTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.sys = Sysfs(self.root / "sys")

    def test_dmi_and_exact_model_labels(self):
        names = {board: self.sys.model(board).name for board in ("RC71L", "RC72LA", "RC73XA", "RC73YA")}
        self.assertEqual(names, {"RC71L": "ROG Ally", "RC72LA": "ROG Ally X",
                                 "RC73XA": "ROG Xbox Ally X", "RC73YA": "ROG Xbox Ally"})
        write(self.sys.sys / "dmi/sys_vendor", "unknown")
        with self.assertRaises(RuntimeError):
            ally.detect(self.sys.sys / "dmi")

    def test_older_hybrid_usb_and_legacy_led_marker(self):
        model, device, paths = self.sys.ally_generation("RC71L", legacy=True)
        paths += list(self.sys.aux(device))
        expected = ally.source_proof(model, paths, self.sys.sys)
        self.assertEqual(len(expected.events), 2)
        self.assertEqual(expected, ally.source_proof(model, paths[::-1], self.sys.sys))
        foreign = self.sys.usb("1-5", 0x045e, 0x028e, removable="removable")
        self.sys.evdev(self.sys.interface(foreign, 0, False), 30, 0x045e, 0x028e, xpad=True)
        with self.assertRaisesRegex(ally.Changed, "ambiguous"):
            ally.source_proof(model, paths, self.sys.sys)

    def test_newer_interfaces_bind_to_one_device_and_survive_renumbering(self):
        model, device, paths = self.sys.ally_generation("RC73XA")
        first = ally.source_proof(model, paths, self.sys.sys)
        old = self.sys.sys / "class/input/event5"
        link(self.sys.sys / "class/input/event33", old.resolve().parent.rename(device / "input/input33") / "event33")
        moved = device / "input/input33"
        (moved / "event5").rename(moved / "event33")
        old.unlink()
        paths[1] = "/dev/input/event33"
        later = ally.source_proof(model, paths, self.sys.sys)
        self.assertEqual(later.fingerprint, first.fingerprint)
        self.assertNotEqual(later.events, first.events)

        foreign = self.sys.usb("1-5", model.usb_vendor, model.usb_product)
        paths[2] = self.sys.hidraw(self.sys.interface(foreign, 5), 44)
        with self.assertRaisesRegex(ally.Changed, "share"):
            ally.source_proof(model, paths, self.sys.sys)

    def test_led_remains_same_source_after_full_hid_reenumeration(self):
        model, hid, paths = self.sys.ally_generation("RC73XA")
        paths += list(self.sys.aux(hid))
        previous = ally.source_proof(model, paths, self.sys.sys)
        renamed = hid.with_suffix(".0002")
        hid.rename(renamed)
        aliases = {
            self.sys.sys / "class/hidraw/hidraw3/device": renamed,
            self.sys.sys / "class/input/event5": renamed / "input/input5/event5",
            self.sys.sys / "class/leds/ally:rgb:joystick_rings": renamed / "leds/ally:rgb:joystick_rings",
        }
        for alias, target in aliases.items():
            alias.unlink()
            link(alias, target)
        current = ally.source_proof(model, paths, self.sys.sys)
        self.assertEqual(previous.fingerprint, current.fingerprint)
        self.assertNotEqual(previous.events, current.events)
        partial = ally.source_proof(model, [path for path in paths if path], self.sys.sys)
        self.assertTrue(set(partial.parts) < set(current.parts))

    def test_fake_external_fixed_endpoint_behind_removable_hub(self):
        parent = self.sys.usb("1-5", 5, 7, removable="removable")[0]
        child = parent / "1-5.4"
        write(child / "removable", "fixed")
        self.assertFalse(ally.internal(child))

    def test_unknown_or_duplicate_auxiliary_and_partial_game_sources(self):
        model, device, paths = self.sys.ally_generation("RC72LA")
        self.assertEqual(len(ally.source_proof(model, paths, self.sys.sys).events), 1)
        with self.assertRaises(ally.Unavailable):
            ally.source_proof(model, paths[:-1], self.sys.sys)
        with self.assertRaises(ally.Changed):
            ally.source_proof(model, paths + ["/dev/snd/controlC0"], self.sys.sys)
        with self.assertRaises(ally.Unavailable):
            ally.source_proof(model, paths + [""], self.sys.sys)
        led, imu = self.sys.aux(device)
        self.assertTrue(ally.source_proof(model, paths + [led, imu], self.sys.sys).events)
        with self.assertRaises(ally.Changed):
            ally.source_proof(model, paths + [led, led], self.sys.sys)


class FakeDevice:
    owner = ":1.23"
    bus_id = "a" * 32
    path = ally.PREFIX + "/CompositeDevice19"
    model = ally.Model("RC72LA", "ROG Ally X", "ASUS ROG Ally X", "aly1", 2821, 6988, (2, 5), False)
    old_yaml = "name: Default\nmapping: []\n"

    def __init__(self):
        self.loaded = False
        self.body = self.old_yaml
        self.kinds = tuple(ally.table()["stock_targets"])
        self.identity = True
        self.writes = []

    def observe(self):
        return ({"Name": self.model.composite, "ProfileName": ally.PROFILE if self.loaded else "Default",
                 "ProfilePath": "" if self.loaded else str(ally.DEFAULT), "PersistentId": "controller-id"},
                ally.SourceProof("1" * 64, ()), self.kinds)

    def describe(self, paths):
        names = {"xb360": "Microsoft X-Box 360 pad", "keyboard": "InputPlumber Keyboard",
                 "mouse": "InputPlumber Mouse", "xbox-elite": "Microsoft X-Box One Elite pad"}
        return {kind: names[kind] for kind in paths}

    def yaml(self):
        return self.body

    def current_owner(self):
        return self.identity

    def load(self, token):
        self.loaded = True
        self.body = ally.profile_yaml(token)
        self.kinds = ally.TARGETS
        self.writes.append("load")

    def original(self):
        self.body = self.old_yaml
        self.loaded = False
        self.writes.append("original")

    def set_targets(self, kinds):
        self.kinds = kinds
        self.writes.append(kinds)

    def scan(self):
        return {kind: [(f"event{n}", f"/sys/devices/virtual/input/input{n}/event{n}", 1, n, 100 + n)]
                if kind in self.kinds else []
                for n, kind in enumerate(("keyboard", "xb360"), 10)}


class StateTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.runtime = Path(self.directory.name)
        self.journal = self.runtime / "ally-controller.json"
        self.device = FakeDevice()
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.object(ally, "default_file", return_value="d" * 64))
        stack.enter_context(patch.object(ally, "demand_seat"))
        stack.enter_context(patch.object(controller, "evdev_targets", side_effect=self.device.scan))

    def test_prepare_restore_and_changed_profile_refusal(self):
        ally.prepare(controller, self.device, self.journal, self.runtime, ("s99", 99))
        lease = ally.load(controller, self.journal)
        self.assertEqual("lease", lease["phase"])
        self.assertFalse((self.runtime / "controller-targets").exists())
        self.assertTrue((self.runtime / ally.PREPARED_TARGETS).exists())
        self.assertEqual(["load", ally.RESET, ally.TARGETS], self.device.writes)
        original = self.device.body
        self.device.body = original.replace("KeyF14", "KeyF18")
        with self.assertRaisesRegex(ally.Changed, "contents"):
            ally.restore(controller, self.device, self.journal)
        self.assertTrue(self.journal.exists())
        self.device.body = original
        ally.restore(controller, self.device, self.journal)
        self.assertEqual(["original", tuple(ally.table()["stock_targets"])], self.device.writes[-2:])
        self.assertFalse(self.journal.exists())

    def test_interruption_before_profile_readback_is_recoverable(self):
        with patch.object(self.device, "load", side_effect=lambda token: self.fail_after_load(token)):
            with self.assertRaisesRegex(RuntimeError, "interrupt"):
                ally.prepare(controller, self.device, self.journal, self.runtime, ("s99", 99))
        self.assertIsNone(ally.load(controller, self.journal)["digest"])
        ally.restore(controller, self.device, self.journal)
        self.assertEqual(self.device.yaml(), self.device.old_yaml)

    def fail_after_load(self, token):
        FakeDevice.load(self.device, token)
        raise RuntimeError("interrupted fixture")

    def test_revocation_during_target_describe_prevents_mutation(self):
        session = ("s99", 99)
        ally.prepare(controller, self.device, self.journal, self.runtime, session)
        lease = ally.load(controller, self.journal)
        self.device.writes.clear()
        describe = self.device.describe
        granted = True

        def revoke_during_description(paths):
            nonlocal granted
            granted = False
            return describe(paths)

        def authorize():
            if not granted:
                raise ally.Unavailable("test authorization withdrawn")

        with patch.object(self.device, "describe", side_effect=revoke_during_description):
            with self.assertRaisesRegex(ally.Unavailable, "withdrawn"):
                ally.mint_targets(controller, self.device, lease, authorize)
        self.assertEqual(self.device.writes, [])

    def test_prepare_never_loads_profile_if_last_seat_check_fails(self):
        with patch.object(ally, "demand_seat", side_effect=[None, None, ally.Unavailable("seat lost")]):
            with self.assertRaisesRegex(ally.Unavailable, "seat lost"):
                ally.prepare(controller, self.device, self.journal, self.runtime, ("s99", 99))
        self.assertEqual(self.device.writes, [])
        self.assertEqual(ally.load(controller, self.journal)["phase"], "intent")

    def test_new_logind_owner_resolves_sleep_state_after_interrupted_transition(self):
        grant = ally.Grant(controller, self.runtime)
        monitor = ally.Signals(grant, ":1.23", self.device.path, ("s99", 99))
        monitor.session_path = "/fixture/session"
        monitor.dbus = unittest.mock.Mock()
        monitor.manager = unittest.mock.Mock()
        monitor.manager.GetSessionByPID.return_value = "/fixture/new"
        monitor.manager_props = unittest.mock.Mock()
        monitor.manager_props.Get.return_value = False
        monitor.daemon = unittest.mock.Mock()
        monitor.daemon.GetNameOwner.return_value = ":1.38"
        monitor.sleep(True)
        monitor.owner_changed(ally.LOGIN, ":1.30", "")
        self.assertTrue(grant.sleeping)
        with patch.object(monitor, "inhibit") as inhibit:
            monitor.owner_changed(ally.LOGIN, "", ":1.38")
            inhibit.assert_called_once()
        self.assertFalse(grant.sleeping)
        self.assertEqual(monitor.session_path, "/fixture/new")

    def test_seat_edge_is_independent_of_device_reissue_and_failures_with_no_pair(self):
        grant = ally.Grant(controller, self.runtime)
        grant.publish_seat("unknown")
        grant.confirm_seat(grant.epoch)
        active = controller.read_private(grant.authority, 128).split()
        self.assertEqual(active[0], "seat1")
        self.assertEqual(int(active[1]), os.getpid())
        self.assertEqual(active[4], "active")
        grant.changed()  # ordinary evdev / composite churn
        self.assertEqual(controller.read_private(grant.authority, 128).split(), active)
        grant.changed(seat="inactive")
        stopped = controller.read_private(grant.authority, 128).split()
        self.assertEqual(stopped[4], "inactive")
        self.assertEqual(stopped[5], stopped[6])
        grant.confirm_seat(grant.epoch)
        resumed = controller.read_private(grant.authority, 128).split()
        self.assertGreater(int(resumed[3]), int(stopped[3]))
        self.assertEqual(resumed[6], stopped[6])
        controller.publish(grant.idle_proof, "old proof")
        with patch.object(controller, "publish", side_effect=OSError("seat publication failed")):
            with self.assertRaises(OSError):
                grant.changed(seat="inactive")
        self.assertTrue(grant.fatal)
        self.assertFalse(grant.authority.exists())
        self.assertFalse(grant.idle_proof.exists())
        self.assertFalse(grant.targets.exists())
        grant.shutdown()

    def test_revocation_holds_old_inode_and_ignores_wrong_receipt(self):
        targets = self.runtime / "controller-targets"
        controller.publish(targets, "fixture")
        meta = targets.stat()
        grant = ally.Grant(controller, self.runtime)
        grant.changed(sleeping=True)
        self.assertFalse(targets.exists())
        self.assertTrue(os.fstat(grant.pending[0]).st_ino == meta.st_ino)
        controller.publish(grant.ack, f"neutral {meta.st_dev} {meta.st_ino + 1}\n")
        self.assertFalse(grant.acknowledged())
        controller.publish(grant.ack, f"neutral {meta.st_dev} {meta.st_ino}\n", replace=True)
        self.assertTrue(grant.acknowledged())
        with self.assertRaises(ally.Unavailable):
            grant.authorize(grant.epoch)
        grant.changed(sleeping=False)
        self.assertTrue(grant.acknowledged())
        grant.authorize(grant.epoch)
        grant.shutdown()


def fixture_device():
    bus = ally.SeatBus()
    fake = FakeDevice()
    fake.dbus = bus.dbus
    fake.daemon = bus.daemon
    fake.interface = bus.interface
    fake.bus_id = str(bus.daemon.GetId())
    fake.owner = str(bus.daemon.GetNameOwner(ally.BUS))
    return fake, bus


def serve_watch(path, parent):
    runtime = Path(path)
    device, bus = fixture_device()
    journal = runtime / "ally-controller.json"
    lease = ally.load(controller, journal)
    device.load(lease["token"])
    input_watch = controller.input_watch
    try:
        with patch.object(controller, "input_watch", side_effect=lambda _: input_watch(runtime / "input")), \
                patch.object(controller, "evdev_targets", side_effect=device.scan), \
                patch.object(controller, "manifest_current", side_effect=Path.is_file):
            ally.monitor(controller, device, journal, runtime, ally.session_from_environment(), parent)
    finally:
        bus.bus.close()


def serve_signals():
    import dbus
    import dbus.service
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib

    DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus(private=True)
    login = dbus.service.BusName(ally.LOGIN, bus)
    inputplumber = dbus.service.BusName(ally.BUS, bus)
    session_path = ally.LOGIN_PATH + "/session/_wdeck_test"
    seat_path = ally.LOGIN_PATH + "/seat/seat0"

    class Session(dbus.service.Object):
        locked = False
        state = "active"
        queries = 0

        @dbus.service.method(ally.PROPS, in_signature="s", out_signature="a{sv}")
        def GetAll(self, _interface):
            self.queries += 1
            return {
                "Id": "c99", "User": dbus.Struct((dbus.UInt32(os.getuid()), dbus.ObjectPath(ally.LOGIN_PATH + "/user/_test"))),
                "Seat": dbus.Struct(("seat0", dbus.ObjectPath(seat_path))),
                "Active": True, "LockedHint": self.locked, "Remote": False, "Type": "wayland",
                "State": self.state,
            }

        @dbus.service.signal(ally.PROPS, signature="sa{sv}as")
        def PropertiesChanged(self, _interface, _changed, _invalidated):
            pass

    class Seat(dbus.service.Object):
        @dbus.service.method(ally.PROPS, in_signature="ss", out_signature="v")
        def Get(self, _interface, _prop):
            return dbus.Struct(("c99", dbus.ObjectPath(session_path)))

    session = Session(login, session_path)
    seat = Seat(login, seat_path)

    class Composite(dbus.service.Object):
        @dbus.service.signal(ally.PROPS, signature="sa{sv}as")
        def PropertiesChanged(self, _interface, _changed, _invalidated):
            pass

    composite = Composite(inputplumber, ally.PREFIX + "/CompositeDevice19")

    class Manager(dbus.service.Object):
        sleeping = False
        delay = None

        @dbus.service.signal(ally.MANAGER, signature="b")
        def PrepareForSleep(self, _value):
            pass

        @dbus.service.method(ally.PROPS, in_signature="ss", out_signature="v")
        def Get(self, _interface, prop):
            if prop == "InhibitDelayMaxUSec":
                return dbus.UInt64(1_000_000)
            return dbus.Boolean(self.sleeping)

        @dbus.service.method(ally.MANAGER, in_signature="u", out_signature="o")
        def GetSessionByPID(self, _pid):
            return dbus.ObjectPath(session_path)

        @dbus.service.method(ally.MANAGER, in_signature="ssss", out_signature="h")
        def Inhibit(self, what, _who, _why, mode):
            assert (what, mode) == ("sleep", "delay")
            if self.delay is not None:
                os.close(self.delay)
            self.delay, output = os.pipe2(os.O_CLOEXEC | os.O_NONBLOCK)
            fd = dbus.types.UnixFd(output)
            os.close(output)
            return fd

        @dbus.service.method(ally.MANAGER, in_signature="", out_signature="b")
        def IsInhibited(self):
            if self.delay is None:
                return False
            try:
                return bool(os.read(self.delay, 1))
            except BlockingIOError:
                return True

        @dbus.service.method(ally.MANAGER, in_signature="b")
        def Sleep(self, sleep):
            self.sleeping = bool(sleep)
            self.PrepareForSleep(sleep)

        @dbus.service.method(ally.MANAGER, in_signature="b")
        def Lock(self, locked):
            session.locked = bool(locked)
            session.PropertiesChanged(ally.SESSION, {"LockedHint": locked}, [])

        @dbus.service.method(ally.MANAGER, out_signature="u")
        def SeatQueries(self):
            return session.queries

        @dbus.service.method(ally.MANAGER, in_signature="s")
        def State(self, state):
            session.state = state
            session.PropertiesChanged(ally.SESSION, {"State": state}, [])

        @dbus.service.method(ally.MANAGER)
        def ReplaceTargets(self):
            composite.PropertiesChanged(ally.COMPOSITE, {"TargetDevices": dbus.Array([], signature="s")}, [])

        @dbus.service.method(ally.MANAGER)
        def ReleasePlumber(self):
            bus.release_name(ally.BUS)

    manager = Manager(login, ally.LOGIN_PATH)
    print("ready", flush=True)
    GLib.MainLoop().run()


@unittest.skipUnless(os.environ.get("WD_ALLY_TEST_BUS") == "1", "requires a disposable D-Bus session")
class DBusTests(unittest.TestCase):
    def test_sleep_ack_and_owner_change_over_private_dbus(self):
        import dbus
        self.assertEqual(os.environ.get("DBUS_SYSTEM_BUS_ADDRESS"), os.environ.get("DBUS_SESSION_BUS_ADDRESS"))
        self.assertIsNotNone(os.environ.get("DBUS_SESSION_BUS_ADDRESS"))
        def wait(check, timeout=2):
            until = time.monotonic() + timeout
            while time.monotonic() < until:
                if check():
                    return
                time.sleep(0.01)
            self.fail("private D-Bus state did not settle")

        with tempfile.TemporaryDirectory() as directory:
            fixture = subprocess.Popen([sys.executable, "-I", "-B", __file__, "fixture-bus"],
                                       stdout=subprocess.PIPE, text=True)
            self.addCleanup(fixture.stdout.close)
            self.addCleanup(fixture.wait, 3)
            self.addCleanup(fixture.terminate)
            self.assertEqual(fixture.stdout.readline().strip(), "ready")
            runtime = Path(directory)
            targets = runtime / "controller-targets"
            controller.publish(targets, "fixture")
            meta = targets.stat()
            grant = ally.Grant(controller, runtime)
            bus = ally.SeatBus()
            self.addCleanup(bus.bus.close)
            owner = str(bus.daemon.GetNameOwner(ally.BUS))
            manager = bus.interface(ally.LOGIN, ally.LOGIN_PATH, ally.MANAGER)
            with patch.dict(os.environ, {"WDECK_SESSION_ID": "c99", "WDECK_SEAT_PID": str(os.getpid())}):
                ally.check_session()
                ally.check_session(detached=True)
                with ally.Signals(grant, owner, ally.PREFIX + "/CompositeDevice19", ("c99", os.getpid())):
                    wait(manager.IsInhibited)
                    manager.Sleep(True)
                    wait(lambda: not targets.exists())
                    self.assertTrue(manager.IsInhibited())
                    self.assertEqual(os.fstat(grant.pending[0]).st_ino, meta.st_ino)
                    controller.publish(grant.ack, f"neutral {meta.st_dev} {meta.st_ino}\n")
                    wait(lambda: not manager.IsInhibited())
                    manager.Sleep(False)
                    wait(lambda: not grant.sleeping and manager.IsInhibited())
                    controller.publish(targets, "wake")
                    manager.Lock(True)
                    wait(lambda: not targets.exists())
                    with self.assertRaises(ally.Unavailable):
                        ally.check_session()
                    manager.Lock(False)
                    ally.check_session()
                    manager.ReleasePlumber()
                    wait(lambda: grant.fatal)
            grant.shutdown()


    def test_watch_publishes_then_retires_real_grant_and_exits_cleanly(self):
        self.assertEqual(os.environ.get("DBUS_SYSTEM_BUS_ADDRESS"), os.environ.get("DBUS_SESSION_BUS_ADDRESS"))
        self.assertIsNotNone(os.environ.get("DBUS_SESSION_BUS_ADDRESS"))

        def wait_for(check):
            until = time.monotonic() + 4
            while time.monotonic() < until:
                if check():
                    return
                time.sleep(0.02)
            self.fail("Ally watch state did not settle")

        fixture = subprocess.Popen([sys.executable, "-I", "-B", __file__, "fixture-bus"],
                                   stdout=subprocess.PIPE, text=True)
        self.addCleanup(fixture.stdout.close)
        self.addCleanup(fixture.wait, 3)
        self.addCleanup(fixture.terminate)
        self.assertEqual(fixture.stdout.readline().strip(), "ready")
        with tempfile.TemporaryDirectory() as directory:
            runtime = Path(directory)
            targets = runtime / "controller-targets"
            journal = runtime / "ally-controller.json"
            (runtime / "input").mkdir()
            device, bus = fixture_device()
            self.addCleanup(bus.bus.close)
            manager = bus.interface(ally.LOGIN, ally.LOGIN_PATH, ally.MANAGER)
            env = dict(os.environ, WDECK_SESSION_ID="c99", WDECK_SEAT_PID=str(os.getpid()))
            with patch.dict(os.environ, env), patch.object(ally, "default_file", return_value="d" * 64), \
                    patch.object(controller, "evdev_targets", side_effect=device.scan):
                ally.prepare(controller, device, journal, runtime, ally.session_from_environment())
                self.assertFalse(targets.exists())

                watcher = subprocess.Popen([sys.executable, "-I", "-B", __file__, "fixture-watch",
                                            directory, str(os.getpid())], env=env)
                self.addCleanup(watcher.wait, 3)
                self.addCleanup(watcher.terminate)
                wait_for(targets.exists)
                first = targets.stat()
                authority = runtime / "controller-seat"
                active = controller.read_private(authority, 128).split()
                self.assertEqual(active[4], "active")
                time.sleep(2.6)
                unchanged = targets.stat()
                self.assertEqual((first.st_ino, first.st_mtime_ns), (unchanged.st_ino, unchanged.st_mtime_ns))
                manager.ReplaceTargets()
                wait_for(lambda: not targets.exists())
                wait_for(targets.exists)
                first = targets.stat()
                self.assertNotEqual(first.st_ino, unchanged.st_ino)
                self.assertEqual(controller.read_private(authority, 128).split(), active)
                manager.Lock(True)
                wait_for(lambda: not targets.exists())
                lost = controller.read_private(authority, 128).split()
                self.assertEqual(lost[4], "inactive")
                queries = manager.SeatQueries()
                time.sleep(1.05)
                self.assertLessEqual(manager.SeatQueries() - queries, 3)
                self.assertIsNone(watcher.poll())
                controller.publish(runtime / "controller-neutral", f"neutral {first.st_dev} {first.st_ino}\n")
                manager.Lock(False)
                wait_for(targets.exists)
                self.assertNotEqual(first.st_ino, targets.stat().st_ino)
                recovered = controller.read_private(authority, 128).split()
                self.assertEqual(recovered[4], "active")
                self.assertEqual(recovered[6], lost[6])
                manager.State("closing")
                wait_for(lambda: not targets.exists())
                with self.assertRaises(ally.Unavailable):
                    ally.check_session()
                time.sleep(0.8)
                self.assertFalse(targets.exists())
                self.assertIsNone(watcher.poll())
                manager.State("active")
                wait_for(targets.exists)
                watcher.terminate()
                wait_for(lambda: not targets.exists())
                self.assertEqual(watcher.wait(3), 0)


if __name__ == "__main__":
    if sys.argv[1:] == ["fixture-bus"]:
        serve_signals()
    elif len(sys.argv) == 4 and sys.argv[1] == "fixture-watch":
        serve_watch(sys.argv[2], int(sys.argv[3]))
    else:
        unittest.main()
