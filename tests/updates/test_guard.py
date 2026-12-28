#!/usr/bin/python3
"""Exercise the resident guard against a real, disposable signing journal."""
import contextlib
import io
import json
import os
from pathlib import Path
import runpy
from types import SimpleNamespace
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
FIXTURE = runpy.run_path(str(HERE / "test_frontend.py"))
HANDOFF = runpy.run_path(str(HERE.parents[1] / "platform/armada/core-handoff.py"))


class GuardTests(unittest.TestCase):
    def setUp(self):
        self.f = fixture = FIXTURE["Frontend"]()
        self.addCleanup(fixture.doCleanups)
        fixture.setUp()
        self.enterContext(patch.dict(os.environ, fixture.env | {
            "WDECK_RUN_DIR": str(fixture.runtime), "WDECK_MANAGED": "1",
        }, clear=True))
        # Run the native validator/installer on this host. Only the seat and
        # the platform-specific list of resident files are synthetic.
        self.enterContext(patch.dict(HANDOFF["Guard"].preflight.__globals__, {
            "SUPPORTED": FIXTURE["API"]["TARGET"], "seat": lambda: "fixture",
            "RESIDENT": {"bin/wdeck-performance-recover", "platform/armada/wdeck-update.py"},
        }))
        self.guard = HANDOFF["Guard"](fixture.old)
        fixture.call("install", fixture.call("check")["install"])

    def arm(self, source):
        with HANDOFF["install_lock"](self.f.base):
            before = self.f.state.read_bytes()
            result = self.guard.preflight(source)
            self.assertEqual(self.guard.preflight(source, result[0])[:3], result[:3])
            self.assertEqual(before, self.f.state.read_bytes())
            proof, a, b, api, state, trust, link, login = result
            armed = SimpleNamespace(proof=proof, source_tree=a, target_tree=b, api=api,
                                    state=state, trust=trust, link=link, login=login)
            self.guard.before_boot(armed)
            self.assertFalse(self.guard.activation(armed))
            return armed

    def test_activate_then_restore_a_damaged_third_release(self):
        fixture = self.f
        first = self.arm(fixture.old)
        active = fixture.releases / fixture.new.name
        fixture.call("activate", running=active, require_selected=True)
        with HANDOFF["install_lock"](fixture.base):
            self.assertTrue(self.guard.activation(first))
            with self.assertRaises(HANDOFF["Refusal"]):
                self.guard.recover(first)
        fixture.new = fixture.release(fixture.home.parent / "fixture-c")
        fixture.bundle = fixture.feed / "fixture-c.tar.xz"
        fixture.pack()
        fixture.resign(serial=13)
        offer = fixture.call("check", running=active)
        fixture.call("install", offer["install"], running=active)
        second = self.arm(active)
        fixture.tool(fixture.releases / fixture.new.name).write_bytes(b"broken")
        with HANDOFF["install_lock"](fixture.base):
            with self.assertRaises(HANDOFF["Refusal"]):
                self.guard.before_boot(second)
            with contextlib.redirect_stdout(io.StringIO()):
                self.guard.recover(second)
            self.assertTrue(self.guard.activation(second, restoring=True))
        self.assertEqual(fixture.current.resolve(), active)
        self.assertEqual(json.loads(fixture.state.read_bytes())["high"], 13)

    def test_replaced_library_and_incompatible_resident_block_switch(self):
        fixture = self.f
        active = fixture.releases / fixture.new.name
        armed = self.arm(fixture.old)
        with HANDOFF["install_lock"](fixture.base):
            fixture.database.rename(fixture.database.with_suffix(".old"))
            fixture.database.write_bytes(fixture.database.with_suffix(".old").read_bytes())
            fixture.database.chmod(0o600)
            with self.assertRaises(HANDOFF["Refusal"]):
                self.guard.recover(armed)
            with self.assertRaises(HANDOFF["Refusal"]):
                self.guard.preflight(fixture.old, armed.proof)
            self.assertEqual(fixture.current.resolve(), active)
            with patch.dict(self.guard.preflight.__globals__, {
                "RESIDENT": {"platform/armada/supervise"}
            }):
                guard = HANDOFF["Guard"](fixture.old)
                with self.assertRaisesRegex(HANDOFF["Refusal"], "incompatible"):
                    guard.preflight(fixture.old)


if __name__ == "__main__":
    unittest.main()