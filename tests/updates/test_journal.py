"""User journal with disposable signed materials and read-only system replies."""
import os
from pathlib import Path
import runpy
import unittest
from types import SimpleNamespace
from unittest.mock import patch

BASE = runpy.run_path(str(Path(__file__).with_name("test_frontend.py")))
API = BASE["API"]


class Journal(unittest.TestCase):
    def setUp(self):
        self.f = BASE["Frontend"]()
        self.addCleanup(self.f.doCleanups)
        self.f.setUp()
        self.enterContext(patch.dict(os.environ, self.f.env, clear=True))
        self.addCleanup(os.umask, os.umask(0o077))
        self.events = []
        self.inventory = {"version": 1, "pending": None, "components": {
            name: {"status": "missing", "version": None, "digest": None, "protocol": None, "rollback": False}
            for name in API["INSTALL"]["SYSTEM_COMPONENTS"]}}
        self.enterContext(patch.dict(API["Journal"].action.__globals__,
                                    system_inventory=lambda: self.inventory,
                                    system_registration_present=lambda: False,
                                    emit=lambda **event: self.events.append(event), approve=lambda proof: None))

    def journal(self):
        journal = API["Journal"](self.f.base)
        journal.running = self.f.old.name
        journal.load()
        return journal

    def action(self, op, proof=None):
        journal = self.journal()
        info = self.f.database.stat()
        request = {"op": op, "proof": proof, "library": [info.st_dev, info.st_ino]}
        with API["workspace"](self.f.base) as scratch:
            if op == "discard":
                journal.discard_materials(request, scratch)
            else:
                journal.action(request, scratch)
        return self.events[-1]

    def prepare(self):
        self.action("check")
        return self.action("install", self.events[-1]["install"])

    def compatible(self):
        for state in self.inventory["components"].values():
            state.update(status="enabled", version="a" * 64, digest="a" * 64, protocol=1)

    def test_discovery_never_creates_a_kit(self):
        data = self.f.base / "empty-data"
        with patch.dict(os.environ, XDG_DATA_HOME=str(data)):
            self.assertFalse(API["desktop_kit"]({"release": {"tag": "example"}}, ""))
        self.assertFalse(data.exists())

    def test_current_layout_without_retained_material_and_rollback_selection(self):
        journal = self.journal()
        state = journal.data
        item = state["current"]
        name = API["INSTALL"]["LAYOUT"]
        layout = API["encode"]({"components": [{"id": "power", "digest": "b" * 64}]})
        checksums = (API["digest"](layout) + "  " + name + "\n").encode()
        item["tree"] = API["digest"](checksums)
        state.update(active=item, prepared=item)
        files = {"SHA256SUMS": checksums, name: layout}
        with patch.dict(journal.report.__globals__, read_regular=lambda path, _: files[path.name]):
            self.assertIsNone(journal.installable_prepared())
            self.assertEqual(journal.maintenance(None), {"power": "repair", "desktop_kit": False})
            self.compatible()
            state["high"] = item["serial"] + 1
            self.assertEqual(journal.maintenance(None)["power"], "review")
            self.inventory["components"]["power"].update(status="missing")
            self.assertEqual(journal.maintenance(None)["power"], "repair")
            files[name] += b" "
            self.assertIsNone(journal.maintenance(None))
        other = dict(item, tag="test-other")
        state.update(previous=other, prepared=other)
        self.assertIsNone(journal.installable_prepared())
        state.update(previous=None)
        self.assertEqual(journal.installable_prepared(), other)
        state.update(pending=other)
        self.assertEqual(journal.installable_prepared(), other)
        state.update(pending=item)
        self.assertIsNone(journal.installable_prepared())

    def test_incomplete_current_material_does_not_disable_status(self):
        self.prepare()
        journal = self.journal()
        record = journal.material_record()
        (journal.materials / "bundle").unlink()
        with self.assertRaisesRegex(API["Failure"], "materials"):
            journal.material_record()
        journal.data["previous"] = record["release"]
        self.assertIsNone(journal.material_record())
        self.assertEqual(journal.material_record(allow_incomplete=True), record)
        journal.report()
        self.assertNotIn("continue", self.events[-1])
        (journal.materials / "record.json").write_bytes(b"invalid")
        journal.report()
        self.assertNotIn("continue", self.events[-1])
        with self.assertRaises(API["Failure"]):
            journal.material_record(allow_incomplete=True)

    def test_system_wait_keeps_raw_materials_and_selection_without_ready(self):
        result = self.prepare()
        self.assertEqual(result["selected"], self.f.old.name)
        self.assertEqual(result["prepared"], self.f.new.name)
        self.assertEqual(result["reason"], "system-recovery")
        self.assertNotEqual(result["continue"], result["discard"])
        self.assertEqual(result["prepared_size"], self.f.bundle.stat().st_size)
        self.assertFalse(any(event["event"] == "ready" for event in self.events))
        self.assertEqual(self.f.current.resolve(), self.f.old)
        material = self.journal().materials
        self.assertEqual((material / "bundle").read_bytes(), self.f.bundle.read_bytes())
        self.assertIsNone(self.journal().data["pending"])
        self.assertEqual(self.journal().data["prepared"]["tag"], self.f.new.name)

    def test_continue_uses_local_original_and_only_selects_after_compatible_readback(self):
        waiting = self.prepare()
        self.compatible()
        self.f.bundle.unlink()
        with patch.dict(API["Journal"].action.__globals__, approve=lambda proof: self.assertEqual(proof, waiting["continue"])):
            result = self.action("continue", waiting["continue"])
        self.assertEqual(result["selected"], self.f.new.name)
        self.assertFalse(self.journal().materials.exists())
        progress = [event for event in self.events if event["event"] == "verify_progress"]
        self.assertTrue(progress)
        self.assertTrue(all(event["total"] == waiting["prepared_size"] for event in progress))

    def test_missing_service_after_managed_evidence_stays_unknown(self):
        waiting = self.prepare()
        self.inventory = None
        result = self.action("continue", waiting["continue"])
        self.assertEqual(result["reason"], "system-unavailable")
        self.assertEqual(result["system_state"], "unknown")
        self.assertEqual(result["selected"], self.f.old.name)

    def test_plain_old_user_can_update_without_installing_optional_components(self):
        self.inventory = None
        self.action("check")
        result = self.action("install", self.events[-1]["install"])
        self.assertEqual(result["selected"], self.f.new.name)
        self.assertEqual(result["selected_serial"], 12)
        self.assertEqual(result["source_kind"], "local")
        self.assertTrue(result["relogin_required"])

    def test_root_registration_without_reachable_service_is_not_unmanaged(self):
        self.inventory = None
        with patch.dict(API["Journal"].action.__globals__, system_registration_present=lambda: True):
            result = self.prepare()
        self.assertEqual(result["reason"], "system-unavailable")
        self.assertEqual(result["selected"], self.f.old.name)

    def test_expired_original_is_not_reauthorized(self):
        waiting = self.prepare()
        with patch.object(API["time"], "time", return_value=2**40), self.assertRaisesRegex(API["Failure"], "expired"):
            self.action("continue", waiting["continue"])
        self.assertEqual(self.f.current.resolve(), self.f.old)

    def test_cancelled_continue_keeps_original_for_fresh_confirmation(self):
        waiting = self.prepare()
        self.compatible()
        original = (self.journal().materials / "bundle").read_bytes()
        def cancel(_proof):
            raise API["Failure"]("cancelled")
        with patch.dict(API["Journal"].action.__globals__, approve=cancel), self.assertRaisesRegex(API["Failure"], "cancelled"):
            self.action("continue", waiting["continue"])
        journal = self.journal()
        self.assertEqual((journal.materials / "bundle").read_bytes(), original)
        self.assertEqual(self.f.current.resolve(), self.f.old)
        journal.report()
        result = self.action("continue", self.events[-1]["continue"])
        self.assertEqual(result["selected"], self.f.new.name)

    def test_corrupted_original_cannot_select_previously_unpacked_tree(self):
        waiting = self.prepare()
        bundle = self.journal().materials / "bundle"
        bundle.write_bytes(b"bad")
        with self.assertRaises(API["Failure"]):
            self.action("continue", waiting["continue"])
        self.assertEqual(self.f.current.resolve(), self.f.old)

    def test_higher_observed_serial_invalidates_old_continue(self):
        waiting = self.prepare()
        self.f.resign(tag="fixture-c", serial=13)
        result = self.action("check")
        self.assertNotIn("install", result)
        self.assertNotIn("candidate", result)
        with self.assertRaisesRegex(API["Failure"], "older"):
            self.action("continue", result["continue"])
        with self.assertRaises(API["Failure"]):
            self.action("continue", waiting["continue"])

    def test_discard_requires_its_own_proof_and_preserves_current(self):
        waiting = self.prepare()
        with self.assertRaises(API["Failure"]):
            self.action("discard", waiting["continue"])
        result = self.action("discard", waiting["discard"])
        self.assertEqual(result["selected"], self.f.old.name)
        self.assertEqual(result["discarded"], self.f.new.name)
        self.assertFalse(self.journal().materials.exists())
        self.assertIsNone(self.journal().data["prepared"])

    def test_unknown_material_file_is_preserved_on_discard(self):
        waiting = self.prepare()
        unknown = self.journal().materials / "user-file"
        unknown.write_bytes(b"preserve")
        with self.assertRaises(API["Failure"]):
            self.action("discard", waiting["discard"])
        self.assertEqual(unknown.read_bytes(), b"preserve")
        self.assertTrue((self.f.releases / self.f.new.name).exists())

    def test_material_inventory_rejects_replaced_symlink_before_reading_target(self):
        self.prepare()
        journal = self.journal()
        signature = journal.materials / "release.sig"
        signature.unlink()
        signature.symlink_to(self.f.private)
        with self.assertRaisesRegex(API["Failure"], "materials"):
            journal.material_record()
        self.assertTrue(self.f.private.is_file())
        self.assertTrue(signature.is_symlink())

    def test_changed_system_after_confirmation_blocks_selection(self):
        waiting = self.prepare()
        self.compatible()
        def revoke(_proof):
            self.inventory["pending"] = {"operation": "b" * 32, "target": "c" * 64, "component": "power"}
        with patch.dict(API["Journal"].action.__globals__, approve=revoke), self.assertRaisesRegex(API["Failure"], "system-required"):
            self.action("continue", waiting["continue"])
        self.assertEqual(self.f.current.resolve(), self.f.old)

    def test_interrupted_discard_retries_only_original_identity_with_new_confirmation(self):
        waiting = self.prepare()
        final = self.f.releases / self.f.new.name
        unlink = Path.unlink
        interrupted = []
        def fail_after_one(path, *args, **kwargs):
            result = unlink(path, *args, **kwargs)
            if path.is_relative_to(final) and not interrupted:
                interrupted.append(path)
                raise InterruptedError("simulated cleanup interruption")
            return result
        with patch.object(Path, "unlink", fail_after_one), self.assertRaises(InterruptedError):
            self.action("discard", waiting["discard"])
        journal = self.journal()
        journal.report()
        status = self.events[-1]
        self.assertEqual(status["update_phase"], "discarding")
        self.assertNotIn("continue", status)
        self.assertNotIn("prepared_size", status)
        with self.assertRaises(API["Failure"]):
            self.action("discard", waiting["discard"])
        calls = []
        with patch.dict(API["Journal"].action.__globals__, approve=lambda proof: calls.append(proof)):
            self.action("discard", status["discard"])
        self.assertEqual(calls, [status["discard"]])
        self.assertFalse(final.exists())
        self.assertFalse(self.journal().materials.exists())

    def test_inventory_is_pinned_to_root_and_never_requests_auth(self):
        names = []
        bus = SimpleNamespace(name_has_owner=lambda _: True,
                              start_service_by_name=lambda *args: names.append("start"),
                              get_name_owner=lambda _name: ":1.23", get_unix_user=lambda _name: 0,
                              close=lambda: names.append("close"))
        def method(name, interface):
            self.assertEqual((name, interface), ("Inventory", "org.wdeck.System1"))
            return lambda **kw: API["encode"](self.inventory)
        bus.get_object = lambda owner, path, **kw: SimpleNamespace(get_dbus_method=method)
        with patch.dict("sys.modules", dbus=SimpleNamespace(SystemBus=lambda **kw: bus)):
            self.assertEqual(API["system_inventory"](), self.inventory)
            bus.get_unix_user = lambda _name: 1000
            with self.assertRaisesRegex(API["Failure"], "system-state"):
                API["system_inventory"]()
        self.assertEqual(names.count("close"), 2)
        self.assertNotIn("start", names)

    def test_service_advice_is_group_scoped_and_does_not_imply_permission(self):
        groups = [{"id": key, "digest": "a" * 64} for key in self.inventory["components"]]
        advise = API["service_advice"]
        self.assertEqual(set(advise(groups, None, False).values()), {"setup"})
        self.assertEqual(set(advise(groups, None, True).values()), {"review"})
        self.assertEqual(set(advise(groups, self.inventory, True).values()), {"repair"})
        self.compatible()
        self.assertEqual(advise(groups, self.inventory, True), {})
        self.inventory["components"]["power"]["digest"] = "b" * 64
        self.assertEqual(advise(groups, self.inventory, True), {"power": "update"})
        self.inventory["components"]["power"]["status"] = "conflict"
        self.assertEqual(advise(groups, self.inventory, True), {"power": "review"})


class Handoff(unittest.TestCase):
    def test_component_change_after_arming_invalidates_binding(self):
        suite = runpy.run_path(str(Path(__file__).with_name("test_guard.py")))
        fixture = suite["GuardTests"]()
        self.addCleanup(fixture.doCleanups)
        fixture.setUp()
        armed = fixture.arm(fixture.f.old)
        inventory = {"version": 1, "pending": None, "components": {
            name: {"status": "absent", "version": None, "digest": None, "protocol": None, "rollback": False}
            for name in API["INSTALL"]["SYSTEM_COMPONENTS"]}}
        with patch.dict(armed.api, system_inventory=lambda: inventory):
            with self.assertRaisesRegex(suite["HANDOFF"]["Refusal"], "changed"):
                fixture.guard.before_boot(armed)


if __name__ == "__main__":
    unittest.main()
