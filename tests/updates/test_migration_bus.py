"""Run the desktop client against the real dispatcher, temporary keys and a private bus."""
from contextlib import nullcontext
import json
import os
from pathlib import Path
import runpy
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_components_bus as wire
sys.path.pop(0)

desk = runpy.run_path(str(wire.fixtures.ROOT / "tools/migration-system.py"))
API = wire.fixtures.API
NAME = wire.fixtures.NAME


class Desktop(wire.Wire):
    def setUp(self):
        super().setUp()
        self.path = self.root / "assets"
        self.path.mkdir()
        self.answers = []
        self.prompts = []
        self.options = []
        self.module = desk["Setup"].__init__.__globals__
        self.enterContext(patch.dict(os.environ, XDG_RUNTIME_DIR=str(self.root)))
        self.enterContext(patch.dict(API["manifest"].__globals__, TARGET=self.trust["target"]))
        self.enterContext(patch.dict(self.module, desktop=lambda: True, recovering=lambda: False,
                                    administrator=lambda *_: False))
        bus = self.bus
        self.assertEqual(desk["call"](bus, desk["DBUS"], "/org/freedesktop/DBus", desk["DBUS"],
                                     "RequestName", "su", (desk["SYSTEM"], 4), "u"), (1,))
        if os.getuid():
            with self.assertRaises(desk["Deferred"]):
                desk["Client"](API, self.client)

        class Isolated(desk["Client"]):
            def daemon(self, method, *args):
                result = super().daemon(method, *args)
                if method == "GetConnectionUnixUser":
                    if result != os.getuid():
                        raise AssertionError()
                    return 0
                return result

        self.remote = Isolated(API, self.client)
        self.enterContext(patch.dict(API, system_inventory=self.remote.inventory))
        self.enterContext(patch.dict(self.module, service=lambda _: nullcontext(self.remote)))
        self.select("A")

    def choose(self, message, options):
        self.prompts.append(message)
        self.options.append(options)
        result = self.answers.pop(0)
        self.assertTrue(result is None or result in options, (result, options))
        return result

    def select(self, release):
        document, signature, package = self.releases[release]
        item = json.loads(document)
        for name, value in zip(("release.json", "release.sig", item["tag"] + ".tar.xz"),
                               (document, signature, package)):
            (self.path / name).write_bytes(value)
        identity = dict(version=1, key=API["digest"](bytes.fromhex(self.trust["key"])),
                        serial=item["serial"], manifest=API["digest"](document))
        (self.root / "identity.json").write_text(json.dumps(identity))
        self.setup = desk["Setup"](API, self.root, SimpleNamespace(base=self.root), API["release"](item),
                                   self.trust["key"], self.choose, lambda *_: str(self.path))
        with (self.path / (item["tag"] + ".tar.xz")).open("rb") as source:
            layout = API["INSTALL"]["inspect_archive"](source)[2]
        self.setup.layouts = lambda: [layout]

    def run_actions(self, *answers):
        self.answers.extend(answers)
        result = self.setup.run(self.path)
        self.assertFalse(self.answers)
        return result

    def test_install_update_repair_disable_restore_and_preserve_local_changes(self):
        self.run_actions("apply", "yes")
        original = self.service._files(NAME)
        self.assertEqual(self.status(), "enabled")
        self.select("B")
        self.run_actions("apply", "yes")
        self.assertNotEqual(self.service._files(NAME), original)
        self.run_actions("restore:" + NAME, "yes")
        self.assertEqual(self.service._files(NAME), original)
        path = next(iter(self.adapter.targets.values()))[0]
        path.unlink()
        # Repair A after restoring from B must use the protected copy, not B's archive.
        self.run_actions("repair:" + NAME, "yes")
        self.assertEqual(self.service._files(NAME), original)
        self.run_actions("disable:" + NAME, "yes")
        self.assertEqual(self.status(), "absent")
        self.run_actions("restore:" + NAME, "yes")
        self.assertEqual(self.service._files(NAME), original)
        path.write_text("external")
        self.assertIn("保留现场", self.run_actions())
        self.assertEqual(path.read_text(), "external")
        self.assertEqual(self.service._load()["high"], 2)

    def test_rollback_keeps_protected_power_repair_independent_of_release_files(self):
        power = wire.fixtures.Adapter(self.system)
        power.targets = {key: (self.system / ("power-" + Path(key).name), 0o644)
                         for key in API["INSTALL"]["SYSTEM_COMPONENTS"]["power"]}
        power.validate = Mock()
        power.can_apply = power.managed = Mock(return_value=True)
        power.snapshot = Mock(return_value={"active": True})
        power.before_publish = Mock()
        self.material.adapters["power"] = power
        self.run_actions("apply", "yes", "yes")
        old = self.service._files(NAME)
        original_power = self.service._files("power")
        self.select("B")
        self.run_actions("apply", "yes")
        newer = self.service._files(NAME)
        self.assertNotEqual(old, newer)
        self.select("A")
        self.setup.dialog = Mock(side_effect=AssertionError)
        journal = API["Journal"](self.root)
        journal.data = self.service._load()
        self.setup.journal = journal
        path = next(iter(power.targets.values()))[0]
        path.unlink()
        with patch.object(self.remote, "reserve", wraps=self.remote.reserve) as reserve:
            self.run_actions("repair:power", "yes")
            reserve.assert_called_once_with("power", "repair", [])
        self.assertNotIn("apply", self.options[-2])
        self.assertIn("restore:" + NAME, self.options[-2])
        self.assertNotIn("　更新", self.prompts[-2])
        self.assertEqual(self.service._files("power"), original_power)
        self.assertEqual(self.service._files(NAME), newer)
        self.assertEqual(self.service._load()["high"], 2)
        # Even without the frontend high-water evidence, repair must be
        # reachable separately when a different group needs verification.
        journal.data["high"] = 1
        with self.assertRaisesRegex(desk["Deferred"], "本机登记"):
            with self.setup.files(self.path):
                self.fail("same serial with another manifest accepted")
        journal.data["seen"] = self.setup.identity["manifest"]
        path.unlink()
        self.run_actions("repair:power", "yes")
        self.assertIn("apply", self.options[-2])
        self.assertNotIn("　更新", self.prompts[-2])
        self.assertEqual(self.service._files("power"), original_power)
        self.run_actions("restore:" + NAME, "yes")
        self.assertEqual(self.service._files(NAME), old)
        self.assertEqual(self.service._load()["high"], 2)

    def test_cancellation_denial_and_lost_apply_only_queries_status(self):
        with self.assertRaisesRegex(desk["Deferred"], "已取消"):
            self.run_actions("apply", None)
        self.authority.challenge.assert_not_called()
        self.request.check.return_value = wire.fixtures.c.DENIED
        with self.assertRaisesRegex(desk["Deferred"], "拒绝"):
            self.run_actions("apply", "yes")
        self.assertEqual(self.status(), "absent")
        self.request.check.return_value = wire.fixtures.c.ACCEPTED
        send = self.remote.command

        def lost(method, binding):
            result = send(method, binding)
            self.assertEqual((method, result), ("Apply", wire.fixtures.c.COMPLETE))
            raise OSError("reply lost")

        with patch.object(self.remote, "command", side_effect=lost), self.assertRaises(OSError):
            self.run_actions("apply", "yes")
        self.assertTrue(self.setup.receipt.exists())
        with patch.object(self.remote, "command", wraps=send) as query:
            self.assertIn("已完成", self.run_actions())
        self.assertEqual([c.args[0] for c in query.call_args_list], ["Status"])
        self.assertFalse(self.setup.receipt.exists())
        self.assertEqual(self.authority.challenge.call_count, 2)

    def test_wrong_package_and_unknown_status_are_never_retried(self):
        next(self.path.glob("*.tar.xz")).write_bytes(b"damaged")
        with self.assertRaisesRegex(desk["Deferred"], "校验"):
            self.run_actions("apply")
        self.authority.challenge.assert_not_called()
        API["save"](self.setup.receipt, dict(group=NAME, action="install", operation="1"*32,
                                             target="2"*64, digest=None))
        with self.assertRaisesRegex(desk["Deferred"], "未知"):
            self.run_actions()
        self.assertTrue(self.setup.receipt.exists())
        self.assertEqual(self.status(), "absent")


if __name__ == "__main__":
    unittest.main()
