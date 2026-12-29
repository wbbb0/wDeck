"""Optional fan grant on the power daemon's existing GLib loop."""
import json
import os
from pathlib import Path
import secrets
import select
import socket
import struct
import sys

import fan_policy
from fan_policy import Invalid, check, integer
from fan_hardware import Hardware, now_ms


LIMIT = 4096
FUSE = Path("/run/wdeck-fan-fallback")
RESTART = Path("/var/usrlocal/libexec/wdeck-armada-power/restart-verified")


def restart_verified(lease):
    try:
        info = lease.regular_file(RESTART)
        return (info.st_size < 256 and
                RESTART.read_text().strip() == f"odin3-v1 {os.uname().release} 128")
    except (OSError, ValueError, lease.Refused):
        return False


def unique(pairs):
    result = dict(pairs)
    check(len(result) == len(pairs))
    return result


def decode(data):
    try:
        request = json.loads(data.decode("utf-8"), object_pairs_hook=unique)
        check(type(request) is dict and type(request.get("op")) is str)
        check(integer(request.get("v")) == 1)
        return request
    except (ValueError, RecursionError):
        raise Invalid("invalid") from None


def credentials(sock):
    return struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))


def listener(name, kind):
    sock = socket.socket(socket.AF_UNIX, kind)
    try:
        sock.bind(name)
        sock.setblocking(False)
        sock.listen(2)
        return sock
    except Exception:
        sock.close()
        raise


class Adapter:
    def __init__(self, power, vendor, lease):
        self.power, self.vendor, self.lease = power, vendor, lease
        self.glib = vendor.GLib
        self.marker = lease.STATE / "fan-active"
        self.stop = restart_verified(lease)
        self.handles = {}
        self.timer = self.policy = None
        self.failed = False
        self.io = Hardware(power, vendor)
        self.add("root", listener(f"\0wdeck-armada-fan-v1-{os.getpid()}",
                                  socket.SOCK_SEQPACKET), self.offer)

    def add(self, name, handle, callback):
        cond = self.glib.IOCondition
        fd = handle if type(handle) is int else handle.fileno()

        def dispatch(_fd, condition, *_):
            try:
                callback(handle, condition & (cond.ERR | cond.HUP | cond.NVAL))
            except Exception:
                self.trip()
            return name in self.handles and self.handles[name][0] is handle

        try:
            source = self.glib.unix_fd_add_full(self.glib.PRIORITY_DEFAULT, fd,
                                               cond.IN | cond.HUP | cond.ERR, dispatch, None)
            self.handles[name] = (handle, source)
        except Exception:
            self.close(handle)
            raise

    @staticmethod
    def close(handle):
        if type(handle) is int:
            os.close(handle)
        else:
            handle.close()

    def remove(self, *names):
        for name in names:
            if name in self.handles:
                handle, source = self.handles.pop(name)
                self.glib.source_remove(source)
                self.close(handle)

    def offer(self, sock, ended):
        if ended:
            self.trip()
            return
        try:
            link, _ = sock.accept()
        except (BlockingIOError, ConnectionAbortedError):
            return
        link.setblocking(False)
        if credentials(link)[1] != 0 or "grant" in self.handles:
            link.close()
            return
        self.add("grant", link, self.authorize)

    def authorize(self, link, ended):
        if ended or "listen" in self.handles:
            self.revoke()
            return
        try:
            check(link.recv(8) == b"F1")
            pid, uid, _ = credentials(link)
            record = self.lease.record()
            check(uid == 0 and record and record.get("watch") == pid and "original" in record)
            self.owner = record["owner"]
            with self.lease.owner_event(self.owner) as alive:
                self.add("owner", os.pidfd_open(self.owner[1]), self.grant_lost)
                check(not alive.poll(0))
            cfg = self.power.fan_config
            check(cfg["max_pwm"] == 255 and cfg["pwm_quantum"] == 8)
            check(not self.marker.exists())
            self.io = Hardware(self.power, self.vendor)
            self.add("listen", listener(f"\0wdeck-fan-v1-{self.owner[1]}",
                                        socket.SOCK_STREAM), self.accept)
            link.sendall(b"F1")
        except (Invalid, OSError, ValueError, KeyError, self.lease.Refused):
            self.revoke()

    def grant_lost(self, *_):
        self.revoke()

    def accept(self, sock, ended):
        if ended:
            self.revoke()
            return
        try:
            client, _ = sock.accept()
        except (BlockingIOError, ConnectionAbortedError):
            return
        client.setblocking(False)
        if self.policy is not None or not self.lease.is_core(client, self.owner):
            client.close()
            return
        self.add("client", client, self.receive)
        try:
            self.add("core", os.pidfd_open(credentials(client)[0]), self.disconnect)
            check(self.lease.is_core(client, self.owner))
            self.policy = fan_policy.Policy(self.stop, self.power.profile)
            self.token = secrets.randbelow(2**63 - 1) + 1
            self.buffer = bytearray()
            self.seq = -1
            self.window, self.count = now_ms(), 0
        except (OSError, Invalid):
            self.disconnect()

    def receive(self, sock, ended):
        if ended:
            self.disconnect()
            return
        try:
            chunk = sock.recv(LIMIT - len(self.buffer))
        except BlockingIOError:
            return
        except OSError:
            self.disconnect()
            return
        if not chunk:
            self.disconnect()
            return
        self.buffer.extend(chunk)
        if b"\n" not in self.buffer:
            if len(self.buffer) == LIMIT:
                self.disconnect()
            return
        now = now_ms()
        if now - self.window >= 1000:
            self.window, self.count = now, 0
        self.count += 1
        if self.count > 32 or self.buffer.count(b"\n") != 1 or self.buffer[-1] != 10:
            self.disconnect()
            return
        try:
            reply = self.request(decode(self.buffer), now)
        except Invalid as error:
            reply = dict(ok=False, error=str(error))
        self.buffer.clear()
        if self.policy is not None:
            try:
                sock.sendall(json.dumps(reply, separators=(",", ":")).encode() + b"\n")
            except OSError:
                self.disconnect()

    def request(self, request, now):
        policy = self.policy
        reply = dict(ok=True, v=1, lease=self.token)
        if self.seq < 0:
            check(request == {"v": 1, "op": "hello"})
            self.seq = 0
            reply["caps"] = policy.caps
            policy.pwm = self.io.read()
            if self.power.suspended:
                policy.reason = "sleep"
            else:
                (mean, _), _ = self.io.sample()
                policy.filtered = (self.power.smoothed_temp or mean) if mean else None
        else:
            check(integer(request.get("lease"), 1) == self.token, "stale")
            seq = integer(request.get("seq"), 1)
            check(seq > self.seq, "stale")
            reply["seq"] = self.seq = seq
            expired = policy.expire(now)
            initial = policy.accepted is None
            try:
                changed = policy.command(request, now)
            except Invalid:
                if expired:
                    self.update(False)
                raise
            if changed or expired:
                if initial:
                    policy.filtered = None
                    # An interrupted hand-back must survive watcher/daemon loss.
                    with self.marker.open("x") as mark:
                        mark.write(f"{os.getpid()}\n")
                self.update(False)
            else:
                self.schedule()
        check(self.policy is policy, "stale")
        reply["status"] = policy.status()
        return reply

    def schedule(self):
        if self.timer is not None:
            self.glib.source_remove(self.timer)
            self.timer = None
        if self.policy:
            due = [t for t in (self.policy.deadline, self.policy.next_step) if t is not None]
            if due:
                self.timer = self.glib.timeout_add(max(1, min(due) - now_ms()), self.advance)

    def advance(self):
        self.timer = None
        try:
            self.update(False)
        except Exception:
            self.trip()
        return False

    def alive(self):
        poll = select.poll()
        for name in ("grant", "owner", "core", "client"):
            handle = self.handles[name][0]
            poll.register(handle, select.POLLIN if name != "client" else select.POLLRDHUP)
        return not poll.poll(0)

    def update(self, regular):
        policy, power = self.policy, self.power
        if policy.profile != power.profile:
            policy.switch(power.profile)
        if power.suspended:
            policy.reset(power.profile, "sleep")
            policy.pwm = self.io.read()
        elif policy.accepted is not None:
            current = self.io.read()
            temps, online = self.io.sample()
            now = now_ms()
            policy.expire(now)
            cfg = power.fan_config
            pwm = policy.plan(now, regular, current, temps, online,
                              cfg["charging_pwm"], cfg["smoothing"])
            if not self.alive():
                self.disconnect()
                return
            self.io.commit(pwm, temps[0])
            power.smoothed_temp = policy.filtered or 0.0
            policy.pwm = pwm
            if policy.preview is None and policy.filtered is not None:
                policy.applied = policy.accepted
        self.schedule()

    def disconnect(self, *_):
        policy, self.policy = self.policy, None
        self.remove("core", "client")
        self.schedule()
        if policy is not None and policy.accepted is not None:
            self.io.restore(policy)
            self.marker.unlink()

    def revoke(self):
        self.remove("listen", "owner", "grant")
        self.disconnect()

    def trip(self):
        # Stop accepting client traffic for this daemon lifetime. Keep the
        # startup fuse and any unconfirmed restoration marker for inspection.
        if self.failed:
            return
        self.failed = True
        type(self.power).failed = True
        print("wDeck fan adapter disabled; reverting to Armada", file=sys.stderr)
        self.remove(*list(self.handles))
        self.policy = None
        self.schedule()
        self.power.fan_safe()


def adapted_class(vendor, lease):
    class ManagedPower(vendor.ArmadaPower):
        adapter = None
        failed = False

        def __init__(self):
            super().__init__()
            try:
                self.adapter = Adapter(self, vendor, lease)
            except Exception:
                type(self).failed = True
                print("wDeck fan adapter unavailable; retaining Armada", file=sys.stderr)

        def load_config(self):
            super().load_config()
            if self.adapter and not self.adapter.failed:
                try:
                    self.adapter.revoke()
                except Exception:
                    self.adapter.trip()

        def apply_profile(self):
            super().apply_profile()
            if (self.adapter and self.adapter.policy and
                    self.adapter.policy.profile != self.profile):
                try:
                    self.adapter.update(False)
                except Exception:
                    self.adapter.trip()

        def fan_tick(self):
            adapter = self.adapter
            if not adapter or not adapter.policy or adapter.policy.accepted is None:
                return super().fan_tick()
            try:
                if self.suspended:
                    super().fan_tick()
                    adapter.update(False)
                else:
                    self.perf_tick()
                    adapter.update(True)
                    vendor.sd_notify("WATCHDOG=1")
            except Exception:
                adapter.trip()
                vendor.sd_notify("WATCHDOG=1")
            return True
    return ManagedPower
