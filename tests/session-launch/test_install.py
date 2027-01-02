#!/usr/bin/env python3
"""Install or roll back in a private HOME using synthetic package contents."""
import hashlib
import fcntl
import sqlite3
from contextlib import closing
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

INSTALL = Path(__file__).resolve().parents[2] / "tools/install-armada.py"
SPEC = runpy.run_path(str(INSTALL))
SHORTCUT = runpy.run_path(str(INSTALL.with_name("desktop-shortcut.py")))

class Installer(unittest.TestCase):
    scratch = None
    cli_timeout = 30

    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=self.scratch)
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.root = self.home / ".local/share/wdeck"
        self.current = self.root / "current"
        self.bundle = self.home / "fixture.tar.xz"
        self.runtime = self.home / "runtime"
        self.runtime.mkdir(mode=0o700)

    def pack(self, omit=None, extra=None, forged=False, library_version=1, marker=None, invalid_elf=False):
        target = SPEC["TARGETS"][os.uname().machine]
        names = SPEC["required_files"](target) - {"SHA256SUMS", omit}
        binary = Path("/usr/bin/true").read_bytes()
        manifest = []
        with tarfile.open(self.bundle, "w:xz", preset=1) as archive:
            def add(name, data):
                info = tarfile.TarInfo(name)
                info.size = len(data)
                archive.addfile(info, io.BytesIO(data))
            for name in sorted(names):
                data = binary if name.startswith("bin/") else b"#!/bin/sh\nexit 0\n"
                if name in SPEC["ARM_OLED"]:
                    data = INSTALL.with_name("armada-oled").read_bytes()
                if name == "bin/wdeck-home" and invalid_elf:
                    data = data[:18] + b"\0\0" + data[20:]
                if name == "platform/armada/build-target":
                    data = ((marker if marker is not None else target) + "\n").encode()
                if name=="platform/armada/library-version":
                    data=f"{library_version}\n".encode("ascii")
                add(name, data)
                manifest.append(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
            if forged:
                manifest[0] = "0"*64 + manifest[0][64:]
            add("SHA256SUMS", "".join(manifest).encode("ascii"))
            if extra:
                archive.addfile(extra)
        return hashlib.sha256(self.bundle.read_bytes()).hexdigest()

    def run_cli(self, tag, sha=None, success=True, restore=False):
        cmd = [sys.executable, "-I", "-B", str(INSTALL), tag]
        if sha is not None:
            cmd += ["--archive", str(self.bundle), "--sha256", sha]
        if restore:
            cmd.append("--restore-previous")
        result = subprocess.run(cmd, env={**os.environ, "HOME": str(self.home), "XDG_RUNTIME_DIR":str(self.runtime), "XDG_DATA_HOME":str(self.home/".local/share")},
                                text=True, capture_output=True, timeout=self.cli_timeout)
        self.assertEqual(success, result.returncode == 0, result.stderr[-500:])
        return result

    def two_releases(self):
        sha = self.pack()
        self.run_cli("one", sha)
        self.run_cli("two", self.pack(library_version=2))
        self.assertEqual(self.current.readlink(), Path("releases/two"))
        return self.root / "releases/one"

    def test_only_the_first_successful_install_can_set_startup(self):
        main = SPEC["main"]
        def first_boot(release):
            self.assertEqual(release, self.current.resolve(strict=True))
        def install(tag, sha=None):
            args = [str(INSTALL), tag]
            if sha:
                args.extend(["--archive", str(self.bundle), "--sha256", sha])
            with mock.patch.object(sys, "argv", args):
                main()
        env = {"HOME": str(self.home), "XDG_RUNTIME_DIR": str(self.runtime),
               "XDG_DATA_HOME": str(self.home/".local/share")}
        hook = mock.Mock(side_effect=first_boot)
        firefox = mock.Mock(side_effect=first_boot)
        old_mask = os.umask(0o077)
        self.addCleanup(os.umask, old_mask)
        with mock.patch.dict(os.environ, env), mock.patch.dict(
                main.__globals__, enable_first_boot=hook, register_firefox=firefox):
            with self.assertRaises(SystemExit):
                install("bad", self.pack(forged=True))
            hook.assert_not_called()
            firefox.assert_not_called()
            install("one", self.pack())
            install("two", self.pack())
            install("one")
            self.current.unlink()
            install("repair", self.pack())
            hook.assert_called_once_with(self.root / "releases/one")
            firefox.assert_called_once_with(self.root / "releases/one")

    def test_firefox_setup_is_optional_and_only_for_the_login_user(self):
        with mock.patch.object(subprocess, "run") as run, mock.patch.dict(os.environ, WDECK_TRIAL="0"):
            for uid, effective in ((0, 0), (1000, 0), (0, 1000), (1000, 1001)):
                with mock.patch.object(os, "getuid", return_value=uid), \
                     mock.patch.object(os, "geteuid", return_value=effective):
                    SPEC["register_firefox"](self.home)
            with mock.patch.object(os, "getuid", return_value=1000), \
                 mock.patch.object(os, "geteuid", return_value=1000):
                with mock.patch.dict(os.environ, WDECK_TRIAL="1"):
                    SPEC["register_firefox"](self.home)
                run.assert_not_called()
                run.side_effect = subprocess.TimeoutExpired("wdeck-session", 10)
                with mock.patch.object(sys, "stderr", io.StringIO()) as warning:
                    SPEC["register_firefox"](self.home)
                    self.assertIn("Firefox host", warning.getvalue())
            run.assert_called_once_with(
                [self.home / "bin/wdeck-session", "--firefox-native-host", "install"],
                timeout=10, check=True)

    def test_startup_is_optional_and_never_run_as_root(self):
        script = self.home / "platform/armada/startup"
        script.parent.mkdir(parents=True)
        with mock.patch.object(subprocess, "run") as run:
            with mock.patch.object(os, "geteuid", return_value=1000):
                SPEC["enable_first_boot"](self.home)
                run.assert_not_called()
                script.touch()
                run.side_effect = subprocess.CalledProcessError(1, "startup")
                with mock.patch.object(sys, "stderr", io.StringIO()) as warning:
                    SPEC["enable_first_boot"](self.home)
                    self.assertIn("Power settings", warning.getvalue())
            with mock.patch.object(os, "geteuid", return_value=0):
                SPEC["enable_first_boot"](self.home)
            run.assert_called_once_with(["/usr/bin/bash", script, "wdeck"], timeout=48, check=True)

    def test_arm_helper_syntax_is_checked_without_executing_it_on_any_host(self):
        path = self.home / "platform/armada/armada-oled"
        path.parent.mkdir(parents=True)
        path.write_bytes(INSTALL.with_name("armada-oled").read_bytes())
        scripts = SPEC["ARM_OLED"]
        self.assertTrue(scripts <= SPEC["EXECUTABLES"])
        SPEC["verify_scripts"](self.home, scripts)
        path.write_text("raise RuntimeError('installer must not run the helper')\n")
        SPEC["verify_scripts"](self.home, scripts)
        path.write_text("exit 0\n")
        with self.assertRaises(SyntaxError):
            SPEC["verify_scripts"](self.home, scripts)
        SPEC["verify_scripts"](self.home, set())

    def test_platform_manifest_and_legacy_rollbacks(self):
        arm, x86 = (SPEC["required_files"](SPEC["TARGETS"][machine]) for machine in ("aarch64", "x86_64"))
        compatible = SPEC["compatible"]
        compatible(arm, b"armada-aarch64\n", "aarch64")
        compatible(arm - SPEC["ARM_OLED"], b"armada-aarch64\n", "aarch64")
        compatible(x86, b"gamescope-x86_64\n", "x86_64")
        compatible(SPEC["FILES"], None, "aarch64")
        for manifest, marker, host in [
                (x86, None, "x86_64"), (arm, None, "x86_64"),
                (arm, b"gamescope-x86_64\n", "x86_64"),
                (x86, b"armada-aarch64\n", "aarch64"),
                (x86 | SPEC["ARM_OLED"], b"gamescope-x86_64\n", "x86_64"),
                (arm | x86, b"gamescope-x86_64\n", "x86_64"),
                (x86 - {"platform/armada/ally.json"}, b"gamescope-x86_64\n", "x86_64")]:
            with self.assertRaises(SystemExit):
                compatible(manifest, marker, host)
        self.run_cli("good", self.pack())
        for option in (dict(marker="other"), dict(invalid_elf=True)):
            self.run_cli("invalid", self.pack(**option), success=False)
            self.assertEqual(self.current.readlink(), Path("releases/good"))

    def test_desktop_shortcuts_are_repeatable_and_do_not_replace_user_files(self):
        self.two_releases()
        wrapper = self.current / "platform/armada/enter"
        wrapper.write_text("#!/usr/bin/bash\n# --from-plasma --desktop\n")
        wrapper.chmod(0o700)
        desktop = self.home / "Desktop"
        desktop.mkdir()
        item = desktop / "wdeck-session.desktop"
        app = self.home / ".local/share/applications/wdeck-session.desktop"
        def run(remove=False):
            before = os.umask(0o077)
            try:
                SHORTCUT["apply"](self.home,remove)
            finally:
                os.umask(before)
        inspect = SHORTCUT["status"]
        self.assertEqual(inspect(self.home), "absent")
        self.assertFalse(app.parent.exists())
        run()
        self.assertEqual(inspect(self.home), "installed")
        item.unlink()
        self.assertEqual(inspect(self.home), "incomplete")
        self.assertFalse(item.exists())
        run()
        self.assertTrue(os.access(item,os.X_OK))
        self.assertIn("/wdeck/start-desktop", item.read_text())
        launcher = self.root / "start-desktop"
        self.assertEqual(launcher.read_bytes(), SHORTCUT["LAUNCHER"])
        self.assertEqual(item.read_bytes(),app.read_bytes())
        item.write_text("unrelated")
        self.assertEqual(inspect(self.home), "conflict")
        with self.assertRaises(SystemExit):
            run(True)
        self.assertTrue(app.exists())
        self.assertEqual(item.read_text(),"unrelated")
        item.unlink()
        item.symlink_to(app)
        with self.assertRaises(SystemExit):
            run()
        item.unlink()
        run(True)
        self.assertFalse(app.exists())
        self.assertFalse(item.exists())
        self.assertFalse(launcher.exists())

    def test_desktop_supports_localized_directory_and_rollback(self):
        old = self.two_releases()
        desktop = self.home / "我的 桌面"
        desktop.mkdir()
        (self.home / ".config").mkdir()
        (self.home / ".config/user-dirs.dirs").write_text('XDG_DESKTOP_DIR="$HOME/我的 桌面"\n')
        wrapper = self.current / "platform/armada/enter"
        wrapper.write_text('#!/usr/bin/bash\n# --from-plasma --desktop\nprintf "launched %s" "$1"\n')
        wrapper.chmod(0o700)
        (self.current / "SHA256SUMS").write_text(
            f"{hashlib.sha256(wrapper.read_bytes()).hexdigest()}  platform/armada/enter\n"
        )
        mask = os.umask(0o077)
        try:
            SHORTCUT["apply"](self.home, False)
        finally:
            os.umask(mask)
        self.assertTrue((desktop / "wdeck-session.desktop").is_file())
        launcher = self.root / "start-desktop"
        # Use a local fake for the incompatible-version dialog.
        launcher.write_text(launcher.read_text().replace("kdialog --title", "echo --title"))
        result = subprocess.run([launcher], capture_output=True, text=True, timeout=3)
        self.assertEqual(result.stdout, "launched --desktop")
        self.run_cli(old.name)
        result = subprocess.run([launcher], capture_output=True, text=True, timeout=3)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Desktop entry unavailable", result.stdout)

    def test_install_select_and_reselect_without_touching_user_data(self):
        old = self.two_releases()
        db = self.root / "library.sqlite"
        db.write_bytes(b"independent")
        self.run_cli("one",success=False)
        self.assertEqual(db.read_bytes(),b"independent")
        self.assertEqual(self.current.readlink(), Path("releases/two"))
        db.unlink()
        with closing(sqlite3.connect(db)) as conn:
            conn.executescript("CREATE TABLE probe(value TEXT); INSERT INTO probe VALUES('independent'); PRAGMA user_version=1;")
        db.chmod(0o600)
        before=db.read_bytes()
        self.run_cli("one")
        self.assertTrue((old / "bin/wdeck-home").stat().st_mode & 0o100)
        self.assertEqual(self.current.resolve(), old)
        self.run_cli("one", self.pack(), success=False)
        self.run_cli("missing", success=False)
        self.run_cli("../elsewhere", success=False)
        self.assertEqual(self.current.resolve(), old)
        self.assertEqual(db.read_bytes(), before)
        self.assertEqual(list(self.root.glob(".current-*")), [])

    def test_failed_install_leaves_old_version_and_no_staging(self):
        sha = self.pack()
        self.run_cli("keep", sha)
        link = tarfile.TarInfo("bin/not-allowed")
        link.type = tarfile.SYMTYPE
        link.linkname = "/etc/passwd"
        self.run_cli("bad", "0" * 64, success=False)
        for opts in (dict(forged=True), dict(omit="bin/wdeck-session"),
                     dict(extra=link), dict(extra=tarfile.TarInfo("../unwanted"))):
            self.run_cli("bad", self.pack(**opts), success=False)
            self.assertEqual(self.current.readlink(), Path("releases/keep"))
            self.assertEqual([p.name for p in (self.root / "releases").iterdir()], ["keep"])
            self.assertFalse((self.home / "unwanted").exists())

    def test_rollback_checks_execution_and_ownership_before_changing_current(self):
        old = self.two_releases()
        exe = old / "bin/wdeck-home"
        for mode in (0o600, 0o720, 0o707):
            exe.chmod(mode)
            self.run_cli("one", success=False)
            self.assertEqual(self.current.readlink(), Path("releases/two"))
        exe.chmod(0o700)
        old.chmod(0o755)
        self.run_cli("one", success=False)
        self.assertEqual(self.current.readlink(), Path("releases/two"))
        old.chmod(0o700)
        self.run_cli("one")

    def test_rollback_rejects_linked_extra_or_modified_files(self):
        old = self.two_releases()
        extra = old / "unexpected"
        extra.mkdir()
        self.run_cli("one", success=False)
        extra.rmdir()
        manifest = old / "SHA256SUMS"
        copy = self.home / "outside"
        manifest.rename(copy)
        manifest.symlink_to(copy)
        self.run_cli("one", success=False)
        manifest.unlink()
        manifest.hardlink_to(copy)
        self.run_cli("one", success=False)
        manifest.unlink()
        copy.rename(manifest)
        (old / "bin/wdeck-home").write_bytes(b"changed")
        self.run_cli("one", success=False)
        self.assertEqual(self.current.readlink(), Path("releases/two"))

    def migration_fixture(self):
        self.two_releases()
        self.library=self.root/"library.sqlite"
        self.copy=self.root/"library-v1-00000000-0000-4000-8000-000000000001.sqlite"
        for path in (self.copy,self.library):
            with closing(sqlite3.connect(path)) as db:
                db.executescript("""
                    CREATE TABLE preferences (name TEXT PRIMARY KEY,value TEXT);
                    CREATE TABLE library (id TEXT PRIMARY KEY,steam TEXT,record TEXT);
                    CREATE TABLE workflow_tasks (task_key TEXT PRIMARY KEY, data TEXT);
                    CREATE TABLE storage_jobs (state TEXT);
                    PRAGMA user_version=1;
                    INSERT INTO preferences VALUES('theme','one');
                """)
            path.chmod(0o600)
        with closing(sqlite3.connect(self.library)) as db:
            db.executescript("""
                PRAGMA user_version=2;
                PRAGMA journal_mode=WAL;
                CREATE TABLE storage_operation_intents (id TEXT PRIMARY KEY, record TEXT);
                CREATE TABLE library_upgrades (previous INTEGER PRIMARY KEY, backup TEXT,sha256 TEXT);
                UPDATE preferences SET value='two';
            """)
            db.execute("INSERT INTO library_upgrades VALUES(1,?,?)",
                       (self.copy.name,hashlib.sha256(self.copy.read_bytes()).hexdigest()))
            db.commit()

    def rollback(self, ok=False):
        result=subprocess.run([sys.executable,"-I","-B",str(INSTALL),"one","--restore-v1"],
                env={**os.environ,"HOME":str(self.home),"XDG_DATA_HOME":str(self.home/".local/share"),
                     "XDG_RUNTIME_DIR":str(self.runtime)},text=True,capture_output=True,timeout=8)
        self.assertEqual(ok,result.returncode==0,result.stderr[-800:])
        self.assertEqual(self.current.readlink(),Path("releases/one" if ok else "releases/two"))
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],1 if ok else 2)
            self.assertEqual(db.execute("SELECT value FROM preferences").fetchone()[0],"one" if ok else "two")

    def test_cannot_switch_to_old_program_without_its_verified_database(self):
        self.migration_fixture()
        self.run_cli("one",success=False)
        self.assertEqual(self.current.readlink(),Path("releases/two"))
        self.rollback(ok=True)
        newer,=self.root.glob("library-v2-*.sqlite")
        with closing(sqlite3.connect(newer)) as db:
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchall(),[("ok",)])
            self.assertEqual(db.execute("SELECT value FROM preferences").fetchone()[0],"two")
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],2)

    def test_release_link_and_restore_share_session_lock_and_rollback_faults(self):
        self.migration_fixture()
        state=self.runtime/"wdeck"
        previous=self.root/"releases/one"
        replace=Path.replace
        observed=[]
        def fault(path, other):
            if other==self.current:
                with (state/"core.lock").open("rb") as attempt:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(attempt,fcntl.LOCK_EX|fcntl.LOCK_NB)
                observed.append(path.readlink())
                if len(observed)==1:
                    raise OSError("selection failed")
            return replace(path,other)
        base_env={"HOME":str(self.home),"XDG_DATA_HOME":str(self.home/".local/share"),
                  "XDG_RUNTIME_DIR":str(self.runtime)}
        def unchanged():
            self.assertEqual(self.current.readlink(),Path("releases/two"))
            self.assertEqual(list(self.root.glob(".current-*")),[])
            with closing(sqlite3.connect(self.library)) as db:
                self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],2)
                self.assertEqual(db.execute("SELECT value FROM preferences").fetchone()[0],"two")
        installer=SPEC["select_release"]
        mask=os.umask(0o077)
        try:
            with mock.patch.dict(os.environ,base_env):
                with mock.patch.object(Path,"symlink_to",side_effect=OSError("disk full")):
                    with self.assertRaisesRegex(OSError,"disk full"):
                        installer(previous,self.root,True)
                unchanged()
                self.assertEqual(list(self.root.glob("library-v2-*.sqlite")),[])
                with mock.patch.object(Path,"replace",fault):
                    with self.assertRaisesRegex(OSError,"selection failed"):
                        installer(previous,self.root,True)
                    unchanged()
                    sync=SPEC["sync_dir"]
                    def sync_fault(folder):
                        if self.current.readlink()==Path("releases/one"):
                            raise OSError("selection sync failed")
                        sync(folder)
                    with mock.patch.dict(installer.__globals__,{"sync_dir":sync_fault}):
                        with self.assertRaisesRegex(OSError,"selection sync failed"):
                            installer(previous,self.root,True)
                unchanged()
                self.assertEqual(observed,[Path("releases/one"),Path("releases/one"),Path("releases/two")])
            self.rollback(ok=True)
        finally:
            os.umask(mask)

    def test_legacy_select_excludes_a_migration_even_without_restore(self):
        self.two_releases()
        state=self.runtime/"wdeck"
        state.mkdir(mode=0o700,exist_ok=True)
        with (state/"core.lock").open("wb") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            self.run_cli("one", success=False)
        self.assertEqual(self.current.readlink(),Path("releases/two"))

    def test_restore_v2_from_v3_keeps_a_verified_copy(self):
        self.migration_fixture()
        self.run_cli("three",self.pack(library_version=3))
        previous=self.root/"library-v2-00000000-0000-4000-8000-000000000002.sqlite"
        with closing(sqlite3.connect(self.library)) as db:
            with closing(sqlite3.connect(previous)) as old:
                db.backup(old)
                old.execute("PRAGMA journal_mode=DELETE")
            previous.chmod(0o600)
            db.execute("PRAGMA user_version=3")
            db.execute("INSERT INTO library_upgrades VALUES(2,?,?)",
                       (previous.name,hashlib.sha256(previous.read_bytes()).hexdigest()))
            db.commit()
        self.run_cli("two",success=False)
        with mock.patch.dict(os.environ,{"HOME":str(self.home),"XDG_RUNTIME_DIR":str(self.runtime),
                                          "XDG_DATA_HOME":str(self.home/".local/share")}):
            mask=os.umask(0o077)
            try:
                SPEC["select_release"](self.root/"releases/two",self.root,True)
            finally:
                os.umask(mask)
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],2)
        keep,=self.root.glob("library-v3-*.sqlite")
        with closing(sqlite3.connect(keep)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],3)

    def test_v4_relative_entry_restores_matching_v3_only(self):
        self.migration_fixture()
        self.run_cli("three",self.pack(library_version=3))
        self.run_cli("four",self.pack(library_version=4))
        previous=self.root/"library-v3-00000000-0000-4000-8000-000000000003.sqlite"
        with closing(sqlite3.connect(self.library)) as db:
            db.execute("INSERT INTO library VALUES('a',null,?)",('{"install":{"root":"/game","entry":"/game/bin/a"}}',))
            db.execute("PRAGMA user_version=3")
            db.commit()
            with closing(sqlite3.connect(previous)) as old:
                db.backup(old)
                old.execute("PRAGMA journal_mode=DELETE")
            previous.chmod(0o600)
            db.execute("PRAGMA user_version=4")
            db.execute("INSERT INTO library_upgrades VALUES(3,?,?)",
                       (previous.name,hashlib.sha256(previous.read_bytes()).hexdigest()))
            db.execute("UPDATE library SET record=?",('{"install":{"root":"/game","entry":"bin/a","position_version":1}}',))
            db.commit()
        with mock.patch.dict(os.environ,{"HOME":str(self.home),"XDG_RUNTIME_DIR":str(self.runtime),
                                          "XDG_DATA_HOME":str(self.home/".local/share")}):
            mask=os.umask(0o077)
            try:
                with self.assertRaisesRegex(SystemExit,"paths or identities changed"):
                    SPEC["select_release"](self.root/"releases/three",self.root,True)
                with closing(sqlite3.connect(self.library)) as db:
                    db.execute("UPDATE library SET record=?",('{"install":{"root":"/game","entry":"bin/a"}}',))
                    db.commit()
                SPEC["select_release"](self.root/"releases/three",self.root,True)
            finally:
                os.umask(mask)
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],3)
            self.assertIn("/game/bin/a",db.execute("SELECT record FROM library").fetchone()[0])

    def test_latest_can_be_staged_while_core_is_active_without_touching_the_library(self):
        self.migration_fixture()
        self.run_cli("four", self.pack(library_version=4))
        with (self.runtime/"wdeck/core.lock").open("rb") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            self.run_cli("next", self.pack(library_version=SPEC["LIBRARY_VERSION"]))
            self.assertEqual(self.current.readlink(),Path("releases/next"))
            self.run_cli("four", success=False)
            self.run_cli("two",success=False)
            self.run_cli("one",success=False)
            self.assertEqual(self.current.readlink(),Path("releases/next"))
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0],2)
            self.assertEqual(db.execute("SELECT value FROM preferences").fetchone()[0],"two")

    def test_file_operation_marker_blocks_older_readers_before_database_access(self):
        self.migration_fixture()
        self.run_cli("five", self.pack(library_version=5))
        self.run_cli("six", self.pack(library_version=6))
        markers = self.root / "filesystem-operations"
        markers.mkdir(mode=0o700)
        marker = markers / "file-00000000-0000-4000-8000-000000000006"
        marker.touch(mode=0o600)
        rejected = self.run_cli("five", success=False)
        self.assertIn("an unfinished filesystem operation needs review", rejected.stderr)
        self.assertEqual(self.current.readlink(), Path("releases/six"))
        marker.unlink()
        self.run_cli("five")
        self.assertEqual(self.current.readlink(), Path("releases/five"))

    def _filesystem_upgrade(self, source, target, *, game=None):
        self.migration_fixture()
        self.run_cli(f"v{target}", self.pack(library_version=target))
        previous = self.root / f"library-v{target}-00000000-0000-4000-8000-{target:012d}.sqlite"
        if game is None:
            game = '{"install":{"root":"/library/fixture","entry":"bin/game","origin":{"fixture":true}}}'
        file_tables = """
            CREATE TABLE file_actions (id TEXT PRIMARY KEY, settled INTEGER);
            CREATE TABLE library_transfers (id TEXT PRIMARY KEY, settled INTEGER);
            CREATE TABLE current_directory_proofs (installation TEXT PRIMARY KEY, position INTEGER, data TEXT);
        """
        with closing(sqlite3.connect(self.library)) as db:
            db.executescript("""
                CREATE TABLE detached_games (id TEXT PRIMARY KEY, record TEXT);
                CREATE TABLE library_uninstalls (id TEXT PRIMARY KEY, ticket TEXT, record TEXT, committed INTEGER);
                CREATE TABLE reattached_jobs (job TEXT PRIMARY KEY, installation TEXT, active INTEGER);
                CREATE TABLE fresh_managed_imports (id TEXT PRIMARY KEY);
                UPDATE preferences SET value='old-theme' WHERE name='theme';
            """)
            if target >= 6:
                db.executescript(file_tables)
            db.execute(f"PRAGMA user_version={target}")
            db.execute("INSERT INTO library VALUES ('game',NULL,?)", (game,))
            db.commit()

        self.run_cli(f"v{source}", self.pack(library_version=source))
        with closing(sqlite3.connect(self.library)) as db:
            previous.touch(mode=0o600, exist_ok=False)
            with closing(sqlite3.connect(previous)) as copy:
                db.backup(copy)
                self.assertEqual(copy.execute("PRAGMA journal_mode=DELETE").fetchone(), ("delete",))
            digest = hashlib.sha256(previous.read_bytes()).hexdigest()
            if target < 6:
                db.executescript(file_tables)
            db.execute(f"PRAGMA user_version={source}")
            db.execute("UPDATE preferences SET value='new-theme' WHERE name='theme'")
            db.execute("INSERT INTO library_upgrades VALUES (?,?,?)", (target, previous.name, digest))
            db.commit()
        return previous, digest, game

    def _assert_filesystem_rollback(self, source, target):
        previous, digest, game = self._filesystem_upgrade(source, target)
        self._restore_filesystem(source, target, previous, digest, game)

    def _restore_filesystem(self, source, target, previous, digest, game):
        rejected = self.run_cli(f"v{target}", success=False)
        self.assertIn("release cannot open this database", rejected.stderr)
        self.assertEqual(self.current.readlink(), Path(f"releases/v{source}"))
        self.assertFalse(list(self.root.glob(f"library-v{source}-*.sqlite")))

        # The opt-in real-release suite supplies the actual session for this step.
        self.run_cli(f"v{target}", restore=True)
        self.assertEqual(self.current.readlink(), Path(f"releases/v{target}"))
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (target,))
            self.assertEqual(db.execute("SELECT value FROM preferences WHERE name='theme'").fetchone(), ("old-theme",))
            self.assertEqual(db.execute("SELECT id, record FROM library").fetchall(), [("game", game)])
            file_tables = db.execute("""
                SELECT name FROM sqlite_schema
                WHERE name IN ('file_actions', 'library_transfers', 'current_directory_proofs')
            """).fetchall()
            self.assertEqual(len(file_tables), 3 if target >= 6 else 0)

        kept, = self.root.glob(f"library-v{source}-*.sqlite")
        with closing(sqlite3.connect(kept.as_uri() + "?mode=ro", uri=True)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (source,))
            self.assertEqual(db.execute("SELECT value FROM preferences WHERE name='theme'").fetchone(), ("new-theme",))
            self.assertEqual(db.execute("PRAGMA integrity_check").fetchall(), [("ok",)])
            self.assertEqual(db.execute("PRAGMA journal_mode").fetchone(), ("delete",))
        self.assertEqual(hashlib.sha256(previous.read_bytes()).hexdigest(), digest)
        if source == 7 and target == 5:
            self.assertFalse(list(self.root.glob("library-v6-*.sqlite")))

    def test_v6_calls_the_installation_verifier_then_keeps_its_database_on_rollback(self):
        self._assert_filesystem_rollback(source=6, target=5)

    def test_v7_restores_a_direct_v5_upgrade_and_keeps_its_database(self):
        self._assert_filesystem_rollback(source=7, target=5)

    def test_v7_restores_a_v6_upgrade_and_keeps_its_database(self):
        self._assert_filesystem_rollback(source=7, target=6)

    def test_rollback_to_single_draft_release_requires_snapshot(self):
        self._assert_filesystem_rollback(source=8, target=7)

    def test_v7_cannot_restore_a_v6_snapshot_with_a_completed_import(self):
        previous, _, _ = self._filesystem_upgrade(source=7, target=6)
        card = "import:00000000-0000-4000-8000-000000000042"
        with closing(sqlite3.connect(previous)) as old, old:
            old.execute("INSERT INTO workflow_tasks VALUES (?,?)", (card, '{"step":"Done"}'))
        digest = hashlib.sha256(previous.read_bytes()).hexdigest()
        with closing(sqlite3.connect(self.library)) as db, db:
            db.execute("UPDATE library_upgrades SET sha256=? WHERE previous=6", (digest,))
            self.assertEqual(db.execute("SELECT * FROM workflow_tasks").fetchall(), [])

        rejected = self.run_cli("v6", success=False, restore=True)
        self.assertIn("pending tasks or file operations need review", rejected.stderr)
        self.assertEqual(self.current.readlink(), Path("releases/v7"))
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (7,))
            self.assertEqual(db.execute("SELECT value FROM preferences WHERE name='theme'").fetchone(), ("new-theme",))
        self.assertFalse(list(self.root.glob("library-v7-*.sqlite")))
        self.assertEqual(hashlib.sha256(previous.read_bytes()).hexdigest(), digest)

    def test_v5_can_restore_matching_v4_after_the_uninstall_journal_is_clear(self):
        self.migration_fixture()
        self.run_cli("four", self.pack(library_version=4))
        self.run_cli("five", self.pack(library_version=5))
        previous = self.root / "library-v4-00000000-0000-4000-8000-000000000004.sqlite"
        game = '{"install":{"root":"/library/VN/Fixture","entry":"bin/play.exe"}}'
        with closing(sqlite3.connect(self.library)) as db:
            db.execute("PRAGMA user_version=4")
            db.execute("INSERT INTO library VALUES('a',NULL,?)", (game,))
            db.commit()
            with closing(sqlite3.connect(previous)) as copy:
                db.backup(copy)
                copy.execute("PRAGMA journal_mode=DELETE")
            previous.chmod(0o600)
            db.executescript("""
                PRAGMA user_version=5;
                CREATE TABLE detached_games (id TEXT PRIMARY KEY, record TEXT);
                CREATE TABLE library_uninstalls (id TEXT PRIMARY KEY, ticket TEXT,
                                                 record TEXT, committed INTEGER);
                CREATE TABLE reattached_jobs (job TEXT PRIMARY KEY, installation TEXT, active INTEGER);
                CREATE TABLE fresh_managed_imports (id TEXT PRIMARY KEY);
                UPDATE preferences SET value='five';
            """)
            db.execute("INSERT INTO library_upgrades VALUES(4,?,?)",
                       (previous.name, hashlib.sha256(previous.read_bytes()).hexdigest()))
            db.commit()

        self.run_cli("four", success=False)
        for committed in (0, 1):
            with closing(sqlite3.connect(self.library)) as db, db:
                db.execute("INSERT INTO library_uninstalls VALUES('a','ticket',?,?)", (game, committed))
            result = self.run_cli("four", success=False, restore=True)
            self.assertIn("pending tasks or file operations need review", result.stderr)
            with closing(sqlite3.connect(self.library)) as db, db:
                db.execute("DELETE FROM library_uninstalls")
        with closing(sqlite3.connect(self.library)) as db, db:
            db.execute("DELETE FROM library WHERE id='a'")
            db.execute("INSERT INTO detached_games VALUES('a',?)", (game,))
        result = self.run_cli("four", success=False, restore=True)
        self.assertIn("paths or identities changed", result.stderr)
        self.assertEqual(self.current.readlink(), Path("releases/five"))
        with closing(sqlite3.connect(self.library)) as db, db:
            db.execute("DELETE FROM detached_games WHERE id='a'")
            db.execute("INSERT INTO library VALUES('a',NULL,?)", (game,))

        self.run_cli("four", restore=True)
        self.assertEqual(self.current.readlink(), Path("releases/four"))
        with closing(sqlite3.connect(self.library)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 4)
            self.assertEqual(db.execute("SELECT record FROM library").fetchone()[0], game)
        retained, = self.root.glob("library-v5-*.sqlite")
        with closing(sqlite3.connect(retained)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 5)
            self.assertEqual(db.execute("SELECT value FROM preferences").fetchone()[0], "five")

    def test_reject_active_session_changed_install_and_damaged_backup(self):
        self.migration_fixture()
        state=self.runtime/"wdeck"
        state.mkdir(mode=0o700,exist_ok=True)
        with (state/"core.lock").open("wb") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            self.rollback()
        with closing(sqlite3.connect(self.library)) as db:
            for table in ("storage_operation_intents","workflow_tasks"):
                db.execute(f"INSERT INTO {table} VALUES('x','x')")
                db.commit()
                self.rollback()
                db.execute(f"DELETE FROM {table}")
                db.commit()
            db.execute("INSERT INTO library VALUES('a',null,?)",('{"install":{"root":"/changed","entry":"/changed/a"}}',))
            db.commit()
        self.rollback()
        with closing(sqlite3.connect(self.library)) as db:
            db.execute("DELETE FROM library")
            db.commit()
        with closing(sqlite3.connect(self.copy)) as db:
            db.execute("INSERT INTO preferences VALUES('other','mismatch')")
            db.commit()
        self.rollback()
        self.assertFalse(list(self.root.glob("library-v2-*.sqlite")))

    def test_reject_previous_unfinished_cleanup_and_unrelated_wal(self):
        self.migration_fixture()
        foreign=self.copy.with_name(self.copy.name+"-wal")
        foreign.write_bytes(b"preserve")
        self.rollback()
        self.assertEqual(foreign.read_bytes(),b"preserve")
        foreign.unlink()
        with closing(sqlite3.connect(self.copy)) as old:
            old.execute("INSERT INTO storage_jobs VALUES(?)",('"cancel_pending"',))
            old.commit()
        with closing(sqlite3.connect(self.library)) as db:
            db.execute("UPDATE library_upgrades SET sha256=?",(hashlib.sha256(self.copy.read_bytes()).hexdigest(),))
            db.commit()
        self.rollback()
        self.assertFalse(list(self.root.glob("library-v2-*.sqlite")))

if __name__ == "__main__":
    unittest.main()
