"""Read-side System1 retirement checks in a disposable filesystem."""
from contextlib import contextmanager
import os
from pathlib import Path
import pwd
import runpy
import stat
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

API = runpy.run_path(str(Path(__file__).resolve().parents[2] / "tools/wdeck-update.py"))
SCOPE = API["Journal"].component_gate.__globals__
PROOF = Path("/var/lib/wdeck-system-retired")
ADMIN = Path("/var/lib/wdeck-admin")
DT = Path("/sys/firmware/devicetree/base/compatible")
TX = Path("/var/lib/wdeck-admin-transaction")
TRACES = (
    TX, Path("/var/lib/wdeck-system"), Path("/etc/wdeck-system"),
    Path("/var/usrlocal/libexec/wdeck-system"),
    Path("/etc/systemd/system/wdeck-system.service"),
    Path("/etc/dbus-1/system.d/org.wdeck.System1.conf"),
    Path("/var/usrlocal/share/dbus-1/system-services/org.wdeck.System1.service"),
    Path("/var/usrlocal/libexec/wdeck-power-session"),
    Path("/var/usrlocal/libexec/wdeck-armada-power/fan-service"),
    Path("/etc/systemd/system/armada-powerd.service.d/50-wdeck-fan.conf"),
    Path("/var/usrlocal/libexec/wdeck-update"),
    Path("/etc/systemd/system/wdeck-armada-update.service"),
)


class Retirement(unittest.TestCase):
    def setUp(self):
        self.temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.host = self.temp / "host"
        self.uid = os.getuid() or 1000
        self.user = self.uid
        self.board = "ayaneo,pocketds"
        self.deny = set()
        self.foreign = set()
        self.after_open = lambda: None
        for path in (*TRACES, ADMIN, DT):
            self.local(path).parent.mkdir(parents=True, mode=0o755, exist_ok=True)
        self.local(ADMIN).mkdir(mode=0o700)
        self.local(DT).write_bytes(self.board.encode() + b"\0vendor,other\0")
        self.marker = self.local(PROOF)
        self.expected = f"wdeck-system-retired-v1 {self.uid} {self.board}\n".encode()
        self.marker.write_bytes(self.expected)
        self.marker.chmod(0o644)
        self.journal = API["Journal"](self.temp)
        self.journal.data = dict(current=None, active=None, previous=None)
        self.record = self.temp / "update-components.json"
        API["save"](self.record, dict(version=1, managed=["power", "armada-update"]))
        self.history = self.record.read_bytes()
        self.layout = dict(protocol=dict(min=1, max=1), components=[dict(optional=True)])
        self.enterContext(patch.dict(SCOPE, TARGET="armada-aarch64", validated=lambda *_: None))
        self.enterContext(patch.dict(API["INSTALL"], release_layout=lambda _: self.layout))

    def local(self, path):
        return self.host / path.relative_to("/")

    @contextmanager
    def isolate(self):
        # All lookups and opens go to the fixture. Only ownership and login
        # are simulated. Symlinks, modes, link counts and replacements are real.
        original_lstat, original_open, original_fstat = Path.lstat, os.open, os.fstat
        descriptors = {}

        def owned(info, path):
            owner = self.uid if path == self.record or path in self.foreign else 0
            fields = {key: getattr(info, key) for key in ("st_mode", "st_nlink", "st_size", "st_ino",
                                                         "st_dev", "st_mtime_ns", "st_ctime_ns")}
            return SimpleNamespace(st_uid=owner, st_gid=0, **fields)

        def lstat(path):
            if path.is_relative_to(self.temp):
                return original_lstat(path)
            if path in self.deny:
                raise PermissionError()
            return owned(original_lstat(self.local(path)), path)

        def opened(path, flags):
            path = Path(path)
            self.assertIn(path, (PROOF, DT, self.record))
            self.assertEqual(flags & os.O_ACCMODE, os.O_RDONLY)
            fd = original_open(path if path == self.record else self.local(path), flags)
            descriptors[fd] = path
            if path == PROOF:
                self.after_open()
            return fd

        def fstat(fd):
            info = original_fstat(fd)
            return owned(info, descriptors[fd]) if fd in descriptors else info

        with patch.object(Path, "lstat", lstat), patch.object(os, "open", opened), \
                patch.object(os, "fstat", fstat), patch.object(pwd, "getpwnam",
                side_effect=lambda name: SimpleNamespace(pw_uid=self.user)), \
                patch.object(os, "getuid", return_value=self.uid), patch.object(os, "geteuid", return_value=self.uid):
            yield

    def gate(self, inventory=None):
        with self.isolate():
            return self.journal.component_gate({"tag": "fixture"}, recovery=True, inventory=inventory)

    def test_only_retired_and_compatible_history_can_fall_back(self):
        self.assertIsNone(self.gate())
        self.layout["protocol"]["min"] = 2
        self.assertEqual(self.gate(), "system-required")
        self.layout["protocol"]["min"] = 1
        self.layout["components"][0]["optional"] = False
        self.assertEqual(self.gate(), "system-required")
        self.assertEqual(self.record.read_bytes(), self.history)
        self.assertEqual(self.marker.read_bytes(), self.expected)

    def test_no_receipt_does_not_forget_management(self):
        self.marker.unlink()
        self.assertEqual(self.gate(), "system-unavailable")
        self.assertEqual(self.record.read_bytes(), self.history)
        self.record.unlink()
        self.assertIsNone(self.gate())
        self.local(TX).mkdir()
        self.assertEqual(self.gate(), "system-unavailable")

    def test_missing_protected_directory_or_denied_marker_fails_closed(self):
        for path in (ADMIN, PROOF, DT.parent):
            self.deny.add(path)
            self.assertEqual(self.gate(), "system-unavailable")
            self.deny.clear()
        self.local(ADMIN).rmdir()
        self.assertEqual(self.gate(), "system-unavailable")

    def test_all_traces_and_lstat_errors_are_unknown(self):
        for path in TRACES:
            with self.subTest(path=path):
                actual = self.local(path)
                actual.symlink_to("unresolved")
                self.assertEqual(self.gate(), "system-unavailable")
                actual.unlink()
                self.deny.add(path)
                self.assertEqual(self.gate(), "system-unavailable")
                self.deny.clear()
        self.assertIsNone(self.gate())

    def test_root_ownership_modes_and_links(self):
        for path in (PROOF, ADMIN, Path("/var/lib"), Path("/var/usrlocal/libexec")):
            with self.subTest(path=path):
                self.foreign.add(path)
                self.assertEqual(self.gate(), "system-unavailable")
                self.foreign.clear()
                local = self.local(path)
                mode = stat.S_IMODE(local.stat().st_mode)
                local.chmod(0o666 if path == PROOF else 0o777)
                self.assertEqual(self.gate(), "system-unavailable")
                local.chmod(mode)
        self.local(ADMIN).chmod(0o755)
        self.assertEqual(self.gate(), "system-unavailable")
        self.local(ADMIN).chmod(0o700)
        link = self.temp / "link"
        link.hardlink_to(self.marker)
        self.assertEqual(self.gate(), "system-unavailable")
        self.marker.unlink()
        self.marker.symlink_to(link)
        self.assertEqual(self.gate(), "system-unavailable")

    def test_user_machine_and_exact_record(self):
        for content in (self.expected + b"\n", self.expected[:-1], self.expected.replace(b"v1", b"v2"),
                        self.expected.replace(b"ayaneo,pocketds", b"ayn,odin3"), b"\0" * 4096):
            self.marker.write_bytes(content)
            self.assertEqual(self.gate(), "system-unavailable")
        self.marker.write_bytes(self.expected)
        self.user += 1
        self.assertEqual(self.gate(), "system-unavailable")
        self.user = self.uid
        with patch.dict(SCOPE, TARGET="gamescope-x86_64"):
            self.assertEqual(self.gate(), "system-unavailable")
        self.local(DT).write_bytes(b"ayn,odin3\0ayaneo,pocketds\0")
        self.assertEqual(self.gate(), "system-unavailable")
        self.marker.write_bytes(self.expected.replace(b"ayaneo,pocketds", b"ayn,odin3"))
        self.assertIsNone(self.gate())
        self.local(DT).unlink()
        self.assertEqual(self.gate(), "system-unavailable")

    def test_concurrent_replacement_session_and_transaction(self):
        other = self.temp / "replacement"
        other.write_bytes(self.expected)
        other.chmod(0o644)
        self.after_open = lambda: other.replace(self.marker)
        self.assertEqual(self.gate(), "system-unavailable")
        self.after_open = lambda: setattr(self, "user", self.uid + 1)
        self.assertEqual(self.gate(), "system-unavailable")
        self.user = self.uid
        self.after_open = lambda: self.local(TX).mkdir()
        self.assertEqual(self.gate(), "system-unavailable")

    def test_receipt_never_overrides_a_live_reply(self):
        reply = dict(components={name: dict(status="unavailable") for name in ("armada-update", "power")},
                     pending=None)
        self.assertEqual(self.gate(reply), "system-unavailable")
        reply["components"]["power"]["status"] = "missing"
        self.assertEqual(self.gate(reply), "system-recovery")
        reply["components"]["power"].update(status="enabled", digest="a" * 64, protocol=2)
        self.assertEqual(self.gate(reply), "system-incompatible")


if __name__ == "__main__":
    unittest.main()
