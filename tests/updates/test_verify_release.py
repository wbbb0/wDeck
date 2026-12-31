"""Exercise the delivery wrapper against a disposable Git history, without compiling."""

import os
import runpy
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from unittest.mock import Mock, patch


SCRIPT = Path(__file__).resolve().parents[2] / "tools/verify-release"


class VerifyRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="wdeck verify ")
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.repo = self.work / "repo"
        self.repo.mkdir()
        self.output = self.work / "new delivery"
        self.tmp = self.work / "scratch"
        self.tmp.mkdir()
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        self.env.update(HOME=str(self.work), TMPDIR=str(self.tmp), WDECK_PREBUILT="1",
                        CARGO_TARGET_DIR=str(self.work / "stale"), GIT_CONFIG_NOSYSTEM="1")
        self.git("init", "-q")
        tools = self.repo / "tools"
        tools.mkdir()
        shutil.copyfile(SCRIPT, tools / SCRIPT.name)
        (tools / "check-linux").write_text("""set -eu
test "$1" = --ui
test ! -e extra && test ! -e .git
test "$CARGO_TARGET_DIR" = "$TMPDIR/target"
test -z "${WDECK_PREBUILT-}"
test ! -e fail
cp marker "$TMPDIR/checked"
""")
        (tools / "package-delivery.py").write_text("""import os
import runpy, sys
from pathlib import Path
arch, tag, dest = sys.argv[1:]
data = Path("marker").read_text()
assert data == (Path(os.environ["TMPDIR"]) / "checked").read_text()
Path(dest).mkdir()
(Path(dest) / "result").write_text(f"{arch} {tag} {data}")
""")
        (self.repo / "marker").write_text("first")
        self.git("add", ".")
        self.git("commit", "-qm", "first")
        self.first = self.git("rev-parse", "HEAD")

    def git(self, *args):
        return subprocess.check_output(
            ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", *args],
            cwd=self.repo, env=self.env, text=True).strip()

    def verify(self, *args, succeeds=True):
        p = subprocess.run(["bash", "repo/tools/verify-release", *args], cwd=self.work,
                           env=self.env, capture_output=True, text=True)
        self.assertEqual(p.returncode == 0, succeeds, p.stderr)
        self.assertEqual(list(self.tmp.iterdir()), [])
        return p.stdout

    def test_builds_only_the_checked_commit(self):
        (self.repo / "marker").write_text("dirty")
        (self.repo / "extra").touch()
        self.assertIn(self.first, self.verify())
        self.assertFalse(self.output.exists())
        self.verify("HEAD", "arm64", self.output.name)
        result = self.output / "result"
        self.assertEqual(result.read_text(), f"arm64 wd-{self.first[:12]} first")
        self.verify("HEAD", "arm64", self.output.name, succeeds=False)
        self.assertEqual(result.read_text(), f"arm64 wd-{self.first[:12]} first")

    def test_failure_publishes_nothing_and_an_earlier_commit_can_be_built(self):
        (self.repo / "fail").touch()
        self.git("add", "fail")
        self.git("commit", "-qm", "broken")
        for args in (("HEAD", "arm64"), ("--help", "arm64"), ("HEAD", "other")):
            self.verify(*args, self.output.name, succeeds=False)
            self.assertFalse(self.output.exists())
        self.verify(self.first, "x86_64", self.output.name)
        self.assertEqual((self.output / "result").read_text(), f"x86_64 wd-{self.first[:12]} first")

    def test_output_follows_the_callers_parent_directory(self):
        parent = self.work / "resolved"
        (parent / "subdir").mkdir(parents=True)
        (self.work / "link").symlink_to(parent / "subdir", target_is_directory=True)
        self.verify(self.first, "arm64", "link/../bundle")
        self.assertTrue((parent / "bundle/result").is_file())
        self.assertFalse((self.work / "bundle").exists())


    def test_serial_suffix_uses_the_verified_commit(self):
        self.verify(self.first, "arm64", self.output.name, "104")
        self.assertEqual((self.output / "result").read_text(), f"arm64 wd-104-{self.first[:12]} first")
        for invalid in ("0", "01", "x", "-5", "9223372036854775808"):
            self.verify(self.first, "arm64", "another-output", invalid, succeeds=False)


class IssueRelease(unittest.TestCase):
    def test_shared_serial_is_monotone_and_never_reinitialized(self):
        api = runpy.run_path(str(SCRIPT.with_name("issue-release.py")))
        with tempfile.TemporaryDirectory() as root:
            issuer = Path(root) / "issuer"
            api["initialize"](issuer, 103)
            self.assertEqual(api["reserve"](issuer), 104)
            with self.assertRaises(FileExistsError):
                api["initialize"](issuer, 1)
            self.assertEqual(api["reserve"](issuer), 105)
            with ThreadPoolExecutor(max_workers=4) as readers:
                actual = list(readers.map(lambda _: api["reserve"](issuer), range(4)))
            self.assertEqual(sorted(actual), [106, 107, 108, 109])

    def test_armada_handoff_files_are_a_pair_and_arm_only(self):
        api = runpy.run_path(str(SCRIPT.with_name("install-armada.py")))
        required = api["required_files"]("armada-aarch64")
        handoff = api["ARM_HANDOFF"]
        marker = b"armada-aarch64\n"
        api["compatible"](required, marker, "aarch64")
        api["compatible"](required | handoff, marker, "aarch64")
        only_one = {next(iter(handoff))}
        with self.assertRaises(SystemExit):
            api["compatible"](required | only_one, marker, "aarch64")
        x86 = api["required_files"]("gamescope-x86_64")
        with self.assertRaises(SystemExit):
            api["compatible"](x86 | handoff, b"gamescope-x86_64\n", "x86_64")

    def test_prepare_issues_only_new_complete_manager_layout(self):
        api = runpy.run_path(str(SCRIPT.with_name("issue-release.py")))
        globals_ = api["prepare"].__globals__
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            key = root / "key"
            key.touch()
            publish = Mock()
            def build(args, **_kwargs):
                if args[0] == "bash":
                    directory = Path(args[4])
                    directory.mkdir()
                    (directory / "wd-104-aaaaaaaaaaaa.tar.xz").write_bytes(b"fixture")
            for members, accepted in ((api["REQUIRED"] - api["INSTALL"]["ARM_MANAGER"], False),
                                      (api["REQUIRED"], True)):
                issuer = root / ("new" if accepted else "old")
                issuer.mkdir()
                signer = {"inspect_package": Mock(return_value=({"target": api["ARM"]}, dict.fromkeys(members)))}
                process = Mock(run=Mock(side_effect=build), check_output=Mock(return_value="a" * 40))
                delivery = Mock(run_path=Mock(return_value={"publish": publish}))
                with patch.dict(globals_, {"SIGN": signer, "subprocess": process, "runpy": delivery,
                                           "reserve": lambda _: 104}):
                    if accepted:
                        api["prepare"](issuer, "HEAD", key, 90)
                        self.assertEqual(process.run.call_count, 2)
                    else:
                        with self.assertRaisesRegex(SystemExit, "complete Armada"):
                            api["prepare"](issuer, "HEAD", key, 90)
                        self.assertEqual(process.run.call_count, 1)
            publish.assert_called_once()

    def test_armada_manager_is_optional_for_rollback_and_requires_handoff(self):
        api = runpy.run_path(str(SCRIPT.with_name("install-armada.py")))
        required = api["required_files"]("armada-aarch64")
        handoff, manager = api["ARM_HANDOFF"], api["ARM_MANAGER"]
        for installed in (required, required | handoff, required | handoff | manager):
            api["compatible"](installed, b"armada-aarch64\n", "aarch64")
        for installed, marker, machine in (
                (required | manager, b"armada-aarch64\n", "aarch64"),
                (api["required_files"]("gamescope-x86_64") | manager, b"gamescope-x86_64\n", "x86_64")):
            with self.assertRaises(SystemExit):
                api["compatible"](installed, marker, machine)
        issue = runpy.run_path(str(SCRIPT.with_name("issue-release.py")))
        self.assertEqual(issue["REQUIRED"], (required | handoff | manager) - {"SHA256SUMS"})


if __name__ == "__main__":
    unittest.main()
