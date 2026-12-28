"""Optional big-cluster control for the lifetime of the Armada profile lease."""
from pathlib import Path
import time


OFF, AUTO, SUSTAINED = b"0", b"1", b"2"
SAMPLE = 0.25
BURST = 2
COOLDOWN = 12
READBACK_TIMEOUT = 0.040


class UnconfirmedCpuWrite(RuntimeError):
    """A submitted request may still take effect. Require lease recovery."""


class Acceleration:
    """Only a new load after a quiet interval can start another automatic burst."""

    def __init__(self):
        self.until = None
        self.cooldown = 0
        self.armed = True
        self.hot = False

    def stop(self, now):
        if self.until is not None:
            self.until = None
            self.cooldown = now + COOLDOWN

    def hold(self, now):
        self.stop(now)
        self.hot = True
        self.cooldown = now + COOLDOWN

    def allow(self, mode, now, busy, temperatures):
        if mode == AUTO and busy is None:
            self.stop(now)
            return False
        if mode != AUTO or busy < 35 or (self.until is not None and now >= self.until):
            self.stop(now)
        if mode == AUTO and busy < 35 and now >= self.cooldown:
            self.armed = True
        if mode == OFF or (mode == AUTO and self.until is None and
                           (not self.armed or busy < 65 or now < self.cooldown)):
            return False
        if self.hot and now < self.cooldown:
            return False
        try:
            cpu, gpu = temperatures()
        except (ValueError, OSError):
            self.hold(now)
            return False
        # Temperatures are millidegrees. Keep the sustained ceiling conditional
        # too, as the lower presets use gentler fan curves than Performance.
        if cpu >= 78000 or gpu >= 65000:
            self.hold(now)
        elif now >= self.cooldown and cpu < 65000 and gpu < 55000:
            self.hot = False
        if mode == SUSTAINED:
            return not self.hot
        if self.until is not None:
            if cpu < 70000 and gpu < 60000:
                return True
            self.stop(now)
        else:
            self.armed = False
            if cpu < 60000 and gpu < 55000 and not self.hot:
                self.until = now + BURST
                return True
        return False


def number(path):
    return int(path.read_bytes())


def hottest(paths):
    values = [number(path) for path in paths]
    if not values or min(values) < 1000 or max(values) > 150000:
        raise ValueError("missing or invalid temperature")
    return max(values)


class Cpu:
    def __init__(self, limits, profile, policies=Path("/sys/devices/system/cpu/cpufreq"),
                 thermal=Path("/sys/class/thermal"), counters=Path("/proc/stat")):
        ids = sorted(limits["eco"])
        big = ids[-1]
        self.paths = [policies / f"policy{p}" / "scaling_max_freq" for p in ids]
        self.presets = {name: tuple(caps[p] for p in ids) for name, caps in limits.items()}
        self.low, self.normal, self.high = (limits[name][big] for name in
                                            ("eco", "balanced", "performance"))
        self.profile = profile
        self.native = self.written = self.blocked = None
        policy = policies / f"policy{big}"
        self.cores = {b"cpu" + n for n in (policy / "related_cpus").read_bytes().split()}
        available = set(map(int, (policy / "scaling_available_frequencies").read_bytes().split()))
        if not self.cores or not {self.low, self.normal, self.high} <= available:
            raise ValueError("unrecognized CPU policy")
        self.cpu, self.gpu = [], []
        for zone in thermal.glob("thermal_zone*"):
            kind = (zone / "type").read_bytes().strip().lower()
            if kind.startswith(b"cpu"):
                self.cpu.append(zone / "temp")
            elif kind.startswith(b"gpu"):
                self.gpu.append(zone / "temp")
        self.temperatures()
        self.counters = counters
        self.previous = None
        self.gate = Acceleration()

    def temperatures(self):
        return hottest(self.cpu), hottest(self.gpu)

    def load(self):
        result = {}
        with self.counters.open("rb") as source:
            for line in source:
                if not line.startswith(b"cpu"):
                    break
                fields = line.split()
                if fields[0] in self.cores:
                    # guest and guest_nice are already included in user/nice.
                    user, nice, system, idle, wait, irq, soft, steal = map(int, fields[1:9])
                    busy = user + nice + system + irq + soft
                    result[fields[0]] = busy, busy + idle + wait + steal
        return result

    def demand(self, now):
        sample = self.load()
        prior, self.previous = self.previous, (now, sample)
        if prior is None or now - prior[0] > 1:
            return None
        old = prior[1]
        peak = None
        for core in old.keys() & sample.keys():
            work, total = sample[core]
            before, start = old[core]
            if 0 <= work - before <= total - start and total > start:
                peak = max(peak or 0, 100 * (work - before) // (total - start))
        return peak

    def limits(self):
        return tuple(number(path) for path in self.paths)

    def set_limit(self, before, target):
        expected = (*before[:-1], target)
        try:
            self.paths[-1].write_bytes(f"{target}\n".encode())
            # cpufreq applies the policy asynchronously. Only the old snapshot
            # is a reason to wait. Never reissue the write or chase a new cap.
            deadline = time.monotonic() + READBACK_TIMEOUT
            while True:
                observed = self.limits()
                if observed == expected:
                    return
                remaining = deadline - time.monotonic()
                if observed != before or remaining <= 0:
                    break
                time.sleep(min(0.001, remaining))
        except (OSError, ValueError) as error:
            raise UnconfirmedCpuWrite from error
        raise UnconfirmedCpuWrite

    def tick(self, mode):
        """Return False while Armada or the kernel owns an unrecognized limit."""
        now = time.clock_gettime(time.CLOCK_BOOTTIME)
        if mode is None and self.written is None:
            return True
        current = self.limits()
        if mode is None and current != self.written:
            return True
        if current == self.blocked:
            return False
        self.blocked = None
        if current != (self.written or self.native):
            self.previous = None
            self.gate.stop(now)
            if self.written and self.written[-1] > self.native[-1]:
                # Losing a raised ceiling can be a thermal limit even if the
                # observed frequencies happen to match another preset.
                self.gate.hold(now)
            if current not in self.presets.values():
                # Includes suspend, thermal throttling and partially changed
                # profiles. Wait for a complete signature without rewriting it.
                return False
            # A clamp on the fastest cluster alone can look exactly like a
            # lower preset on Pocket DS. Check once on entry, never poll the
            # service while the same unconfirmed limits remain in effect.
            if (any(caps[:-1] == current[:-1] and caps[-1] > current[-1]
                    for caps in self.presets.values()) and
                    self.presets.get(self.profile()) != current):
                self.blocked = current
                return False
            self.native, self.written = current, None
        base = self.native[-1]
        target = self.low if mode == OFF else base
        if mode != AUTO or base == self.high:
            self.previous = None
        if mode in (AUTO, SUSTAINED) and base != self.high:
            busy = self.demand(now) if mode == AUTO else 0
            if self.gate.allow(mode, now, busy, self.temperatures):
                target = self.normal if base == self.low else self.high
        else:
            self.gate.stop(now)
        if target == current[-1]:
            return True
        if current == self.written and current in self.presets.values():
            # Pocket DS Balanced at its raised ceiling and Performance have
            # identical CPU limits. Resolve only when relinquishing that cap.
            actual = self.presets.get(self.profile())
            if actual is not None and actual[:-1] != current[:-1]:
                return False
            # With no reply, conservatively drop our own boost rather than
            # extending it or repeatedly starting the status client.
            self.native = actual or self.native
            if mode != OFF:
                target = self.native[-1]
        if self.limits() != current:
            return False
        if target != current[-1]:
            self.set_limit(current, target)
        # Keep the previous ownership until the new limit (including a
        # return to the native profile) has actually been confirmed.
        self.written = None if target == self.native[-1] else (*current[:-1], target)
        return True
