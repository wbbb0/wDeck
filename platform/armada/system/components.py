"""One protected record, one in-flight component group, one rollback per group."""
from contextlib import contextmanager
import ctypes
from dataclasses import dataclass
import fcntl
import os
import secrets
import stat
import threading
import time

from material import GROUPS, check, private_directory, read_file

UNKNOWN, VERIFYING, ACCEPTED, COMPLETE, DENIED, CANCELLED, FAILED, DESKTOP = range(8)
MAX_STATE = 10 * 1024 * 1024
ACTIONS = ("install", "update", "repair", "disable", "restore")


@dataclass(frozen=True)
class Peer:
    sender: str
    uid: int
    pid: int
    birth: int
    login: str


@dataclass(frozen=True)
class Reservation:
    owner: Peer
    operation: str
    target: str
    transaction: dict
    deadline: float


def initial(material, board):
    """For the independently reviewed first installation only. Never reset on load errors."""
    return dict(version=1, board=board, trust=material.identity, high=0, seen=None, groups={},
                previous={}, pending=None, receipts=[])


def publish_missing(temp, path):
    # A file may appear between the last inspection and publication.
    rename = ctypes.CDLL(None, use_errno=True).renameat2
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    if rename(-100, os.fsencode(temp), -100, os.fsencode(path), 1) != 0:  # AT_FDCWD, RENAME_NOREPLACE
        raise OSError(ctypes.get_errno(), "cannot publish missing component")


def file_identity(info):
    return [info.st_dev, info.st_ino]


@contextmanager
def exclusive(root):
    private_directory(root)
    check(stat.S_IMODE(root.lstat().st_mode) == 0o700)
    with open(root / "lock", "a", opener=lambda path, flags: os.open(
            path, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)) as lock:
        info = os.fstat(lock.fileno())
        check(stat.S_ISREG(info.st_mode) and info.st_uid == 0 and info.st_nlink == 1)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


class Components:
    def __init__(self, material, detect, authority):
        self.material = material
        self.api = material.api
        self.detect = detect
        self.authority = authority
        self.file = material.root / "state.json"
        self.lock = threading.RLock()
        self.work = threading.Lock()
        self.activation = threading.Lock()
        self.reservation = self.request = None
        self.material.clear()
        state = self._load()
        if state["receipts"] and state["receipts"][-1]["state"] == VERIFYING:
            self._finish(state, CANCELLED)

    def _load(self):
        raw = read_file(self.file, 0o600, MAX_STATE)
        check(raw is not None, "missing installation record")
        state = self.api["decode"](raw)
        check(state.keys() == initial(self.material, None).keys() and state["version"] == 1
              and state["trust"] == self.material.identity and state["board"] == self.detect()
              and type(state["high"]) is int and 0 <= state["high"] <= self.api["MAX_SERIAL"]
              and ((state["high"] == 0 and state["seen"] is None)
                   or state["high"] > 0 and self.api["HEX"].fullmatch(state["seen"]))
              and state["groups"].keys() <= set(GROUPS) and state["previous"].keys() <= set(GROUPS)
              and len(state["receipts"]) <= 32, "unverified state")
        last = state["receipts"][-1] if state["receipts"] else None
        pending = state["pending"]
        check((pending is not None) == bool(last and last["state"] == ACCEPTED))
        if pending:
            check(pending["operation"] == last["operation"] and self._target(pending) == last["target"])
        return state

    def _target(self, tx):
        return self.api["digest"](self.api["encode"](tx))

    def _save(self, state):
        check(len(self.api["encode"](state)) <= MAX_STATE)
        self.api["save"](self.file, state)

    def _finish(self, state, code):
        state["pending"] = None
        state["receipts"][-1]["state"] = code
        state["receipts"][-1].pop("service", None)
        state["receipts"][-1].pop("repairs", None)
        self._save(state)

    def _files(self, name):
        result = {}
        for key, (path, mode) in self.material.adapters[name].targets.items():
            private_directory(path.parent)
            data = read_file(path, mode)
            if data is not None:
                result[key] = data
        return result

    def _inspect(self, state, name):
        current = state["groups"].get(name)
        actual = self._files(name)
        if current is None and actual and name not in state["groups"]:
            current = self.material.image(name, actual)
            check(current["digest"] == self.material.trust["legacy"].get(name), "unmanaged")
        expected = self.material.verified(name, current)
        check(actual.items() <= expected.items(), "conflict")
        return current, actual, expected != actual

    def inventory(self):
        with self.lock:
            state = self._load()
            groups = {}
            pending = state["pending"]
            for name in GROUPS:
                digest = None
                if pending and pending["component"] == name:
                    status = "recovering"
                elif name not in self.material.adapters:
                    status = "unavailable"
                else:
                    try:
                        current, _, missing = self._inspect(state, name)
                        status = "missing" if missing else "enabled" if current else "absent"
                        if status == "enabled":
                            digest = current["digest"]
                    except Exception:
                        status = "conflict"
                groups[name] = dict(status=status, version=digest, digest=digest,
                                    protocol=1 if digest else None, rollback=name in state["previous"])
            if pending:
                pending = dict(operation=pending["operation"], target=self._target(pending),
                               component=pending["component"])
            return dict(version=1, components=groups, pending=pending)

    def reserve(self, owner, action, groups, fds):
        check(action in ACTIONS and len(groups) == 1 and groups[0] in self.material.adapters)
        name = groups[0]
        check(self.work.acquire(False), "busy")
        try:
            with self.lock:
                state = self._load()
                check(not self.reservation and not state["pending"]
                      and (not state["receipts"] or state["receipts"][-1]["state"] != VERIFYING), "busy")
                current, actual, missing = self._inspect(state, name)
            check(action == "restore" or (action == "install") == (current is None), "changed")
            check(missing == (action == "repair"), "incomplete")
            doc = stamp = None
            if action == "repair" and not fds:
                # _inspect verified the protected current image and every
                # remaining member. Neither a legacy match nor a rollback is
                # a source for repair. Keep the release high-water mark.
                check(name == "armada-update" and name in state["groups"], "no protected copy")
                image = current
            elif action in ("install", "update", "repair"):
                image, doc, stamp = self.material.receive(name, fds, state)
                check(action != "repair" or image == current, "wrong repair")
                check(action != "update" or image != current, "unchanged")
            else:
                check(not fds)
                check(action != "restore" or name in state["previous"], "no rollback")
                image = state["previous"][name] if action == "restore" else None
                self.material.verified(name, image)
            check(self.authority.peer(owner.sender) == owner, "changed")
            operation = secrets.token_hex(16)
            tx = dict(operation=operation, action=action, component=name, uid=owner.uid,
                      owner=[owner.sender, owner.pid, owner.birth, owner.login],
                      before=current, existing=sorted(actual), after=image, board=state["board"],
                      trust=state["trust"], manifest=doc, stamp=stamp, expires=int(time.time()) + 300)
            target = self._target(tx)
            with self.lock:
                if doc:
                    self.api["validity"](doc)
                    state.update(high=doc["serial"], seen=stamp)
                state["receipts"] = state["receipts"][-31:] + [
                    dict(operation=operation, target=target, uid=owner.uid, state=VERIFYING)]
                self._save(state)
                self.reservation = Reservation(owner, operation, target, tx, time.monotonic() + 300)
            return operation, target
        finally:
            self.work.release()

    def status(self, peer, operation, target):
        with self.lock:
            for item in reversed(self._load()["receipts"]):
                if (item["operation"], item["target"], item["uid"]) == (operation, target, peer.uid):
                    return item["state"]
            return UNKNOWN

    def cancel(self, peer, operation, target):
        with self.lock:
            code = self.status(peer, operation, target)
            if code != VERIFYING:
                return code
            slot = self.reservation
            check(slot and peer.login == slot.owner.login)
            self._retire(slot, CANCELLED)
            return CANCELLED

    def _retire(self, slot, code):
        if slot is self.reservation:
            # Even if the cancellation receipt cannot be persisted, a late
            # positive result may no longer cross the commit boundary.
            self.reservation = None
            if self.request and code == CANCELLED:
                self.request.cancel()
            state = self._load()
            last = state["receipts"][-1]
            if last["operation"] == slot.operation and last["state"] == VERIFYING:
                self._finish(state, code)

    def expire(self, lost=None):
        with self.lock:
            slot = self.reservation
            if slot and (time.monotonic() >= slot.deadline or lost == slot.owner.sender
                         or self.request and lost == self.request.sender):
                self._retire(slot, CANCELLED)

    def apply(self, peer, operation, target):
        with self.lock:
            code = self.status(peer, operation, target)
            if code != VERIFYING or self.request:
                return code
            slot = self.reservation
            check(slot and slot.owner.login == peer.login)
            if time.monotonic() >= slot.deadline or time.time() >= slot.transaction["expires"]:
                self._retire(slot, CANCELLED)
                return CANCELLED
            check(self.work.acquire(False), "busy")
        try:
            adapter = self.material.adapters[slot.transaction["component"]]
            if slot.transaction["component"] == "power" and not adapter.can_apply():
                with self.lock:
                    self._retire(slot, DESKTOP)
                    return self.status(peer, operation, target)
            with self.lock:
                if self.reservation is not slot:
                    return self.status(peer, operation, target)
                self.request = self.authority.challenge(peer.sender, operation, target)
            verdict = self.request.check()
            if type(verdict) is not int or verdict != ACCEPTED:
                with self.lock:
                    self._retire(slot, verdict if type(verdict) is int and verdict in
                                 (DENIED, CANCELLED, DESKTOP) else FAILED)
            else:
                self._commit(slot, peer)
        except Exception:
            with self.lock:
                state = self._load()
                if not state["pending"] and self.status(peer, operation, target) == VERIFYING:
                    self._retire(slot, FAILED)
        finally:
            with self.lock:
                self.request = None
                self.work.release()
        return self.status(peer, operation, target)

    def _commit(self, slot, peer):
        tx = slot.transaction
        name = tx["component"]
        adapter = self.material.adapters[name]
        with self.activation, adapter.guard():
            state = self._load()
            current, actual, _ = self._inspect(state, name)
            check(current == tx["before"] and sorted(actual) == tx["existing"], "changed")
            after = self.material.verified(name, tx["after"])
            service = adapter.snapshot()
            check(len(self.api["encode"](service)) <= 4096)
            check(self.authority.peer(slot.owner.sender) == slot.owner
                  and self.authority.peer(peer.sender) == peer, "identity changed")
            with self.lock:
                check(self.reservation is slot and self._target(tx) == slot.target
                      and time.monotonic() < slot.deadline and time.time() < tx["expires"])
                if tx["manifest"]:
                    self.api["validity"](tx["manifest"])
                state["receipts"][-1]["state"] = ACCEPTED
                state["pending"] = tx
                state["receipts"][-1]["service"] = service
                if tx["action"] == "repair":
                    state["receipts"][-1]["repairs"] = {}
                try:
                    self._save(state)
                finally:
                    # A directory sync may fail after the atomic rename.
                    # Never let a timeout retire an already durable intent.
                    if self._load()["pending"]:
                        self.reservation = None
            try:
                self._publish(name, actual, after, state)
                adapter.activate(service, bool(after))
                check(self._files(name) == after, "changed")
            except Exception:
                self._rollback(state)
                return
            with self.lock:
                if tx["action"] != "repair":
                    state["previous"][name] = current
                state["groups"][name] = tx["after"]
                self._finish(state, COMPLETE)

    def _publish(self, name, before, after, state=None):
        adapter = self.material.adapters[name]
        repairs = state["receipts"][-1].get("repairs") if state is not None else None
        # An interrupted reload can outlive the client. Recheck before both
        # forward publication and compensating writes under the same guard.
        adapter.before_publish()
        order = list(adapter.targets)
        # The new fan launcher verifies every dependency. Install it first
        # on upgrade and keep it until last when returning to a legacy set.
        if not after or (name == "power" and not adapter.managed(after)):
            order.reverse()
        for key in order:
            path, mode = adapter.targets[key]
            data = after.get(key)
            private_directory(path.parent)
            check(read_file(path, mode) == before.get(key), "changed")
            if data == before.get(key):
                continue
            if data is None:
                if repairs is not None:
                    check(repairs.get(key) == file_identity(path.lstat()), "unverified repair owner")
                path.unlink()
            else:
                temp = path.with_name(".wdeck-" + secrets.token_hex(12))
                with temp.open("xb") as output:
                    try:
                        output.write(data)
                        output.flush()
                        os.fchmod(output.fileno(), mode)
                        os.fsync(output.fileno())
                        check(read_file(path, mode) == before.get(key), "changed")
                        if key in before:
                            temp.replace(path)
                        else:
                            if repairs is not None:
                                # The same bytes could be restored independently.
                                # Bind compensation to our inode before publishing.
                                repairs[key] = file_identity(os.fstat(output.fileno()))
                                self._save(state)
                            publish_missing(temp, path)
                    finally:
                        temp.unlink(missing_ok=True)
            self.material.install["sync_dir"](path.parent)
        check(self._files(name) == after, "unconfirmed")

    def _rollback(self, state):
        tx = state["pending"]
        name = tx["component"]
        before = self.material.verified(name, tx["before"])
        after = self.material.verified(name, tx["after"])
        old = {key: before[key] for key in tx["existing"]}
        actual = self._files(name)
        for key in self.material.adapters[name].targets:
            check(actual.get(key) in (old.get(key), after.get(key)), "unverified recovery")
        self._publish(name, actual, old, state)
        self.material.adapters[name].restore(state["receipts"][-1]["service"])
        check(self._files(name) == old)
        with self.lock:
            self._finish(state, FAILED)

    def recover(self):
        with self.work, self.activation:
            state = self._load()
            if state["pending"]:
                adapter = self.material.adapters[state["pending"]["component"]]
                with adapter.guard():
                    self._rollback(state)

    def lease(self, peer, action, owner, start):
        check(action in ("acquire", "release"))
        # Waiting for a challenge must not prevent an existing lease from ending.
        if not self.activation.acquire(False):
            return 0
        try:
            state = self._load()
            if state["pending"]:
                return 0
            if "power" not in self.material.adapters:
                return 2
            current, _, missing = self._inspect(state, "power")
            if missing:
                return 0
            if not current or not self.material.adapters["power"].managed(self.material.verified("power", current)):
                return 2
            check(self.authority.peer(peer.sender, release=action == "release") == peer)
            return self.material.adapters["power"].request(action, peer.uid, peer.pid, owner, start)
        finally:
            self.activation.release()
