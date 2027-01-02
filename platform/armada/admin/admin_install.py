"""System1 administrator installation, independent of frontend and component updates."""
from contextlib import nullcontext
import os
from pathlib import Path
import pwd
import runpy
import secrets
import stat
import subprocess
import tempfile
import time

import armada_adapter
import components as c
from material import Material, check, pack, private_directory, read_file, unpack
import power_adapter

NAME = "org.wdeck.System1"
ACTION = "org.wdeck.system.apply"
SERVICE = b"""[D-BUS Service]
Name=org.wdeck.System1
Exec=/usr/bin/python3 -IBS /var/usrlocal/libexec/wdeck-system/system-service
User=root
SystemdService=wdeck-system.service
"""
UNIT = b"""[Unit]
Description=wDeck system component management

[Service]
Type=dbus
BusName=org.wdeck.System1
User=root
Group=root
UMask=0077
ExecStart=/usr/bin/python3 -IBS /var/usrlocal/libexec/wdeck-system/system-service
"""
BUS = b"""<busconfig>
  <policy context="default">
    <deny own="org.wdeck.System1"/>
    <deny send_destination="org.wdeck.System1"/>
  </policy>
  <policy user="root"><allow own="org.wdeck.System1"/></policy>
  <policy user="armada">
    <allow send_destination="org.wdeck.System1" send_interface="org.wdeck.System1"
           send_path="/org/wdeck/System1" send_type="method_call"/>
  </policy>
</busconfig>
"""
MAX_INTENT = 4 * c.MAX_STATE
KIT_FILES = {"wdeck-admin", "admin.json"}
SPECIAL = {"action", "release.json", "release.sig", "admin_install.py", "trust.json"}


def protected(path, mode):
    private_directory(path)
    info = path.lstat()
    check(info.st_gid == os.getegid() and stat.S_IMODE(info.st_mode) == mode)


def ensure(path, mode, sync):
    if not os.path.lexists(path):
        private_directory(path.parent)
        path.mkdir(mode=mode)
        path.chmod(mode)
        sync(path.parent)
    private_directory(path)


def newer(descriptor, high, stamp):
    check(descriptor["serial"] > high or
          descriptor["serial"] == high and descriptor["manifest"] == stamp, "older release")


class Host:
    """Real host checks run only from authenticated media in an isolated interpreter."""

    def __init__(self, uid):
        self.uid = uid

    def desktop(self):
        from gi.repository import Gio
        import endpoint
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)
        power_adapter._desktop(power_adapter._lease())
        check(pwd.getpwnam("armada").pw_uid == self.uid)
        return endpoint.Authority(bus)._login(self.uid, os.getpid())

    def available(self, *, reload=False):
        from gi.repository import Gio, GLib
        from endpoint import DBUS, ROUTE
        bus = Gio.bus_get_sync(Gio.BusType.SYSTEM)

        def call(route, method, args, signature):
            return bus.call_sync(*route, method, args, GLib.VariantType.new(signature),
                                 Gio.DBusCallFlags.NO_AUTO_START, 5000, None).unpack()

        route = DBUS, "/org/freedesktop/DBus", DBUS
        if reload:
            subprocess.run(["/usr/bin/systemctl", "daemon-reload"], check=True,
                           capture_output=True, timeout=15)
            call(route, "ReloadConfig", None, "()")
        check(not call(route, "NameHasOwner", GLib.Variant("(s)", (NAME,)), "(b)")[0], "busy")
        visible = NAME in call(route, "ListActivatableNames", None, "(as)")[0]
        actions, = call(ROUTE, "EnumerateActions", GLib.Variant("(s)", ("C",)),
                        "(a(ssssssuuua{ss}))")
        found = [row for row in actions if row[0] == ACTION]
        if found:
            # PolkitImplicitAuthorization NO, NO, ADMINISTRATOR_AUTHENTICATION_REQUIRED.
            check(len(found) == 1 and found[0][6:9] == (0, 0, 2)
                  and found[0][2].endswith("[$(wdeck.operation)/$(wdeck.target)]"))
        return visible, bool(found)

    def verify(self, active, external):
        expected = active, active or external
        deadline = time.monotonic() + 4
        observed = self.available(reload=True)
        while observed != expected and time.monotonic() < deadline:
            time.sleep(.1)
            observed = self.available()
        check(observed == expected, "activation not confirmed")
        details = subprocess.check_output(
            ["/usr/bin/systemctl", "show", "--all", "wdeck-system.service", "-pLoadState",
             "-pFragmentPath", "-pDropInPaths", "-pMainPID", "-pActiveState", "-pJob"],
            text=True, timeout=5)
        props = dict(line.split("=", 1) for line in details.splitlines())
        check(props["LoadState"] == ("loaded" if active else "not-found")
              and props["FragmentPath"] == ("/etc/systemd/system/wdeck-system.service" if active else "")
              and armada_adapter._trusted()[1]["trusted_dropins"](props["DropInPaths"])
              and props["MainPID"] == "0" and props["Job"] in ("", "0")
              and props["ActiveState"] in ("inactive", "failed"), "unit mismatch")


class Installer:
    def __init__(self, files, work, script, uid, board):
        self.api = runpy.run_path(str(work / "wdeck-update.py"))
        self.sync = self.api["INSTALL"]["sync_dir"]
        self.decode, self.encode, self.digest = (self.api[name] for name in ("decode", "encode", "digest"))
        self.work, self.script, self.uid, self.board = work, script, uid, board
        self.host = Host(uid)
        self.trust = self.decode(files["trust.json"])
        doc = self.decode(files["release.json"])
        self.descriptor = dict(version=1, serial=doc["serial"], manifest=self.digest(files["release.json"]),
                               key=self.digest(bytes.fromhex(self.trust["key"])), tool=self.digest(script))
        self.adapters = {"armada-update": armada_adapter, "power": power_adapter}
        self.kit = Path("/var/usrlocal/libexec/wdeck-admin")
        self.admin = Path("/var/lib/wdeck-admin")
        self.pending = self.admin.with_name("wdeck-admin-transaction")
        self.code = self.kit.with_name("wdeck-system")
        self.state = self.admin.with_name("wdeck-system")
        self.config = Path("/etc/wdeck-system")
        self.action = Path("/usr/share/polkit-1/actions/org.wdeck.system.policy")
        self.alternates = (Path("/usr/share/dbus-1/system-services/org.wdeck.System1.service"),
                           Path("/usr/share/dbus-1/system.d/org.wdeck.System1.conf"),
                           Path("/usr/lib/systemd/system/wdeck-system.service"),
                           Path("/run/systemd/system/wdeck-system.service"))
        self.data = {k: v for k, v in files.items() if k not in SPECIAL}
        self.paths = {name: (self.code / name, 0o644) for name in self.data}
        self.paths.update({
            "bus": (Path("/etc/dbus-1/system.d/org.wdeck.System1.conf"), 0o644),
            "unit": (Path("/etc/systemd/system/wdeck-system.service"), 0o644),
            "action": (Path("/var/usrlocal/share/polkit-1/actions/org.wdeck.system.policy"), 0o644),
            "service": (Path("/var/usrlocal/share/dbus-1/system-services/org.wdeck.System1.service"), 0o644),
            "trust": (self.config / "trust.json", 0o600),
            "state": (self.state / "state.json", 0o600),
            "retired": (self.admin / "retired.json", 0o600),
            "record": (self.admin / "record.json", 0o600),
            "proof": (self.admin.with_name("wdeck-system-retired"), 0o644),
        })
        self.proof = f"wdeck-system-retired-v1 {uid} {board}\n".encode("ascii")
        self.data.update(bus=BUS, unit=UNIT, action=files["action"], service=SERVICE)
        self.managed = (self.code, self.state, self.config)

    def kit_descriptor(self):
        protected(self.kit, 0o755)
        check({p.name for p in self.kit.iterdir()} == KIT_FILES)
        before = self.decode(read_file(self.kit / "admin.json", 0o644, 1024))
        check(before.keys() == self.descriptor.keys() and before["version"] == 1
              and self.api["valid_number"](before["serial"]) and self.api["HEX"].fullmatch(before["manifest"])
              and before["key"] == self.descriptor["key"]
              and before["tool"] == self.digest(read_file(self.kit / "wdeck-admin", 0o755, 1024 * 1024)))
        return before

    def provision(self):
        ensure(self.kit.parent, 0o755, self.sync)
        exists = os.path.lexists(self.kit)
        if exists:
            old = self.kit_descriptor()
            newer(self.descriptor, old["serial"], old["manifest"])
            if old == self.descriptor:
                return
        private = Path(tempfile.mkdtemp(prefix=".wdeck-admin-", dir=self.kit.parent))
        c.write_member(private / "wdeck-admin", self.script, 0o755)
        c.write_member(private / "admin.json", self.encode(self.descriptor), 0o644)
        private.chmod(0o755)
        self.sync(private)
        if exists:
            check(self.kit_descriptor() == old)
        c.rename_atomic(private, self.kit, exchange=exists)
        self.sync(self.kit.parent)
        check(self.kit_descriptor() == self.descriptor)
        if exists:
            check({p.name for p in private.iterdir()} == KIT_FILES
                  and self.decode(read_file(private / "admin.json", 0o644, 1024)) == old
                  and self.digest(read_file(private / "wdeck-admin", 0o755, 1024 * 1024)) == old["tool"])
            for member in KIT_FILES:
                (private / member).unlink()
            private.rmdir()
            self.sync(self.kit.parent)

    def release(self):
        with tempfile.TemporaryDirectory(dir=self.work) as check_dir:
            doc, stamp = self.api["manifest"](self.trust, Path(check_dir), str(self.work),
                                               expected_target=self.api["TARGETS"]["aarch64"])
            check(doc["kind"] == "wdeck-release-2" and stamp == self.descriptor["manifest"])

    def directories(self):
        # These shared parent directories are left in place even on removal.
        for adapter in self.adapters.values():
            for path, _ in adapter.targets.values():
                ensure(path.parent, 0o755, self.sync)
        for name in ("action", "service", "bus"):
            path = self.paths[name][0]
            if name != "bus":
                ensure(path.parent.parent.parent, 0o755, self.sync)
                ensure(path.parent.parent, 0o755, self.sync)
            ensure(path.parent, 0o755, self.sync)
        for path in self.managed:
            if os.path.lexists(path):
                protected(path, 0o700)
        for alt in self.alternates:
            check(not os.path.lexists(alt), "conflicting system registration")
        self.external = os.path.lexists(self.action)
        if self.external:
            private_directory(self.action.parent)
            check(read_file(self.action, 0o644) == self.data["action"], "foreign policy")

    def snapshot(self):
        result = {}
        for key, (path, mode) in self.paths.items():
            if path.parent in self.managed and not os.path.lexists(path.parent):
                continue
            private_directory(path.parent)
            data = read_file(path, mode, c.MAX_STATE if key in ("state", "retired") else 128 * 1024)
            if data is not None:
                result[key] = data
        return result

    def contents(self, active):
        for path in self.managed:
            if not active:
                check(not os.path.lexists(path), "unexpected administration directory")
                continue
            protected(path, 0o700)
            expected = {file.name for file, _ in self.paths.values() if file.parent == path}
            actual = {p.name for p in path.iterdir()}
            if path == self.state and "lock" in actual:
                self.verify_lock()
                actual.remove("lock")
            check(actual == expected, "unmanaged files")

    def verify_lock(self):
        info = (self.state / "lock").lstat()
        check(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and info.st_gid == os.getegid()
              and info.st_nlink == 1 and stat.S_IMODE(info.st_mode) == 0o600 and info.st_size == 0)

    def plan(self, before, install):
        old = self.decode(before["record"]) if "record" in before else None
        active = bool(old and old["active"])
        self.contents(active)
        trust = self.trust
        if old is None:
            check(install and not before, "unmanaged installation")
        else:
            check(old.keys() == {"version", "active", "uid", "board", "trust", "files", "external",
                                 "high", "seen"} and old["version"] == 1 and old["board"] == self.board
                  and old["uid"] == self.uid and old["external"] is self.external
                  and type(old["active"]) is bool and (active or install), "unverified installation")
            trust = old["trust"]
            check(trust | {"legacy": self.trust["legacy"]} == self.trust, "trust mismatch")
            if active:
                check(before["trust"] == self.encode(trust))
                expected = set(self.data) - ({"action"} if self.external else set())
                check(old["files"].keys() == expected
                      and before.keys() == expected | {"trust", "state", "record"}
                      and {key: self.digest(before[key]) for key in expected} == old["files"],
                      "modified service")
            else:
                # Earlier administration media did not publish a public receipt.
                check(not old["files"] and before.keys() - {"proof"} == {"record", "retired"}
                      and before.get("proof", self.proof) == self.proof)
        material = Material(self.api, trust, self.state, self.adapters)
        backend = c.Components(material, lambda: self.board, None, inspect_only=True)
        if old:
            state = backend.checked_state(before["state" if active else "retired"])
            check(not state["pending"] and (not state["receipts"] or
                  state["receipts"][-1]["state"] not in (c.ACCEPTED, c.VERIFYING)), "reserved")
            newer({"serial": state["high"], "manifest": state["seen"]}, old["high"], old["seen"])
            for name, image in state["previous"].items():
                material.verified(name, image)
        else:
            state = c.initial(material, self.board)
        for name in self.adapters:
            current, _, missing = backend._inspect(state, name)
            check(not missing and (install or not current), "component still installed or incomplete")
            if current and name not in state["groups"]:
                # _inspect verified every member against the independent
                # legacy digest. Keep that exact image for later repairs.
                state["groups"][name] = current
        if install:
            newer(self.descriptor, state["high"], state["seen"])
            state.update(high=self.descriptor["serial"], seen=self.descriptor["manifest"])
        files = dict(self.data) if install else {}
        if self.external:
            files.pop("action", None)
        record = dict(version=1, active=install, uid=self.uid, board=self.board, trust=trust,
                      files={key: self.digest(data) for key, data in files.items()}, external=self.external,
                      high=state["high"], seen=state["seen"])
        files["record"] = self.encode(record)
        if install:
            files.update(state=self.encode(state), trust=self.encode(trust))
        else:
            files.update(retired=self.encode(state), proof=self.proof)
        return files

    def write(self, key, previous, data, operation):
        path, mode = self.paths[key]
        private_directory(path.parent)
        stage = c.staging(path, operation)
        expected = path.lstat() if previous is not None else None
        check(read_file(path, mode, c.MAX_STATE) == previous, "changed member")
        if previous is not None:
            c.displace(path, mode, previous, data, expected, stage, self.sync)
        else:
            stage.mkdir(mode=0o700)
            incoming = stage / "incoming"
            c.write_member(incoming, data, mode)
            c.rename_atomic(incoming, path)
            stage.rmdir()
        self.sync(path.parent)

    def publish(self, current, target, operation):
        active = "state" in target
        if "proof" in current and "proof" not in target:
            self.write("proof", current["proof"], None, operation)
        if active:
            for path in self.managed:
                ensure(path, 0o700, self.sync)
                protected(path, 0o700)
        for key in self.paths if active else reversed(self.paths):
            if key != "proof" and current.get(key) != target.get(key):
                self.write(key, current.get(key), target.get(key), operation)
        if not active:
            if os.path.lexists(self.state / "lock"):
                self.verify_lock()
                (self.state / "lock").unlink()
            for path in self.managed:
                if os.path.lexists(path):
                    path.rmdir()
                    self.sync(path.parent)
        self.contents(active)
        self.host.verify(active, self.external)
        if "proof" in target:
            check(not active and target["proof"] == self.proof)
            self.verify_absent()
            if "proof" not in current:
                self.write("proof", None, self.proof, operation)
        check(self.snapshot() == target, "unconfirmed administration state")

    def verify_absent(self):
        # Run under both component locks, including when undoing a setup.
        # Treat a read error or a newly occupied path as unconfirmed.
        for adapter in self.adapters.values():
            for path, mode in adapter.targets.values():
                private_directory(path.parent)
                check(read_file(path, mode) is None, "component reappeared")

    def journal(self, before, after):
        operation = secrets.token_hex(16)
        data = self.encode(dict(version=1, kit=self.descriptor, board=self.board, uid=self.uid,
                                operation=operation, before=pack(before), after=pack(after), external=self.external))
        check(len(data) <= MAX_INTENT)
        stage = self.admin / ".intent"
        stage.mkdir(mode=0o700)
        try:
            c.write_member(stage / "intent", data, 0o600)
            self.sync(stage)
            c.rename_atomic(stage, self.pending)
        except (Exception, SystemExit):
            (stage / "intent").unlink(missing_ok=True)
            stage.rmdir()
            raise
        self.sync(self.admin)
        self.sync(self.pending.parent)
        return operation

    def finish(self, target):
        # Atomic detach is the commit point. A power loss before that leaves
        # a complete journal and inhibits System1 activation.
        done = self.admin / ".done"
        if "proof" in target:
            self.verify_absent()
        c.rename_atomic(self.pending, done)
        self.sync(self.pending.parent)
        self.sync(self.admin)
        (done / "intent").unlink()
        done.rmdir()

    def recover(self):
        protected(self.pending, 0o700)
        check({p.name for p in self.pending.iterdir()} == {"intent"})
        intent = self.decode(read_file(self.pending / "intent", 0o600, MAX_INTENT))
        check(intent["version"] == 1 and intent["kit"] == self.descriptor and intent["uid"] == self.uid
              and intent["board"] == self.board and intent["external"] is self.external)
        operation = intent["operation"]
        before, after = unpack(intent["before"]), unpack(intent["after"])
        check(before.keys() <= self.paths.keys() and after.keys() <= self.paths.keys())
        for path, _ in self.paths.values():
            check(not os.path.lexists(c.staging(path, operation)), "unresolved displacement")
        actual = self.snapshot()
        check(all(actual.get(k) in (before.get(k), after.get(k)) for k in self.paths), "external change")
        self.adapters["power"].before_publish()
        self.publish(actual, before, operation)
        self.finish(before)

    def execute(self, action, manifest):
        check(not os.path.lexists(self.admin / ".done"), "review completed transaction")
        if action == "provision":
            check(not os.path.lexists(self.pending), "recovery pending")
            self.release()
            self.provision()
            return
        check(action in ("setup", "recover", "revoke") and self.kit_descriptor() == self.descriptor
              and manifest == self.descriptor["manifest"])
        check((action == "recover") == os.path.lexists(self.pending))
        login = self.host.desktop()
        if action == "setup":
            self.release()
        # The outer administrator directory lock already prevents new
        # activation. A previous service may also have created its record lock.
        existing = nullcontext()
        if os.path.lexists(self.state):
            protected(self.state, 0o700)
            if os.path.lexists(self.state / "lock"):
                self.verify_lock()
                existing = c.exclusive(self.state)
        with existing, self.adapters["power"].guard():
            self.directories()
            visible = self.host.available()
            check(login == self.host.desktop() and self.kit_descriptor() == self.descriptor)
            if action == "recover":
                self.recover()
                return
            before = self.snapshot()
            after = self.plan(before, action == "setup")
            if "state" not in before:
                check(visible == (False, self.external), "unmanaged activation")
            check(login == self.host.desktop())
            self.adapters["power"].before_publish()
            operation = self.journal(before, after)
            try:
                self.publish(before, after, operation)
                check(login == self.host.desktop())
                self.adapters["power"].before_publish()
                check(self.snapshot() == after)
            except (Exception, SystemExit):
                self.recover()
                raise
            self.finish(after)
