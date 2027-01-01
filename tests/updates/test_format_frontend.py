"""Run the existing transaction regressions with a v1 active and v2 candidate."""
import io
from pathlib import Path
import runpy
import subprocess
import tarfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
BASE = runpy.run_path(str(Path(__file__).with_name("test_frontend.py")))
INSTALL = BASE["INSTALL"]


class Transition(BASE["Frontend"]):
    def test_startup_anchors_registered_tree_without_mutating_journal(self):
        before = self.state.read_bytes()
        command = [*BASE["PY"], ROOT / "tools/install-armada.py", "--verify-tree", self.old]
        subprocess.run(command, env=self.env, check=True)
        trust = self.base / "update-trust.json"
        original = trust.read_bytes()
        trust.unlink()
        subprocess.run(command, env=self.env, check=True)
        BASE["write_private"](trust, original)
        (self.old / "platform/armada/devices.json").write_text("changed but correctly rehashed\n")
        BASE["Frontend"].seal(self, self.old)
        self.assertNotEqual(subprocess.run(command, env=self.env, capture_output=True).returncode, 0)
        self.assertEqual(self.state.read_bytes(), before)

    def seal(self, root):
        # The registered predecessor remains a real v1 tree. All later trees
        # use the same installed tool API with the new signed metadata.
        if root.name != "fixture-a":
            (root / INSTALL["LAYOUT"]).unlink(missing_ok=True)
            (root / "SHA256SUMS").unlink(missing_ok=True)
            INSTALL["write_layout"](root, BASE["API"]["TARGET"])
            (root / INSTALL["LAYOUT"]).chmod(0o600)
        super().seal(root)

    def pack(self):
        with tarfile.open(self.bundle, "w:xz", preset=0, format=tarfile.USTAR_FORMAT) as tar:
            for path in sorted(self.new.rglob("*")):
                if path.is_file():
                    name = path.relative_to(self.new).as_posix()
                    data = path.read_bytes()
                    entry = tarfile.TarInfo(name)
                    entry.size, entry.mode = len(data), INSTALL["file_mode"](name)
                    tar.addfile(entry, io.BytesIO(data))
        subprocess.run([*BASE["PY"], ROOT / "tools/sign-update.py", self.bundle, "--channel", "stable",
                        "--serial", "12", "--signing-key", self.private], capture_output=True, check=True)


def load_tests(loader, _tests, _pattern):
    selected = ["startup_anchors_registered_tree_without_mutating_journal",
                "prepare_cancel_restart_rollback_and_reuse", "booted_rollback_needs_fresh_manifest_to_select_newer_release",
                "corrupt_package_signature_and_identity", "stale_approval_configuration_and_recovery",
                "missing_trust_busy_and_low_space", "interrupt_reclaims_only_registered_scratch",
                "activation_requires_readiness_command_identity_and_selection",
                "renewal_updates_replay_protection_without_reinstalling",
                "direct_uses_the_same_history_and_cannot_reenroll",
                "offline_recovery_withdraws_a_failed_first_start_and_preserves_trust"]
    return unittest.TestSuite(Transition("test_" + name) for name in selected)


if __name__ == "__main__":
    unittest.main()
