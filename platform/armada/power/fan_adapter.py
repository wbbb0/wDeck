"""Optional fan grant on the power daemon's existing GLib loop."""
import json
import os
import secrets
import select
import socket
import struct
import sys

import fan_policy
from fan_policy import Invalid, check, integer
from fan_hardware import Hardware, now_ms


LIMIT = 4096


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
    def __init__(self, power, vendor, lease, board):
        self.power, self.vendor, self.lease = power, vendor, lease
        self.board = board
        self.glib = vendor.GLib
        self.marker = lease.STATE / "fan-active"
        self.handles = {}
        self.timer = self.policy = None
        self.failed = False
        self.active = self.preparing = False
        self.motion = fan_policy.Motion()
        self.io = Hardware(power, vendor, self.motion, board)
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
            request = link.recv(8)
            pid, uid, _ = credentials(link)
            record = self.lease.record()
            if request == b"V1":
                # Installation health probe. It cannot create a grant, change
                # policy, start a timer or write a fan target.
                check(uid == 0 and record is None and not self.preparing and
                      not self.power.suspended and not self.active and self.policy is None)
                (mean, _), online = self.io.sample()
                check(mean is not None and online is not None and
                      self.io.read() == self.power.last_pwm > 0)
                link.sendall(b"V1")
                self.remove("grant")
                return
            check(request == b"F1")
            check(uid == 0 and record and record.get("watch") == pid and "original" in record)
            # Only the original Odin watcher ever granted access without a board.
            check(record.get("board", "ayn,odin3") == self.board)
            self.owner = record["owner"]
            with self.lease.owner_event(self.owner) as alive:
                self.add("owner", os.pidfd_open(self.owner[1]), self.grant_lost)
                check(not alive.poll(0))
            check(not self.marker.exists())
            self.io = Hardware(self.power, self.vendor, self.motion, self.board)
            self.io.check_grant()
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
            cfg = self.power.fan_config
            ramp = (cfg["ramp_up"], cfg["ramp_down"]) if "fixed" in self.io.caps else None
            self.policy = fan_policy.Policy(self.power.profile, self.motion, board=self.board, ramp=ramp)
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

    def vendor_filter(self):
        value = self.power.smoothed_temp
        return value if type(value) in (float, int) and 1 <= value <= 150 else None

    def request(self, request, now):
        policy = self.policy
        reply = dict(ok=True, v=1, lease=self.token)
        if self.seq < 0:
            features = request.keys() - {"op", "v"}
            check(request["op"] == "hello" and all(request[key] is True for key in features))
            if features == {"boost", "linked", "hot"}:
                policy.enable_hot()
            elif "fixed" in policy.caps:
                raise Invalid("invalid")  # Older clients cannot represent the fixed PWM curve.
            elif features == {"boost", "linked"}:
                policy.caps.update(boost=True, linked=True)
            else:
                check(not features)
            self.seq = 0
            reply["caps"] = policy.caps
            policy.pwm = self.io.read()
            if self.power.suspended or self.preparing:
                policy.reason = "sleep"
            else:
                (mean, _), _ = self.io.sample()
                policy.filtered = (self.vendor_filter() or mean) if mean else None
        else:
            check(integer(request.get("lease"), 1) == self.token, "stale")
            seq = integer(request.get("seq"), 1)
            check(seq > self.seq, "stale")
            reply["seq"] = self.seq = seq
            expired = policy.expire(now)
            initial = policy.accepted is None
            try:
                changed = policy.command(request, now)
            except fan_policy.OldEpoch:
                # Return current state for a raced preview/renew. Never replay
                # the action or extend a later preview's lease.
                changed = False
            except Invalid:
                if expired:
                    self.update(False)
                raise
            if changed or expired:
                if initial:
                    # Armada still owns the filter between hello and apply.
                    # A sleep transition invalidates the pre-sleep history.
                    policy.filtered = None if policy.reason == "sleep" else self.vendor_filter()
                    # An interrupted hand-back must survive watcher/daemon loss.
                    with self.marker.open("x") as mark:
                        self.active = True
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
        if self.policy and self.policy.accepted is not None and self.policy.reason != "sleep":
            due = [t for t in (self.policy.deadline, self.policy.next_step) if t is not None]
            now = now_ms()
            # Only a fresh plan consumes the deadline. A status request or
            # readback that crosses it must still schedule the pending step.
            if self.motion.until:
                due.append(self.motion.until)
            if due:
                self.timer = self.glib.timeout_add(max(1, min(due) - now), self.advance)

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
        if power.suspended or self.preparing:
            policy.reset(power.profile, "sleep")
            if not power.suspended and policy.accepted is not None:
                self.io.restore(policy)
            policy.pwm = self.io.read()
            if policy.pwm != power.last_pwm:
                raise OSError("sleep output unconfirmed")
        elif policy.accepted is not None:
            current = self.io.read()
            temps, online = self.io.sample()
            now = now_ms()
            policy.expire(now)
            cfg = power.fan_config
            pwm, boost = policy.plan(now, regular, current, temps, online,
                                     cfg["charging_pwm"], cfg["smoothing"])
            if not self.alive():
                self.disconnect()
                return
            self.io.commit(pwm, temps[0], boost)
            if policy.next_step is not None:
                policy.next_step = self.motion.next_ramp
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
            self.release_marker()

    def release_marker(self):
        if self.active:
            self.marker.unlink()
            self.active = False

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
        self.safe()
        try:
            self.remove(*list(self.handles))
            self.policy = None
            self.schedule()
            self.release_marker()
        except Exception:
            self.recover_unit()
        print("wDeck fan adapter disabled; reverting to Armada", file=sys.stderr)

    @staticmethod
    def recover_unit():
        try:
            print("wDeck fan hand-back unconfirmed; requesting unit recovery",
                  file=sys.stderr, flush=True)
        finally:
            os._exit(1)

    def safe(self):
        try:
            self.io.emergency()
        except Exception:
            # A GLib callback exception alone does not stop the watchdog.
            # Don't run vendor finally handlers that overwrite last_pwm with
            # an unchecked 128. Let the original unit recover with the fuse set.
            self.recover_unit()


def adapted_class(vendor, lease, board):
    class ManagedPower(vendor.ArmadaPower):
        adapter = None
        failed = False

        def __init__(self):
            super().__init__()
            try:
                self.adapter = Adapter(self, vendor, lease, board)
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

        def target_pwm(self, temp):
            target = super().target_pwm(temp)
            if self.adapter and self.adapter.motion.until:
                target = max(target, self.adapter.motion.floor(now_ms()))
            return target

        def fan_safe(self):
            if self.adapter and (self.adapter.active or self.adapter.failed):
                self.adapter.safe()
            else:
                super().fan_safe()

        def handle_prepare_for_sleep(self, connection, sender, path, iface, signal, params):
            adapter = self.adapter
            if not adapter or adapter.failed:
                return super().handle_prepare_for_sleep(connection, sender, path, iface, signal, params)
            adapter.preparing = params.unpack()[0]
            # logind and the vendor Suspend/Resume methods are independent.
            # Keep the native CPU/GPU and suspend transitions entirely native.
            if not adapter.preparing and adapter.policy:
                adapter.policy.reset(self.profile, "sleep")
            super().handle_prepare_for_sleep(connection, sender, path, iface, signal, params)
            if adapter.policy:
                try:
                    adapter.update(False)
                except Exception:
                    adapter.trip()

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
            return True
    return ManagedPower
