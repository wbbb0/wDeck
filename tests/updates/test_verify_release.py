"""Exercise the delivery wrapper against a disposable Git history, without compiling."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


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
        (tools / "package-delivery.py").write_text("""import os, sys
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


if __name__ == "__main__":
    unittest.main()
