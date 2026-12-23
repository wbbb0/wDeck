#!/usr/bin/python3
"""Lease a known Pocket DS composite controller for one session, with rollback."""
import os
import sys
import stat
import time
import json
from pathlib import Path

BUS = "org.shadowblip.InputPlumber"
COMPOSITE = "org.shadowblip.Input.CompositeDevice"
TARGET = "org.shadowblip.Input.Target"
PROP = "org.freedesktop.DBus.Properties"
PATH = "/org/shadowblip/InputPlumber/CompositeDevice0"
DEFAULT = "/usr/share/inputplumber/profiles/default.yaml"
ORIGINAL = ("deck-uhid", "keyboard", "mouse")
LEASE = ("keyboard", "mouse", "xb360")
PROFILE = "wDeck Pocket DS"
YAML = """version: 1
kind: DeviceProfile
name: wDeck Pocket DS
target_devices: [xb360, keyboard, mouse]
mapping:
"""
for index, button in enumerate(["Guide", "QuickAccess", "LeftPaddle1", "RightPaddle1"]):
    YAML += f"""  - name: {button}
    source_event:
      gamepad:
        button: {button}
    target_events:
      - keyboard: KeyF{13+index}
"""

class Adapter:
    def __init__(self):
        import dbus
        self.dbus = dbus
        self.bus = dbus.SystemBus()
        self.owner = self.bus.get_name_owner(BUS)
        self.obj = self.bus.get_object(self.owner, PATH, introspect=False)
        self.api = dbus.Interface(self.obj, COMPOSITE)
        self.props = dbus.Interface(self.obj, PROP)
    def read(self, key):
        return self.props.Get(COMPOSITE, key, timeout=2)
    def targets(self):
        result = []
        for path in self.read("TargetDevices"):
            obj = self.bus.get_object(self.owner, str(path), introspect=False)
            prop = self.dbus.Interface(obj, PROP)
            result.append(str(prop.Get(TARGET, "DeviceType", timeout=2)))
        return tuple(sorted(result))
    def load(self):
        self.api.LoadProfileFromYaml(self.dbus.String(YAML), timeout=4)
    def revert(self):
        self.api.LoadProfilePath(self.dbus.String(DEFAULT), timeout=4)
    def set_targets(self, kinds):
        self.api.SetTargetDevices(self.dbus.Array(kinds, signature="s"), timeout=4)

def trusted(device):
    if str(device.read("Name")) != "AYANEO Pocket DS" or int(device.read("InterceptMode")) != 0:
        raise RuntimeError("unexpected device or intercept mode")

def known(device):
    return str(device.read("ProfileName")) == "Default" and str(device.read("ProfilePath")) == DEFAULT

def settle(device, profile, targets):
    until = time.monotonic()+4
    while time.monotonic()<until:
        try:
            if str(device.read("ProfileName"))==profile and device.targets()==targets:
                return
        except Exception:
            pass
        time.sleep(.08)
    raise RuntimeError("controller configuration did not settle")

def prepare(device, journal):
    trusted(device)
    if journal.exists():restore(device,journal)
    if not known(device) or device.targets()!=ORIGINAL:
        raise RuntimeError("original controller settings changed")
    with journal.open("x", encoding="utf-8") as stream:
        json.dump({"owner":str(device.owner), "profile":DEFAULT, "v":1},stream)
        stream.flush()
        os.fsync(stream.fileno())
    device.load()
    time.sleep(.25)
    if device.targets()!=LEASE:device.set_targets(LEASE)
    settle(device, PROFILE, LEASE)
    print("wDeck controller prepared", flush=True)

def restore(device,journal):
    if not journal.exists():return
    meta=journal.lstat()
    if not stat.S_ISREG(meta.st_mode) or meta.st_uid!=os.getuid() or meta.st_size>512:
        raise RuntimeError("bad controller lease")
    lease=json.loads(journal.read_text())
    trusted(device)
    if lease!={"owner":str(device.owner),"profile":DEFAULT,"v":1}:
        if known(device) and device.targets()==ORIGINAL:
            journal.unlink()
            return
        raise RuntimeError("controller owner changed")
    if str(device.read("ProfileName"))==PROFILE:
        device.revert()
        time.sleep(.25)
        device.set_targets(ORIGINAL)
    elif not known(device) or device.targets() not in (ORIGINAL, LEASE):
        raise RuntimeError("another application changed the controller")
    elif device.targets()==LEASE:
        device.set_targets(ORIGINAL)
    settle(device,"Default",ORIGINAL)
    journal.unlink()
    print("wDeck controller restored",flush=True)

def main():
    mode=sys.argv[1]
    device=Adapter()
    if mode=="check":
        trusted(device)
        if not known(device) or device.targets()!=ORIGINAL:
            raise RuntimeError("stock target or profile mismatch")
        print("Pocket DS stock controller verified")
        return
    root=Path(os.environ["XDG_RUNTIME_DIR"])/"wdeck"
    if not root.is_absolute() or root.is_symlink() or root.stat().st_uid!=os.getuid() or root.stat().st_mode&0o077:
        raise RuntimeError("missing private session directory")
    journal=root/"controller.json"
    if mode=="prepare" and os.environ.get("WDECK_MANAGED")=="1":
        prepare(device,journal)
    elif mode=="restore":
        restore(device,journal)
    else:
        raise RuntimeError("invalid operation")

if __name__=="__main__":
    os.umask(0o077)
    try:
        main()
    except Exception as exc:
        print("Controller setup:",str(exc) if type(exc) is RuntimeError else type(exc).__name__,file=sys.stderr)
        sys.exit(1)
