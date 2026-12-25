"""Exercise the Odin 3 controller lease against a synthetic sysfs tree."""
import importlib.util
import io
import stat
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from functools import partial
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).resolve().parents[2] / "platform/armada/controller.py"
SPEC = importlib.util.spec_from_file_location("wdeck_odin_controller", SCRIPT)
controller = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(controller)

SERIAL = "soc@0/8c0000.geniqup/89c000.serial/89c000.serial:0/89c000.serial:0.0/serial1/serial1-0"
FASTRPC = "fastrpc-adsp-secure"
PROFILE = "wDeck Odin 3"
COMPOSITE_PATH = "/org/shadowblip/InputPlumber/CompositeDevice0"


class ProfileTest(unittest.TestCase):
    def test_ds_extra_controls_do_not_change_odin_or_reserved_buttons(self):
        import json
        keyboard = json.loads((SCRIPT.parent / "devices.json").read_text())[1]["buttons"]
        shared = ["Guide", "QuickAccess", "LeftPaddle1", "RightPaddle1"]
        extra = ["LeftPaddle2", "RightPaddle2", "QuickAccess2"]
        for model in (controller.POCKET_DS, controller.ODIN):
            profile = controller.profile_yaml(model, "fixture")
            buttons = shared + (extra if model == controller.POCKET_DS else [])
            self.assertEqual(profile.count("source_event:"), len(buttons))
            logical = ("home", "quick_access", "back_left", "back_right", "share", "dots", "extra")
            for button, key in zip(buttons, logical):
                segment = profile.split("  - name: " + button + "\n")[1].split("  - name:")[0]
                self.assertIn("button: " + button + "\n", segment)
                self.assertIn(f"keyboard: KeyF{keyboard[key]-170}\n", segment)


class OdinControllerTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.classes = self.root / "class"
        self.platform = self.root / "devices/platform"
        self.fastrpc = self.root / "devices/virtual/misc" / FASTRPC
        self.fastrpc.mkdir(parents=True)
        self.misc = self.classes / "misc" / FASTRPC
        self.misc.parent.mkdir(parents=True)
        self.misc.symlink_to(self.fastrpc)
        self.values = {"Name": "AYN Odin 3", "InterceptMode": 0, "PersistentId": COMPOSITE_PATH,
                       "ProfileName": "Default", "ProfilePath": controller.DEFAULT}
        self.kinds = controller.ORIGINAL
        self.device = controller.Adapter.__new__(controller.Adapter)
        self.device.model = "AYN Odin 3"
        self.device.owner = ":1.7"
        self.device.bus_id = "fixture-bus"
        self.device.read = self.values.__getitem__
        self.device.properties = lambda: dict(self.values)
        self.device.targets = lambda: self.kinds
        self.device.still_owns_bus = lambda: True
        self.device.close = Mock()
        self.device.profile_yaml = lambda: self.yaml
        self.device.target_descriptions = lambda paths=None: [
            (kind, controller.EVDEV_TARGETS[kind][0] if kind in controller.EVDEV_TARGETS else None)
            for kind in self.kinds
        ]
        self.device.dbus = SimpleNamespace(String=str, Array=lambda values, signature: values)
        self.device.api = SimpleNamespace(LoadProfileFromYaml=Mock(side_effect=self.load_yaml),
                                          LoadProfilePath=Mock(side_effect=self.load_stock),
                                          SetTargetDevices=Mock(side_effect=self.set_targets))
        self.set_sources(3, 5, 3, 6)
        identity = partial(controller.device_identity, sys_class=self.classes, sys_platform=self.platform)
        self.enterContext(patch.object(controller, "device_identity", identity))

    def add_source(self, event, index, anchor, attrs):
        node = self.platform / anchor / "input" / f"input{index}"
        (node / "id").mkdir(parents=True)
        for attr, value in attrs.items():
            (node / attr).write_text(value + "\n")
        class_event = self.classes / "input" / f"event{event}"
        class_event.mkdir(parents=True)
        (class_event / "device").symlink_to(node)
        return node

    def set_sources(self, paddles_event, gamepad_event, paddles_index, gamepad_index):
        self.add_source(paddles_event, paddles_index, "gpio-keys-paddles", {
            "name": "gpio-keys-paddles", "phys": "gpio-keys/input0", "id/bustype": "0019",
            "id/vendor": "0001", "id/product": "0001",
        })
        self.gamepad = self.add_source(gamepad_event, gamepad_index, SERIAL, {
            "name": "AYN Odin3 Gamepad", "phys": "rsinput-gamepad/input0", "id/bustype": "0003",
            "id/vendor": "2020", "id/product": "3001",
        })
        self.values["SourceDevicePaths"] = [f"/dev/input/event{paddles_event}",
                                            "/dev/" + FASTRPC, f"/dev/input/event{gamepad_event}"]

    def set_targets(self, kinds, timeout):
        self.kinds = tuple(kinds)
        self.values["TargetDevices"] = [kind + "0" for kind in kinds]

    def load_yaml(self, yaml, timeout):
        self.yaml = yaml
        profile = next(line.removeprefix("name: ") for line in yaml.splitlines() if line.startswith("name: "))
        self.values.update(ProfileName=profile, ProfilePath="")

    def load_stock(self, path, timeout):
        self.assertEqual(path, controller.DEFAULT)
        self.values.update(ProfileName="Default", ProfilePath=path)

    def scan(self):
        gamepad = [("event13", "/sys/devices/virtual/input/input20/event13", 3, 97, 6)]
        return {"keyboard": [("event12", "/sys/devices/virtual/input/input19/event12", 3, 92, 2)],
                "xb360": gamepad if self.kinds == controller.LEASE else []}

    def test_check_validates_hardware_and_stock_settings(self):
        with (patch.object(controller, "Adapter", return_value=self.device),
              patch.object(sys, "argv", [str(SCRIPT), "check"]), redirect_stdout(io.StringIO()) as output):
            controller.main()
            self.assertEqual(output.getvalue(), "AYN Odin 3 stock controller verified\n")
            (self.gamepad / "id/product").write_text("3002\n")
            with self.assertRaisesRegex(controller.OwnershipChanged, "input identity"):
                controller.main()
            (self.gamepad / "id/product").write_text("3001\n")
            self.kinds = controller.LEASE
            with self.assertRaisesRegex(RuntimeError, "stock target or profile"):
                controller.main()
        self.device.api.LoadProfileFromYaml.assert_not_called()
        self.device.api.LoadProfilePath.assert_not_called()
        self.device.api.SetTargetDevices.assert_not_called()


    def test_composite_must_match_identified_handheld_and_not_intercept(self):
        self.values["Name"] = "AYANEO Pocket DS"
        with self.assertRaisesRegex(controller.OwnershipChanged, "composite"):
            controller.stock_identity(self.device)
        self.values.update(Name="AYN Odin 3", InterceptMode=1)
        with self.assertRaisesRegex(controller.OwnershipChanged, "intercept"):
            controller.stock_identity(self.device)

    def test_persistent_object_path_is_exclusive_to_the_odin_composite(self):
        identity = controller.stock_identity(self.device)
        self.assertEqual(identity["persistent"], COMPOSITE_PATH)
        self.values["PersistentId"] = "/org/shadowblip/InputPlumber/CompositeDevice1"
        with self.assertRaisesRegex(RuntimeError, "persistent identity"):
            controller.stock_identity(self.device)
        self.device.model = "AYANEO Pocket DS"
        self.values.update(Name="AYANEO Pocket DS", PersistentId=COMPOSITE_PATH)
        with self.assertRaisesRegex(RuntimeError, "persistent identity"):
            controller.stock_identity(self.device)

    def test_requires_fastrpc_at_its_kernel_path(self):
        self.values["SourceDevicePaths"].pop(1)
        with self.assertRaisesRegex(controller.SourcesIncomplete, "incomplete Odin 3"):
            controller.stock_identity(self.device)
        self.values["SourceDevicePaths"].append("/dev/" + FASTRPC)
        self.misc.unlink()
        self.misc.symlink_to(self.platform)
        with self.assertRaisesRegex(controller.OwnershipChanged, "FastRPC"):
            controller.stock_identity(self.device)

    def test_external_gamepad_with_identical_ids_cannot_replace_built_in_source(self):
        link = self.classes / "input/event5/device"
        link.unlink()
        external = self.platform / "usb/input/input6"
        external.parent.mkdir(parents=True)
        self.gamepad.rename(external)
        link.symlink_to(external)
        with self.assertRaisesRegex(controller.OwnershipChanged, "input source"):
            controller.stock_identity(self.device)

    def test_unknown_duplicate_and_extra_sources_are_ownership_changes(self):
        paddles, fastrpc, gamepad = self.values["SourceDevicePaths"]
        for paths in ([paddles, "/dev/hidraw0"], [gamepad, gamepad], [paddles, fastrpc, gamepad, "/dev/input/event6"]):
            with self.subTest(paths=paths):
                self.values["SourceDevicePaths"] = paths
                with self.assertRaises(controller.OwnershipChanged):
                    controller.stock_identity(self.device)

    def test_prepare_refresh_and_restore_after_source_renumbering(self):
        journal = self.root / "controller.json"
        targets = self.root / "controller-targets"
        match_targets = partial(controller.match_targets, scan=self.scan)
        with (patch.object(controller, "evdev_targets", self.scan),
              patch.object(controller, "match_targets", match_targets),
              patch.object(controller.time, "sleep"), redirect_stdout(io.StringIO())):
            controller.prepare(self.device, journal, targets)
            lease = controller.read_lease(journal)
            self.assertEqual(lease["v"], 2)
            self.assertEqual(self.values["ProfileName"], PROFILE)
            for key in range(13, 17):
                self.assertIn(f"keyboard: KeyF{key}", self.yaml)
            self.assertIn("xb360 event13 ", targets.read_text())
            manifest = targets.read_text()
            refresh = partial(controller.refresh_targets, journal, targets, lease, lambda: True,
                              lambda: self.device, self.scan)
            self.values["SourceDevicePaths"].pop()
            self.assertIs(refresh(), False)
            self.assertEqual(targets.read_text(), manifest)
            self.assertEqual(controller.read_lease(journal), lease)
            self.set_sources(12, 19, 51, 61)
            self.values["SourceDevicePaths"].reverse()
            self.assertTrue(refresh())
            self.assertEqual(controller.read_lease(journal), lease)
            (self.gamepad / "phys").write_text("other/input0\n")
            with self.assertRaisesRegex(controller.OwnershipChanged, "input identity"):
                controller.restore(self.device, journal)
            self.device.api.LoadProfilePath.assert_not_called()
            self.assertEqual(controller.read_lease(journal), lease)
            (self.gamepad / "phys").write_text("rsinput-gamepad/input0\n")
            controller.restore(self.device, journal)
        self.assertFalse(journal.exists())
        self.assertEqual(self.kinds, controller.ORIGINAL)
        self.assertEqual(self.values["ProfileName"], "Default")

    def test_idle_source_proof_is_read_only_and_rejects_profile_or_target_changes(self):
        journal = self.root / "controller.json"
        targets = self.root / "controller-targets"
        with (patch.object(controller, "evdev_targets", self.scan),
              patch.object(controller, "match_targets", partial(controller.match_targets, scan=self.scan)),
              patch.object(controller.time, "sleep"), redirect_stdout(io.StringIO())):
            controller.prepare(self.device, journal, targets)
        self.device.api.LoadProfileFromYaml.reset_mock()
        self.device.api.SetTargetDevices.reset_mock()
        before = (journal.read_bytes(), targets.read_bytes())
        nodes = {self.root / "dev/input/event3", self.root / "dev/input/event5"}
        fake = SimpleNamespace(st_mode=stat.S_IFCHR, st_dev=7, st_ino=101, st_rdev=3395)
        original_stat = Path.lstat
        with (patch.object(controller, "manifest_current", return_value=True),
              patch.object(Path, "lstat", lambda path: fake if path in nodes else original_stat(path))):
            proof = controller.idle_sources(self.device, journal, targets,
                                            self.classes / "input", self.root / "dev/input")
            self.assertEqual(len(proof.splitlines()), 2)
            self.assertIn("source event3 ", proof)
            self.assertIn("source event5 ", proof)
            with patch.object(controller, "manifest_current", return_value=False):
                with self.assertRaisesRegex(controller.OwnershipChanged, "targets changed"):
                    controller.idle_sources(self.device, journal, targets)
            self.yaml += "\n# changed profile"
            with self.assertRaisesRegex(controller.OwnershipChanged, "profile contents"):
                controller.idle_sources(self.device, journal, targets)
        self.assertEqual((journal.read_bytes(), targets.read_bytes()), before)
        self.device.api.LoadProfileFromYaml.assert_not_called()
        self.device.api.LoadProfilePath.assert_not_called()
        self.device.api.SetTargetDevices.assert_not_called()


class IdleProofPublisherTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.lease = {"test": "lease"}
        self.device = SimpleNamespace(close=Mock())
        self.adapter = Mock(return_value=self.device)
        self.publisher = controller.IdleProof(self.root / "controller.json",
                                              self.root / "controller-targets", self.lease, self.adapter)

    def request(self, token="42-1", stamp=100_000):
        controller.publish(self.publisher.request, f"{token} {stamp}\n", replace=True)

    def test_disabled_observer_never_opens_dbus_and_removes_old_proof(self):
        controller.publish(self.publisher.proof, "old")
        self.publisher.refresh()
        self.adapter.assert_not_called()
        self.assertFalse(self.publisher.proof.exists())

    def test_live_observer_reuses_adapter_and_expiry_removes_coverage(self):
        self.request()
        sources = "source event3 /sys/devices/platform/input3/event3 7 1 2\n"
        with (patch.object(controller, "read_lease", return_value=self.lease),
              patch.object(controller, "idle_sources", return_value=sources),
              patch.object(controller.time, "clock_gettime", return_value=100.0)):
            self.publisher.refresh()
            self.publisher.refresh()
            self.adapter.assert_called_once()
            self.assertEqual(self.publisher.proof.read_text(), "proof 42-1 100000\n" + sources)
        with patch.object(controller.time, "clock_gettime", return_value=113.0):
            self.publisher.refresh()
        self.device.close.assert_called_once()
        self.assertFalse(self.publisher.proof.exists())

    def test_lease_failure_and_observer_replacement_cannot_publish_stale_proof(self):
        self.request()
        with (patch.object(controller, "read_lease", return_value={"other": "lease"}),
              patch.object(controller.time, "clock_gettime", return_value=100.0)):
            self.publisher.refresh()
        self.adapter.assert_not_called()
        self.assertFalse(self.publisher.proof.exists())
        def replaced(*args):
            self.request("42-2")
            return "source event3 /sys/devices/platform/input3/event3 7 1 2\n"
        with (patch.object(controller, "read_lease", return_value=self.lease),
              patch.object(controller, "idle_sources", side_effect=replaced),
              patch.object(controller.time, "clock_gettime", return_value=100.0)):
            self.publisher.refresh()
        self.device.close.assert_called_once()
        self.assertFalse(self.publisher.proof.exists())


if __name__ == "__main__":
    unittest.main()
