"""Offline desktop migration with temporary signing keys and unmodified updater sources."""
from contextlib import closing, nullcontext, redirect_stdout
import fcntl
import io
import json
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
import subprocess as sp
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve()
TOOLS = HERE.parents[2] / "tools"
PACK = runpy.run_path(str(TOOLS / "package-migration.py"))
API = PACK["API"]
BUILD = runpy.run_path(str(HERE.with_name("test_format.py")))
HISTORY = os.getenv("WDECK_MIGRATION_HISTORY")
TAG = "wd-50-0123456789ab"
PY = ["/usr/bin/python3", "-IB"]
REAL_RUN = sp.run
ARM = os.uname_result((*os.uname()[:4], "aarch64"))


def fixture_run(command, **options):
    if command[0] == "/usr/bin/ldd":
        # Cross-host tests use synthetic ARM headers, never run those files.
        return sp.CompletedProcess(command, 0, b"", b"")
    if command[:2] == PY:
        command = [*PY, HERE, "arm-fixture", *command[2:]]
    return REAL_RUN(command, **options)


class Migration(unittest.TestCase):
    def setUp(self):
        self.addCleanup(os.umask, os.umask(0o077))
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "home"
        self.data = self.root / "separate data"
        self.base = self.home / ".local/share/wdeck"
        self.runtime = self.root / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.assets = self.root / "release files"
        self.assets.mkdir()
        self.state = self.base / "update-state.json"
        self.trust = self.base / "update-trust.json"
        self.link = self.base / "current"
        self.db = self.data / "wdeck/library.sqlite"
        self.private = self.root / "key"
        self.public = self.root / "publisher.pem"
        self.output = self.root / "kit.tar.xz"
        self.kit = self.data / "applications" / ("wdeck-migrate-" + TAG)
        self.env = {"PATH": "/usr/bin:/bin", "HOME": str(self.home), "XDG_DATA_HOME": str(self.data),
                    "XDG_RUNTIME_DIR": str(self.runtime), "LC_ALL": "C.UTF-8", "TMPDIR": str(self.root)}
        self.enterContext(patch.dict(os.environ, self.env, clear=True))
        sp.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", self.private], check=True)
        sp.run(["openssl", "pkey", "-in", self.private, "-pubout", "-out", self.public], check=True)
        self.bundle(self.root / "new", TOOLS, self.assets, TAG, 50, version=2)
        with redirect_stdout(io.StringIO()):
            PACK["build"](self.assets, self.public, TAG, self.output)
        with tarfile.open(self.output) as archive:
            archive.extractall(self.kit.parent, filter="data")
        self.enterContext(patch.object(os, "uname", return_value=ARM))
        self.enterContext(patch.object(sp, "run", side_effect=fixture_run))
        self.app = runpy.run_path(str(self.kit / "wdeck-migrate.py"))
        self.entry = self.app["main"].__globals__

    def bundle(self, root, tools, assets, tag, serial, *, version):
        fixture = BUILD["Format"]()
        fixture.root, fixture.archive = root, assets / (tag + ".tar.xz")
        root.mkdir(mode=0o700, parents=True)
        fixture.tree("aarch64", version=1, components=version == 2)
        if "ARM_MANAGER" not in runpy.run_path(str(tools / "install-armada.py")):
            (root / "platform/armada/manager-session.py").unlink()
        for name in ("install-armada.py", "wdeck-update.py"):
            shutil.copyfile(tools / name, root / "platform/armada" / name)
        (root / "licenses/UnRAR.txt").write_text("fixture " + tag)
        (root / "SHA256SUMS").unlink()
        if version == 2:
            shutil.copyfile(TOOLS / "desktop-shortcut.py", root / "platform/armada/desktop-shortcut.py")
            API["INSTALL"]["write_layout"](root, "armada-aarch64")
            (root / API["INSTALL"]["LAYOUT"]).chmod(0o600)
        BUILD["seal"](root)
        fixture.pack()
        REAL_RUN([*PY, TOOLS / "sign-update.py", fixture.archive, "--serial", str(serial),
                  "--channel", "stable", "--signing-key", self.private], check=True, capture_output=True)

    def database(self):
        self.db.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        with closing(sqlite3.connect(self.db)) as db:
            db.execute("create table library(name text)")
            db.execute("insert into library values ('keep')")
            db.execute(f"pragma user_version={API['SCHEMA']}")
            db.commit()
        self.db.chmod(0o600)

    def ui(self, *answers):
        calls = []
        remaining = iter(answers)

        def dialog(*args):
            calls.append(args)
            if args[0] not in ("--error", "--msgbox"):
                return next(remaining)
            return ""

        with patch.dict(self.entry, dialog=dialog):
            self.app["main"]()
        self.assertEqual(list(remaining), [])
        return calls

    def journal(self):
        return json.loads(self.state.read_bytes())

    def test_archive_has_a_private_discoverable_directory_with_default_umask(self):
        data = self.root / "default"
        apps = data / "applications"
        apps.mkdir(parents=True)
        sp.run(["tar", "-xf", self.output, "-C", apps], check=True, umask=0o022)
        kit = apps / self.kit.name
        self.assertEqual(kit.stat().st_mode & 0o777, 0o700)
        record = json.loads((kit / "identity.json").read_bytes())
        record["release"] = json.loads((kit / "target.json").read_bytes())
        with patch.dict(os.environ, XDG_DATA_HOME=str(data)):
            self.assertTrue(API["desktop_kit"](record, API["key_bytes"](self.public.read_bytes())))

    def test_archive_and_desktop_launch_from_xdg_with_spaces(self):
        with self.assertRaises(FileExistsError):
            PACK["build"](self.assets, self.public, TAG, self.output)
        with self.assertRaises(SystemExit):
            PACK["build"](self.assets, self.public, "other", self.root / "other")
        with self.assertRaises(SystemExit):
            PACK["build"](self.assets, self.public, TAG, self.assets / "fourth")
        self.assertEqual((self.kit / "public.pem").read_bytes(), self.public.read_bytes())
        self.assertEqual(len(list(self.kit.iterdir())), 11)
        # Exercise the real GIO launcher with a pinned sentinel in place of KDialog.
        marker = self.root / "started"
        sentinel = ("from pathlib import Path\nimport sys\n"
                    f"Path({str(marker)!r}).write_text(str(sys.flags.isolated))\n").encode()
        (self.kit / "wdeck-migrate.py").write_bytes(sentinel)
        files = {p.name: p.read_bytes() for p in self.kit.iterdir() if p.suffix != ".desktop"}
        (self.kit / "wdeck-migrate.desktop").write_bytes(PACK["desktop"](self.kit.name, files))
        sp.run(["gio", "launch", self.kit / "wdeck-migrate.desktop"],
               capture_output=True, timeout=8, check=True)
        self.assertEqual(marker.read_text(), "1")

    def test_cancel_and_incompatible_library(self):
        with patch.object(os, "getuid", return_value=1000), patch.object(os, "geteuid", return_value=1000):
            menu, = self.ui(None)
            self.assertEqual(menu[2:4], ("cancel", "取消"))
            self.assertIn("公钥指纹", menu[1])
            self.assertEqual(self.ui("enroll")[-1][0], "--error")
            self.assertEqual(len(self.ui("install", None)), 2)
        self.assertFalse(self.base.exists())
        self.database()
        with closing(sqlite3.connect(self.db)) as db:
            db.execute("pragma user_version=7")
        if os.getuid():
            self.assertIn("不兼容", self.ui("install", str(self.assets))[-1][1])
        self.assertFalse(self.link.exists())

    @unittest.skipUnless(os.getuid(), "first enrollment requires an unprivileged uid")
    def test_signed_target_change_bad_signature_and_busy_core(self):
        other = self.root / "wrong folder"
        other.mkdir()
        self.bundle(self.root / "alternate", TOOLS, other, "wd-60-123456789abc", 60, version=2)
        self.assertIn("标签", self.ui("install", str(other))[-1][1])
        with API["INSTALL"]["session_lock"]():
            self.assertIn("先退出", self.ui("install", str(self.assets))[-1][1])
        (self.assets / "release.sig").write_bytes(bytes(64))
        self.assertIn("签名", self.ui("install", str(self.assets))[-1][1])
        self.assertFalse(self.base.exists())

    @unittest.skipUnless(os.getuid(), "first enrollment requires an unprivileged uid")
    def test_fresh_reentry_requires_live_enrollment_and_resumes_interruption(self):
        self.assertIn("安装完成", self.ui("install", str(self.assets) + "/")[-1][1])
        self.assertEqual(self.link.resolve().name, TAG)
        self.assertFalse(self.trust.exists())
        self.assertIn("首次登记", str(self.ui(None)))
        with patch.dict(os.environ, WDECK_APP_RUN_ID="fixture"):
            self.assertNotIn("enter", self.ui(None)[0])
        self.assertIn("无法确认", self.ui("enroll", str(self.assets))[-1][1])
        self.database()
        real = runpy.run_path

        def live(path, *args, **kwargs):
            if Path(path).name == "device-status.py":
                return {"inspect": lambda _: {"release": TAG, "formal_library": True, "schema": API["SCHEMA"]}}
            return real(path, *args, **kwargs)

        with patch.object(runpy, "run_path", side_effect=live):
            self.assertIn("登记完成", self.ui("enroll", str(self.assets))[-1][1])
            original = self.trust.read_bytes()
            self.trust.unlink()  # Initial journal durable, last bootstrap write lost.
            release = self.link.resolve()
            sp.run([*PY, release / "platform/armada/install-armada.py", "--verify-tree", release],
                   capture_output=True, check=True)
            self.assertFalse(self.trust.exists())
            self.assertIn("登记完成", self.ui("enroll", str(self.assets))[-1][1])
        self.assertEqual(self.trust.read_bytes(), original)
        self.assertNotIn("首次登记", str(self.ui(None)))
        self.assertIn("已确认生效", self.ui("check")[-1][1])
        next_feed = self.root / "next"
        next_feed.mkdir()
        later = "wd-72-0123456789ab"
        self.bundle(self.root / "later", TOOLS, next_feed, later, 72, version=2)
        self.assertEqual(self.latest(release, next_feed, install=True), "status")
        self.assertEqual(self.link.resolve().name, later)
        self.assertEqual(self.journal()["active"]["tag"], TAG)
        self.assertEqual(self.trust.read_bytes(), original)

    @unittest.skipUnless(os.getuid(), "desktop kit requires an unprivileged uid")
    def test_full_install_continues_only_the_unfinished_group(self):
        system = self.entry["SYSTEM"]
        module = system["Setup"].run.__globals__
        api = self.entry["API"]
        layout = api["INSTALL"]["release_layout"](self.root / "new")
        targets = {c["id"]: c["digest"] for c in layout["components"]}
        inventory = {"version": 1, "pending": None, "components": {
            k: dict(status="absent", digest=None, version=None, protocol=None, rollback=False) for k in targets}}
        applied = []
        client = Mock()
        client.inventory.side_effect = lambda: json.loads(json.dumps(inventory))

        def reserve(group, action, files):
            self.assertEqual(action, "install")
            self.assertEqual(len(files), 3)
            for fd, name in zip(files, ("release.json", "release.sig", TAG + ".tar.xz")):
                data = (self.assets / name).read_bytes()
                self.assertEqual(os.pread(fd, len(data), 0), data)
            client.group = group
            return b"A"*16, b"B"*32

        def command(method, binding):
            if method == "Cancel":
                return 5
            self.assertEqual(method, "Apply")
            group = client.group
            applied.append(group)
            inventory["components"][group].update(status="enabled", digest=targets[group],
                                                  version=targets[group], protocol=1, rollback=True)
            return 3

        client.reserve.side_effect = reserve
        client.command.side_effect = command
        with patch.dict(system, desktop=lambda: True, administrator=lambda *_: False), \
                patch.dict(module, desktop=lambda: True, administrator=lambda *_: False,
                           recovering=lambda: False, service=lambda _: nullcontext(client)), \
                patch.dict(api, system_inventory=client.inventory):
            menu, = self.ui(None)
            self.assertEqual(menu[2], "full")
            self.assertIn("install", menu)
            calls = self.ui("full", str(self.assets), "apply", "yes", None)
            self.assertIn("前端安装完成", calls[-1][1])
            self.assertIn("已取消", calls[-1][1])
            self.assertEqual(self.link.resolve().name, TAG)
            self.assertEqual(len(applied), 1)
            self.assertIn("已完成以下变更\n安装" + system["GROUP"][applied[0]], calls[-1][1])
            completed = self.ui("components", "apply", str(self.assets), "yes")
            self.assertIn("已处理所选变更", completed[-1][1])
            self.assertEqual(sorted(applied), sorted(targets))
            self.assertNotIn("apply", self.ui("components", None)[1])
            self.assertEqual(client.reserve.call_count, 3)
            with patch.dict(api, system_inventory=lambda: None):
                self.assertIn("独立管理员套件", self.ui("components")[-1][1])

    def test_only_fixed_independently_provisioned_admin_is_invoked(self):
        system = self.entry["SYSTEM"]
        module = system["Setup"].run.__globals__
        identity = json.loads((self.kit / "identity.json").read_bytes())
        self.assertEqual(identity["manifest"], API["digest"]((self.assets / "release.json").read_bytes()))
        target = json.loads((self.kit / "target.json").read_bytes())
        setup = system["Setup"](API, self.kit, API["Journal"](self.base), target,
                                API["key_bytes"](self.public.read_bytes()), lambda *_: "yes", Mock())
        script = self.kit / "wdeck-admin"
        script.write_text("not trusted")
        script.chmod(0o755)
        with patch.dict(module, ADMIN=self.kit), patch.object(sp, "run") as run:
            with self.assertRaises(system["Deferred"]):
                setup.admin("setup")
            run.assert_not_called()
        with patch.dict(module, desktop=lambda: True, administrator=lambda *_: True,
                        recovering=lambda: False, wait_idle=lambda: None), patch.object(sp, "run") as run:
            for code, message in ((126, "取消"), (127, "未获得"), (1, "未核实")):
                run.return_value.returncode = code
                with self.assertRaisesRegex(system["Deferred"], message):
                    setup.admin("setup")
                self.assertEqual(run.call_args.args[0],
                                 ["/usr/bin/pkexec", "--disable-internal-agent",
                                  Path("/var/usrlocal/libexec/wdeck-admin/wdeck-admin"),
                                  "setup", identity["manifest"]])
                self.assertIs(run.call_args.kwargs["stdin"], sp.DEVNULL)

    def latest(self, old, assets, *, extra=False, install=False):
        """Feed the original Github class its actual API and asset responses offline."""
        module = runpy.run_path(str(old / "platform/armada/wdeck-update.py"))
        tag = json.loads((assets / "release.json").read_bytes())["tag"]
        feeds = module["GITHUB_RELEASES"]
        names = ["release.json", "release.sig", tag + ".tar.xz"]
        if extra:
            names.append("attachment")
        listing = [{"name": name, "id": i, "state": "uploaded", "url": f"{feeds}/assets/{i}",
                    "size": (assets / name).stat().st_size if name != "attachment" else 1}
                   for i, name in enumerate(names, 1)]
        release = {"tag_name": tag, "id": 9, "draft": False, "prerelease": False,
                   "published_at": "fixture", "url": feeds + "/9", "assets": listing}

        def download(url, dest, *args, **kwargs):
            if url == module["GITHUB_LATEST"]:
                dest.write_bytes(API["encode"](release))
            else:
                shutil.copyfile(assets / names[int(url.rsplit("/", 1)[1]) - 1], dest)

        with patch.dict(module["manifest"].__globals__, fetch_http=download):
            journal = module["Journal"](self.base)
            journal.load()
            with tempfile.TemporaryDirectory() as temp, redirect_stdout(io.StringIO()) as stdout:
                try:
                    journal.action({"op": "check"}, Path(temp))
                except module["Failure"] as failure:
                    return str(failure)
                result = json.loads(stdout.getvalue())
            if install:
                self.assertEqual(result["candidate"], tag)
                proof = result["install"]
                meta = self.db.stat()
                with module["workspace"](self.base) as scratch, redirect_stdout(io.StringIO()), \
                        patch.dict(module["manifest"].__globals__, approve=lambda p: self.assertEqual(p, proof)):
                    journal.action({"op": "install", "proof": proof,
                                    "library": [meta.st_dev, meta.st_ino]}, scratch)
            return result["event"]

    def exercise(self, tools, tag, serial):
        self.database()
        before = self.db.read_bytes()
        self.base.mkdir(mode=0o700, parents=True)
        (self.base / "releases").mkdir(mode=0o700)
        old = self.base / "releases" / tag
        assets = self.root / "old"
        assets.mkdir()
        self.bundle(old, tools, assets, tag, serial, version=1)
        self.link.symlink_to("releases/" + tag)
        script = old / "platform/armada/wdeck-update.py"
        sp.run([*PY, script, "enroll", "--public", self.public, "--source", API["GITHUB_LATEST"],
                "--channel", "stable", "--serial", str(serial),
                "--tree", API["digest"]((old / "SHA256SUMS").read_bytes())], check=True, capture_output=True)
        trusted = self.trust.read_bytes()
        self.assertEqual(self.ui("enroll")[-1][0], "--error")
        self.assertEqual(self.trust.read_bytes(), trusted)
        with (self.base / "install.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertIn("先退出", self.ui("direct", str(self.assets))[-1][1])
        self.assertEqual(self.link.resolve(), old)
        if tools != TOOLS:
            self.assertEqual(sum(p.is_file() for p in old.rglob("*")), 41 if serial == 8 else 42)
            self.assertEqual(self.latest(old, self.assets, extra=True), "source")
            self.assertEqual(self.latest(old, self.assets), "malformed")
            result = sp.run([*PY, script, "direct", self.assets, TAG], capture_output=True)
            self.assertEqual(json.loads(result.stdout)["code"], "malformed")
            self.assertEqual(self.journal()["high"], serial)
            self.assertIsNone(self.journal()["seen"])
            # A v1 check can already advance high before any installation.
            newer = self.root / "v1"
            newer.mkdir()
            self.bundle(self.root / "bridge", TOOLS, newer, "wd-45-000000000045", 45, version=1)
            self.assertEqual(self.latest(old, newer), "status")
            self.assertEqual(self.journal()["high"], 45)
            self.assertIsNotNone(self.journal()["seen"])
            if serial == 8:
                result = sp.run([*PY, script, "direct", newer, "wd-45-000000000045"], capture_output=True)
                self.assertEqual(json.loads(result.stdout.splitlines()[-1])["code"], "incompatible")
        bundle = self.assets / (TAG + ".tar.xz")
        saved = bundle.read_bytes()
        bundle.write_bytes(saved[:-1])
        self.assertEqual(self.ui("direct", str(self.assets))[-1][0], "--error")
        self.assertEqual(self.link.resolve(), old)
        bundle.write_bytes(saved)
        self.assertIn("已选择", self.ui("direct", str(self.assets))[-1][1])
        selected = self.link.resolve()
        self.assertEqual(selected.name, TAG)
        self.assertEqual(self.journal()["active"]["tag"], tag)
        self.assertIn("尚未生效", self.ui("check")[-1][1])
        self.assertEqual(len(self.ui("recover", None)), 2)
        self.assertEqual(self.link.resolve(), selected)
        # Simulate a lost Journal.finish after the selection rename.
        state = self.journal()
        state["pending"], state["current"] = state["current"], state["active"]
        API["save"](self.state, state)
        self.assertIn("尚未生效", self.ui("check")[-1][1])
        self.assertIsNone(self.journal()["pending"])
        self.assertIn("已选回", self.ui("recover", tag)[-1][1])
        system = self.entry["SYSTEM"]
        module = system["Setup"].run.__globals__
        api = self.entry["API"]
        journal = api["Journal"](self.base)
        kit = system["Setup"](api, self.kit, journal, json.loads((self.kit / "target.json").read_bytes()),
                              api["key_bytes"](self.public.read_bytes()), Mock(), Mock())
        if tools == TOOLS:
            # Simulate interruption after the durable discard and before the
            # first unlink. The entire B tree and its original media still exist.
            self.assertTrue(kit.layouts()[0]["components"])
            record = journal.material_record()
            stored = journal.materials / "record.json"
            cleanup = {name: list(meta) for name, meta in api["evidence"](selected).items()}
            api["save"](stored, dict(record, cleanup=cleanup))
            with patch.dict(system, desktop=lambda: True, administrator=lambda *_: True), \
                    patch.dict(module, desktop=lambda: True, recovering=lambda: False), \
                    patch.dict(api, system_inventory=Mock(side_effect=AssertionError)):
                menu, = self.ui(None)
                self.assertIn("recover", menu)
                self.assertFalse({"direct", "full", "components"}.intersection(menu))
                with self.assertRaises(system["Deferred"]):
                    kit.run()
                kit.dialog.assert_not_called()
                kit.choose.assert_not_called()
            api["save"](stored, record)
            # A cancelled switch may retain the pending selection intent.
            recovered = self.journal()
            API["save"](self.state, dict(recovered, pending=recovered["prepared"]))
            with patch.dict(self.entry["SYSTEM"], desktop=lambda: True, administrator=lambda *_: False), \
                    patch.dict(self.entry["API"], system_inventory=lambda: None):
                self.assertIn("components", self.ui(None)[0])
            API["save"](self.state, recovered)
        inode = selected.stat().st_ino
        bundle.unlink()  # No second download for a withdrawn, intact copy.
        self.assertIn("已选择", self.ui("direct", str(self.assets))[-1][1])
        self.assertEqual(self.link.resolve().stat().st_ino, inode)
        # A normal signed update keeps exactly the original release inputs.
        with patch.dict(module, desktop=lambda: True):
            self.assertTrue(kit.layouts()[0]["components"])
            with kit.files(None) as inputs:
                self.assertEqual(os.pread(inputs[2], len(saved), 0), saved)
            kit.dialog.assert_not_called()
        current = selected / "platform/armada/wdeck-update.py"
        meta = self.db.stat()
        request = {"op": "activate", "library": [meta.st_dev, meta.st_ino]}
        with sp.Popen([*PY, HERE, "arm-fixture", current], stdin=sp.PIPE, stdout=sp.PIPE) as child:
            child.stdin.write(API["encode"](request) + b"\n")
            child.stdin.flush()
            self.assertEqual(json.loads(child.stdout.readline())["proof"], TAG)
            output, _ = child.communicate(API["encode"]({"commit": TAG}) + b"\n", timeout=10)
            self.assertEqual(json.loads(output)["active"], TAG)
        bundle.write_bytes(saved)
        self.assertEqual(self.latest(selected, self.assets), "status")
        self.assertIn("已确认生效", self.ui("check")[-1][1])
        if tools == TOOLS:
            self.reselect_materials(kit, saved)
        self.assertIn("已选回", self.ui("recover", tag)[-1][1])
        # The departed release remains in prepared during and after recovery.
        state = self.journal()
        self.assertEqual(state["prepared"], state["active"])
        with patch.dict(system, desktop=lambda: True, administrator=lambda *_: False), \
                patch.dict(api, system_inventory=lambda: None):
            self.assertNotIn("components", self.ui(None)[0])
            with self.assertRaises(system["Deferred"]):
                kit.layouts()
            state["active"], state["previous"] = state["current"], state["active"]
            API["save"](self.state, state)
            self.assertEqual(state["prepared"], state["previous"])
            self.assertNotIn("components", self.ui(None)[0])
            with self.assertRaises(system["Deferred"]):
                kit.layouts()
        self.assertEqual(self.link.resolve(), old)
        self.assertEqual(self.journal()["high"], 50)
        self.assertEqual(self.trust.read_bytes(), trusted)
        self.assertEqual(self.db.read_bytes(), before)

    def reselect_materials(self, kit, saved):
        kit.layouts()
        retained = kit.journal.materials
        before = self.journal()
        # A failure after handoff must not prompt or replay any authorization.
        with self.assertRaisesRegex(OSError, "lost reply"):
            with kit.files(None):
                raise OSError("lost reply")
        kit.dialog.assert_not_called()
        kit.dialog.return_value = str(self.assets)
        for name in ("record.json", "release.sig", "bundle"):
            path = retained / name
            original = path.read_bytes()
            damaged = bytes([original[0] ^ 1]) + original[1:]
            path.write_bytes(damaged)
            with kit.files(None) as inputs:
                self.assertEqual(os.pread(inputs[2], len(saved), 0), saved)
            self.assertEqual(path.read_bytes(), damaged)
            path.write_bytes(original)
        (retained / "bundle").unlink()
        with kit.files(None) as inputs:
            self.assertEqual(os.pread(inputs[2], len(saved), 0), saved)
        kit.dialog.return_value = None
        with self.assertRaisesRegex(self.entry["SYSTEM"]["Deferred"], "已取消"):
            with kit.files(None):
                self.fail("cancelled selection returned inputs")
        kit.dialog.return_value = str(self.assets)
        signature = self.assets / "release.sig"
        signature.write_bytes(b"0" * 64)
        with self.assertRaisesRegex(self.entry["API"]["Failure"], "signature"):
            with kit.files(None):
                self.fail("unsigned input accepted")
        self.assertFalse((retained / "bundle").exists())
        self.assertEqual(self.journal(), before)

    @unittest.skipUnless(os.getuid(), "desktop kit requires an unprivileged uid")
    def test_signed_direct_retry_withdraw_activate_and_rollback(self):
        self.exercise(TOOLS, "wd-31-000000000031", 31)


if HISTORY and os.getuid():
    for ref, serial, tag in (("wd-8-8ff087277f38", 8, "wd-8-8ff087277f38"),
                             ("04caf4ec", 23, "wd-23-04caf4ecadc7"),
                             ("33f0bfc", 24, "wd-24-33f0bfc9cd1e")):
        def history_test(self, ref=ref, serial=serial, tag=tag):
            self.exercise(Path(HISTORY) / ref / "tools", tag, serial)
        setattr(Migration, "test_historical_" + str(serial), history_test)


if __name__ == "__main__":
    if sys.argv[1:2] == ["arm-fixture"]:
        sys.argv = sys.argv[2:]
        with patch.object(os, "uname", return_value=ARM), patch.object(sp, "run", side_effect=fixture_run):
            runpy.run_path(sys.argv[0], run_name="__main__")
    else:
        unittest.main()
