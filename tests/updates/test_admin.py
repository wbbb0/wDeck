"""Non-root administrator media and transaction tests. No host login, policy or service."""
import base64
from contextlib import ExitStack, nullcontext
import json
import os
from pathlib import Path
import runpy
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch
import zlib

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import test_components as fixtures
sys.path.pop(0)
sys.path.insert(0, str(ROOT / "platform/armada/admin"))
sys.path.insert(0, str(fixtures.SYSTEM))
import admin_install as admin
sys.path[:2] = []
fmt, c, API = fixtures.fixtures, fixtures.c, fixtures.API
PACKAGE = runpy.run_path(str(ROOT / "tools/package-admin.py"))


def signed_assets(tmp, key, serial):
    assets = tmp.base / str(serial)
    assets.mkdir()
    tag = f"wd-{serial}-0123456789ab"
    tmp.archive = assets / (tag + ".tar.xz")
    tmp.pack()
    doc = fmt.SIGN["make_index"](tmp.archive, channel="stable", serial=serial,
                                 valid_days=2, now=int(time.time()))
    (assets / "release.json").write_bytes(API["encode"](doc))
    subprocess.run(["/usr/bin/openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key,
                    "-in", assets / "release.json", "-out", assets / "release.sig"], check=True)
    return assets, tag


class Cut(BaseException):
    pass


class Host:
    def __init__(self):
        self.active = False
        self.fail = False

    def desktop(self):
        return "seat"

    def available(self):
        return self.active, self.active

    def verify(self, active, external):
        assert not external
        if self.fail:
            self.fail = False
            raise RuntimeError("undiscoverable")
        self.active = active


@unittest.skipIf(os.getuid() == 0, "non-root fixture only")
class Admin(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = fmt.Format()
        tmp.setUp()
        cls.addClassCleanup(tmp.doCleanups)
        cls.tree = tmp.root
        cls.base = tmp.base
        tmp.tree("aarch64", version=1)
        (tmp.root / "SHA256SUMS").unlink()
        for name in ("wdeck-update.py", "install-armada.py"):
            (tmp.root / "platform/armada" / name).write_bytes((ROOT / "tools" / name).read_bytes())
        (tmp.root / "platform/armada/handheld.py").write_bytes((ROOT / "platform/armada/handheld.py").read_bytes())
        runpy.run_path(str(ROOT / "tools/package-delivery.py"))["materials"](tmp.root, "armada-aarch64")
        fmt.seal(tmp.root)

        def generate(name):
            key = tmp.base / name
            subprocess.run(["/usr/bin/openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
            public = key.with_suffix(".pem")
            subprocess.run(["/usr/bin/openssl", "pkey", "-in", key, "-pubout", "-out", public], check=True)
            return key, public

        cls.key, cls.public = generate("release")
        cls.admin_key, cls.admin_public = generate("manager")
        cls.releases = {}
        for serial in (50, 57):
            assets, tag = signed_assets(tmp, cls.key, serial)
            output = cls.base / ("media" + str(serial))
            PACKAGE["build"](assets, cls.public, tag, cls.admin_key, output,
                             {name: tmp.root / "system" / name for name in ("armada-update", "power")})
            script = output / "wdeck-admin"
            subprocess.run(["/usr/bin/openssl", "pkeyutl", "-verify", "-rawin", "-pubin",
                            "-inkey", cls.admin_public, "-in", script, "-sigfile", output / "wdeck-admin.sig"],
                           check=True)
            payload = runpy.run_path(str(script))["MEDIA"]
            files = {k: base64.b64decode(v) for k, v in
                     json.loads(zlib.decompress(base64.b64decode(payload))).items()}
            cls.releases[serial] = files, script.read_bytes()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.host = Host()
        self.paths = {}
        self.addCleanup(patch.stopall)

        def isolated(path):
            self.assertTrue(path.is_relative_to(self.root))
            while path != self.root:
                info = path.lstat()
                self.assertTrue(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o022)
                path = path.parent

        patch.object(admin, "private_directory", isolated).start()
        patch.object(c, "private_directory", isolated).start()
        patch.object(admin.power_adapter, "guard", return_value=nullcontext()).start()
        patch.object(admin.power_adapter, "before_publish", return_value=32).start()
        patch.object(admin.armada_adapter, "_trusted", return_value=(fixtures.HELPER, {})).start()
        for adapter in (admin.power_adapter, admin.armada_adapter):
            targets = {}
            for key, (path, mode) in adapter.targets.items():
                path = self.root / path.relative_to("/")
                path.parent.mkdir(parents=True, exist_ok=True)
                targets[key] = path, mode
                self.paths[key] = path, mode
            patch.object(adapter, "targets", targets).start()
        self.start(50)

    def start(self, serial):
        files, script = self.releases[serial]
        work = self.root / str(serial)
        work.mkdir(exist_ok=True)
        for name, data in files.items():
            (work / name).write_bytes(data)
        item = admin.Installer(files, work, script, os.getuid(), fixtures.BOARD)
        item.host = self.host

        def local(path):
            return self.root / path.relative_to("/")

        for field in ("admin", "kit", "pending", "code", "state", "config", "action"):
            setattr(item, field, local(getattr(item, field)))
        item.managed = item.code, item.state, item.config
        item.alternates = tuple(map(local, item.alternates))
        item.paths = {k: (local(p), mode) for k, (p, mode) in item.paths.items()}
        item.admin.mkdir(parents=True, exist_ok=True, mode=0o700)
        (self.root / "etc/dbus-1").mkdir(exist_ok=True)
        self.item = item
        self.manifest = item.descriptor["manifest"]

    def run_action(self, action):
        self.item.execute(action, None if action == "provision" else self.manifest)

    def install(self):
        self.run_action("provision")
        self.run_action("setup")

    def test_release_and_administrator_have_separate_trust(self):
        assets = self.base / "50"
        with self.assertRaises(SystemExit):
            PACKAGE["build"](assets, self.public, "wd-50-0123456789ab", self.key, self.root / "bad", {})
        (self.item.work / "release.sig").write_bytes(bytes(64))
        with self.assertRaises(Exception):
            self.run_action("provision")
        self.assertFalse(self.item.kit.exists())
        self.start(50)
        self.run_action("provision")
        with self.assertRaises(RuntimeError):
            self.item.execute("setup", "a" * 64)
        self.assertFalse(self.item.state.exists())
        (self.item.kit / "admin.json").chmod(0o666)
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.assertFalse(self.item.state.exists())

    def test_reject_signed_unit_or_policy_different_from_audited_installer(self):
        for name in ("service", "policy.rules"):
            with self.subTest(member=name):
                tmp = fmt.Format()
                tmp.setUp()
                self.addCleanup(tmp.doCleanups)
                shutil.copytree(self.tree, tmp.root, dirs_exist_ok=True)
                member = tmp.root / "system/armada-update" / name
                member.write_bytes(member.read_bytes() + b"\n")
                (tmp.root / fmt.INSTALL["LAYOUT"]).unlink()
                (tmp.root / "SHA256SUMS").unlink()
                fmt.INSTALL["write_layout"](tmp.root, "armada-aarch64")
                fmt.seal(tmp.root)
                assets, tag = signed_assets(tmp, self.key, 50)
                output = tmp.base / "media"
                with self.assertRaisesRegex(SystemExit, "Installer differs from release: " + name):
                    PACKAGE["build"](assets, self.public, tag, self.admin_key, output, {})
                self.assertFalse(output.exists())

    def test_jump_upgrade_revoke_reenroll_and_reject_downgrade(self):
        self.install()
        before = self.item.snapshot()
        self.assertEqual(API["decode"](before["state"])["high"], 50)
        self.start(57)
        self.install()
        self.assertEqual(API["decode"](self.item.snapshot()["state"])["high"], 57)
        self.run_action("revoke")
        self.assertTrue(all(not p.exists() for p in self.item.managed))
        self.assertFalse(self.host.active)
        self.assertEqual(API["decode"](self.item.snapshot()["retired"])["high"], 57)
        marker = self.item.paths["proof"][0]
        self.assertEqual(marker.read_bytes(), f"wdeck-system-retired-v1 {os.getuid()} {fixtures.BOARD}\n".encode())
        self.assertEqual(stat.S_IMODE(marker.lstat().st_mode), 0o644)
        self.assertEqual(marker.lstat().st_nlink, 1)
        self.start(50)
        with self.assertRaisesRegex(RuntimeError, "older"):
            self.run_action("provision")
        self.start(57)
        self.run_action("setup")
        self.assertFalse(marker.exists())
        self.assertEqual(API["decode"](self.item.snapshot()["state"])["high"], 57)

    def test_revoke_rechecks_both_groups_before_issuing_receipt(self):
        self.install()
        verify = self.host.verify
        for key in ("system/armada-update/service", "system/power/lease"):
            with self.subTest(key=key):
                path, mode = self.paths[key]

                def reappeared(active, external):
                    verify(active, external)
                    if not active:
                        c.write_member(path, b"foreign", mode)

                with patch.object(self.host, "verify", reappeared), self.assertRaisesRegex(
                        RuntimeError, "component reappeared"):
                    self.run_action("revoke")
                self.assertFalse(self.item.paths["proof"][0].exists())
                self.assertEqual(path.read_bytes(), b"foreign")
                self.assertTrue(self.host.active)
                path.unlink()

    def test_retirement_receipt_commit_and_compensation(self):
        self.install()
        marker = self.item.paths["proof"][0]
        with patch.object(self.item, "finish", side_effect=Cut), self.assertRaises(Cut):
            self.run_action("revoke")
        self.assertTrue(marker.is_file())
        self.assertTrue(self.item.pending.is_dir())
        self.run_action("recover")
        self.assertFalse(marker.exists())
        self.run_action("revoke")
        token = marker.read_bytes()
        with patch.object(self.host, "verify", side_effect=Cut), self.assertRaises(Cut):
            self.run_action("setup")
        self.assertFalse(marker.exists())
        self.assertTrue(self.item.pending.is_dir())
        self.run_action("recover")
        self.assertEqual(marker.read_bytes(), token)
        self.assertFalse(self.item.pending.exists())
        marker.write_bytes(b"wrong owner")
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.assertEqual(marker.read_bytes(), b"wrong owner")

    def test_legacy_adoption_keeps_protected_images_after_helper_loss(self):
        for key, (path, mode) in self.paths.items():
            c.write_member(path, (self.tree / key).read_bytes(), mode)
        self.install()
        snapshot = self.item.snapshot()
        state = API["decode"](snapshot["state"])
        trust = API["decode"](snapshot["trust"])
        material = admin.Material(API, trust, self.item.state, self.item.adapters)
        backend = c.Components(material, lambda: fixtures.BOARD, Mock())
        self.assertEqual(state["groups"].keys(), trust["legacy"].keys())
        for name, image in state["groups"].items():
            self.assertEqual(image["digest"], trust["legacy"][name])
            self.assertEqual(material.verified(name, image), backend._files(name))
        for key in ("system/armada-update/service", "system/power/lease"):
            self.paths[key][0].unlink()
        self.assertEqual({row["status"] for row in backend.inventory()["components"].values()}, {"missing"})
        backend.authority.peer.return_value = fixtures.OWNER
        binding = backend.reserve(fixtures.OWNER, "repair", ["armada-update"], [])
        self.assertEqual(backend.cancel(fixtures.OWNER, *binding), c.CANCELLED)

    def test_independently_approved_unmanaged_power_gains_no_lease_or_local_repair(self):
        power = self.root / "old"
        power.mkdir()
        for key, (path, mode) in admin.power_adapter.targets.items():
            data = (self.tree / key).read_bytes()
            if key.endswith("/lease"):
                data = data.replace(admin.power_adapter.PROTOCOL, b"# previous lease")
            c.write_member(power / Path(key).name, data, mode)
            c.write_member(path, data, mode)
        self.item.trust["legacy"]["power"] = PACKAGE["legacy_digest"]("power", power)
        self.install()
        material = admin.Material(API, self.item.trust, self.item.state, self.item.adapters)
        backend = c.Components(material, lambda: fixtures.BOARD, Mock())
        with patch.object(admin.power_adapter, "request") as request:
            self.assertEqual(backend.lease(fixtures.OWNER, "acquire", 10, 20), 2)
            request.assert_not_called()
        self.paths["system/power/lease"][0].unlink()
        backend.authority.peer.return_value = fixtures.OWNER
        with self.assertRaises(RuntimeError):
            backend.reserve(fixtures.OWNER, "repair", ["power"], [])

    def test_untracked_or_changed_old_group_preserved(self):
        self.run_action("provision")
        power = {k: p for k, p in self.paths.items() if k.startswith("system/power/")}
        for key, (path, mode) in power.items():
            c.write_member(path, (self.tree / key).read_bytes(), mode)
        lease = power["system/power/lease"][0]
        original = lease.read_bytes()
        lease.write_bytes(original + b"# foreign")
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.assertFalse(self.item.state.exists())
        self.assertNotEqual(lease.read_bytes(), original)
        lease.write_bytes(original)
        self.run_action("setup")
        with self.assertRaisesRegex(RuntimeError, "still installed"):
            self.run_action("revoke")
        self.assertTrue(self.host.active)
        self.assertEqual(lease.read_bytes(), original)

    def test_onboarding_rejects_external_paths_and_missing_records(self):
        self.run_action("provision")
        target = self.item.paths["unit"][0]
        c.write_member(target, b"foreign", 0o644)
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.assertEqual(target.read_bytes(), b"foreign")
        target.unlink()
        self.run_action("setup")
        (self.item.state / "state.json").unlink()
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.assertFalse((self.item.state / "state.json").exists())

    def test_busy_and_unsupported_activation_do_not_establish_trust(self):
        self.run_action("provision")
        with patch.object(admin.power_adapter, "guard", side_effect=BlockingIOError):
            with self.assertRaises(BlockingIOError):
                self.run_action("setup")
        self.host.fail = True
        with self.assertRaisesRegex(RuntimeError, "undiscoverable"):
            self.run_action("setup")
        self.assertFalse(self.item.pending.exists())
        self.assertEqual(self.item.snapshot(), {})
        self.run_action("setup")

    def test_registration_gate_and_existing_service_lock(self):
        self.install()
        check = runpy.run_path(str(self.item.code / "system-service"))["verify_registration"]
        with patch.dict(check.__globals__, ADMIN=self.item.admin, HERE=self.item.code,
                        trusted=Mock(), pwd=Mock(getpwnam=Mock(return_value=Mock(pw_uid=self.item.uid)))):
            self.assertEqual(check()["high"], 50)
            self.item.pending.mkdir()
            with self.assertRaises(RuntimeError):
                check()
            self.item.pending.rmdir()
            extra = self.item.code / "unlisted.py"
            extra.write_bytes(b"unknown")
            with self.assertRaises(RuntimeError):
                check()
            extra.unlink()
            member = self.item.code / "components.py"
            previous = member.read_bytes()
            member.write_bytes(previous + b"# different")
            with self.assertRaises(RuntimeError):
                check()
            with self.assertRaises(RuntimeError):
                self.run_action("setup")
            member.write_bytes(previous)
        c.write_member(self.item.state / "lock", b"", 0o600)
        with patch.object(c, "exclusive", side_effect=BlockingIOError), self.assertRaises(BlockingIOError):
            self.run_action("revoke")
        self.assertFalse(self.item.pending.exists())
        self.assertTrue(self.host.active)

    def test_legacy_high_water_mark_and_authority_revalidation(self):
        self.install()
        state = API["decode"](self.item.snapshot()["state"])
        state.update(high=60, seen="a" * 64)
        API["save"](self.item.state / "state.json", state)
        self.start(57)
        self.run_action("provision")
        with self.assertRaisesRegex(RuntimeError, "older"):
            self.run_action("setup")
        self.assertEqual(API["decode"](self.item.snapshot()["state"]), state)
        with patch.object(self.host, "desktop", side_effect=["seat", "seat", "seat", "other"]):
            with self.assertRaises(RuntimeError):
                self.run_action("revoke")
        self.assertTrue(self.host.active)
        self.assertFalse(self.item.pending.exists())
        self.assertEqual(API["decode"](self.item.snapshot()["state"]), state)

    def test_interrupted_install_update_and_removal_preserve_prior_values(self):
        self.run_action("provision")
        for serial, action in ((50, "setup"), (57, "setup"), (57, "revoke"), (57, "setup")):
            with self.subTest(serial=serial, action=action):
                self.start(serial)
                self.run_action("provision")
                self.item.directories()
                before = self.item.snapshot()
                write = self.item.write

                def cut(*args):
                    write(*args)
                    raise Cut()

                with patch.object(self.item, "write", cut), self.assertRaises(Cut):
                    self.run_action(action)
                self.assertTrue(self.item.pending.exists())
                for other in ("provision", "setup", "revoke"):
                    with self.assertRaises(RuntimeError):
                        self.run_action(other)
                self.run_action("recover")
                self.assertEqual(self.item.snapshot(), before)
                self.assertFalse(self.item.pending.exists())
                self.run_action(action)

    def test_interruption_and_external_change_leave_intent(self):
        self.run_action("provision")
        with patch.object(self.host, "verify", side_effect=Cut), self.assertRaises(Cut):
            self.run_action("setup")
        changed = self.item.code / "components.py"
        previous = changed.read_bytes()
        changed.write_bytes(b"foreign")
        with self.assertRaisesRegex(RuntimeError, "external change"):
            self.run_action("recover")
        self.assertEqual(changed.read_bytes(), b"foreign")
        self.assertTrue(self.item.pending.exists())
        changed.write_bytes(previous)
        self.run_action("recover")
        self.assertEqual(self.item.snapshot(), {})

    def test_identity_and_unsettled_reservation(self):
        self.install()
        self.item.uid += 1
        with self.assertRaises(RuntimeError):
            self.run_action("setup")
        self.item.uid -= 1
        state = API["decode"](self.item.snapshot()["state"])
        state["receipts"].append(dict(state=c.VERIFYING))
        API["save"](self.item.state / "state.json", state)
        with self.assertRaisesRegex(RuntimeError, "reserved"):
            self.run_action("setup")
        self.assertEqual(API["decode"](self.item.snapshot()["state"]), state)

    def test_private_bus_install_authorize_maintain_disable_and_revoke(self):
        from gi.repository import Gio, GLib
        sys.path.insert(0, str(fixtures.SYSTEM))
        import endpoint
        sys.path.pop(0)

        self.install()
        snapshot = self.item.snapshot()
        policy = snapshot["bus"].decode().replace('user="root"', f'user="{os.getuid()}"')
        policy = policy.replace('user="armada"', f'user="{os.getuid()}"')
        config = self.root / "private.conf"
        policy_file = self.root / "control.conf"
        policy_file.write_text(policy)
        config.write_text(f"""<busconfig>
          <type>session</type><listen>unix:tmpdir={self.root}</listen>
          <policy context="default">
            <allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/>
          </policy>
          <include>{policy_file}</include>
        </busconfig>""")
        daemon = subprocess.Popen(["dbus-daemon", "--nofork", "--print-address=1", "--config-file=" + str(config)],
                                  stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        self.addCleanup(daemon.stdout.close)
        self.addCleanup(daemon.wait, timeout=3)
        self.addCleanup(daemon.terminate)
        address = daemon.stdout.readline().strip()
        self.assertTrue(address.startswith("unix:"))

        def connect():
            flags = Gio.DBusConnectionFlags
            bus = Gio.DBusConnection.new_for_address_sync(
                address, flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
            bus.set_exit_on_close(False)
            self.addCleanup(lambda: None if bus.is_closed() else bus.close_sync(None))
            return bus

        bus, client = connect(), connect()
        authority = Mock()
        sender = client.get_unique_name()
        authority.peer.return_value = c.Peer(sender, os.getuid(), os.getpid(), 41, "session")
        challenge = authority.challenge.return_value
        challenge.sender = sender
        adapter = fixtures.Adapter(self.root)
        adapter.targets = admin.armada_adapter.targets
        material = admin.Material(API, API["decode"](snapshot["trust"]), self.item.state,
                                  {fixtures.NAME: adapter, "power": admin.power_adapter})
        backend = c.Components(material, lambda: fixtures.BOARD, authority)
        dispatcher = endpoint.Endpoint(backend)
        self.addCleanup(dispatcher.pool.shutdown)
        node = endpoint.interface()
        bus.register_object(endpoint.OBJECT, node.interfaces[0], dispatcher.call, None, None)
        result = bus.call_sync(endpoint.DBUS, "/org/freedesktop/DBus", endpoint.DBUS, "RequestName",
                               GLib.Variant("(su)", (endpoint.NAME, 4)), GLib.VariantType.new("(u)"),
                               Gio.DBusCallFlags.NONE, 3000, None)
        self.assertEqual(result.unpack(), (1,))
        loop = GLib.MainLoop()
        thread = threading.Thread(target=loop.run)
        thread.start()
        self.addCleanup(thread.join, 3)
        self.addCleanup(loop.quit)

        def call(method, args=(), files=None):
            inputs, outputs = endpoint.METHODS[method]
            reply, _ = client.call_with_unix_fd_list_sync(
                endpoint.NAME, endpoint.OBJECT, endpoint.NAME, method,
                GLib.Variant("(" + "".join(inputs) + ")", args),
                GLib.VariantType.new("(" + "".join(outputs) + ")"), Gio.DBusCallFlags.NO_AUTO_START,
                5000, files, None)
            return reply.unpack()

        def reserve():
            assets = self.base / "50"
            with ExitStack() as stack:
                files = Gio.UnixFDList.new()
                for name in ("release.json", "release.sig", "wd-50-0123456789ab.tar.xz"):
                    files.append(stack.enter_context((assets / name).open("rb")).fileno())
                return call("Reserve", ("install", [fixtures.NAME], [0, 1, 2]), files)

        def status():
            return json.loads(bytes(call("Inventory")[0]))["components"][fixtures.NAME]["status"]

        self.assertEqual(status(), "absent")
        challenge.check.return_value = c.DENIED
        self.assertEqual(call("Apply", reserve())[2], c.DENIED)
        self.assertEqual(status(), "absent")
        challenge.check.return_value = c.ACCEPTED
        self.assertEqual(call("Apply", reserve())[2], c.COMPLETE)
        self.assertEqual(status(), "enabled")
        with self.assertRaises(RuntimeError):
            self.run_action("revoke")
        adapter.targets["system/armada-update/service"][0].unlink()
        self.assertEqual(status(), "missing")
        for action in ("repair", "disable"):
            slot = call("Reserve", (action, [fixtures.NAME], []))
            self.assertEqual(call("Apply", slot)[2], c.COMPLETE)
        self.assertEqual(status(), "absent")
        bus.close_sync(None)
        self.run_action("revoke")
        self.assertFalse(self.host.active)
        self.assertEqual(len(API["decode"](self.item.snapshot()["retired"])["receipts"]), 4)


if __name__ == "__main__":
    unittest.main()
