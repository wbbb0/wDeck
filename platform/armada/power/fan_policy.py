"""Bounded Armada fan policy. No file or device I/O."""
import math
from typing import NamedTuple

from profiles import fan_capabilities


class Invalid(ValueError):
    pass


class OldEpoch(Invalid):
    """A well-formed audition lost a race with a controller transition."""


SAFE_PWM = 128


class Start(NamedTuple):
    pwm: int
    duration_ms: int


# Fault recovery remains independent of personal boost settings.
SAFE_START = Start(SAFE_PWM, 3000)


class Motion:
    """Physical limits survive a change of draft, profile or connection."""
    def __init__(self):
        self.until = self.next_ramp = self.boost = 0

    def start(self, now, boost):
        """Called once after a confirmed transition from zero."""
        self.boost = boost.pwm
        self.until = now + boost.duration_ms if self.boost else 0
        self.next_ramp = now + 300

    def floor(self, now):
        return self.boost if now < self.until else 0

    def consume(self, now):
        pending = self.boost
        if now >= self.until:
            self.until = self.boost = 0
        return pending


def check(condition, reason="invalid"):
    if not condition:
        raise Invalid(reason)


def integer(n, low=0, high=2**63 - 1):
    check(type(n) is int and low <= n <= high)
    return n


def interpolate(points, temp):
    if temp <= points[0][0]:
        return points[0][1]
    for (a, y), (b, z) in zip(points, points[1:]):
        if temp <= b:
            return y + (z - y) * (temp - a) / (b - a)
    return points[-1][1]


def floor_at(guards, temp):
    return 0 if temp < guards[0][0] else interpolate(guards, temp)


def validate(caps, name, curve):
    check(type(name) is str and name in caps["defaults"])
    check(type(curve) is dict)
    fields = {"h", "stop", "up", "down"}
    if caps.get("hot"):
        fields.add("hot")
        integer(curve.get("hot"), 80, 100)
    if "fixed" in caps:
        check(caps.get("hot") and curve.keys() == fields and curve["stop"] is False)
        integer(curve["h"], 0, 0)
        integer(curve["up"], 1, 1)
        integer(curve["down"], 1, 1)
        return
    check(curve.keys() - {"boost"} == fields | {"points"})
    if "boost" in curve:
        boost = curve["boost"]
        check(caps.get("boost") and type(boost) is dict and
              boost.keys() - {"duration_ms"} == {"enabled", "strength"})
        check(type(boost["enabled"]) is bool and integer(boost["strength"], 20, 100) % 5 == 0)
        check(integer(boost.get("duration_ms", 1000), 200, 3000) % 100 == 0)
    check(type(curve["stop"]) is bool and (caps["stop"] or not curve["stop"]))
    integer(curve["up"], 0, 2)
    integer(curve["down"], 0, 2)
    h = integer(curve["h"], 0, 5)
    points, guards = curve["points"], caps["guards"][name]
    check(type(points) is list and len(points) == 4)
    if caps.get("linked"):
        x, y = 19, 0
        for i, point in enumerate(points):
            check(type(point) is list and len(point) == 2)
            limit = 94 if caps.get("hot") else 100
            if i == 0 and curve["stop"]:
                limit = caps["max_restart"] - h
            x = integer(point[0], x + 1, limit)
            y = integer(point[1], y, curve.get("hot", 100))
        return
    x, y = 27, math.ceil(caps["min_pwm"] * 100 / 255)
    for i, point in enumerate(points):
        check(type(point) is list and len(point) == 2)
        x = integer(point[0], x + 3, guards[-1][0] if i else min(48, caps["max_restart"] - h))
        y = integer(point[1], max(y, math.ceil(floor_at(guards, x) * 100 / 255)), 100)


def start_floor(curve):
    boost = curve.get("boost")
    if boost is None:
        return Start(SAFE_PWM, 1000)
    pwm = (boost["strength"] * 255 + 50) // 100 if boost["enabled"] else 0
    return Start(pwm, boost.get("duration_ms", 1000))


def hot_pwm(curve):
    return (curve["hot"] * 255 + 50) // 100


def evaluate(caps, name, curve, temp, stopped):
    """Evaluate hysteresis first. Quantize only the target, never a ramp step."""
    if curve["stop"] and temp < curve["points"][0][0] + (curve["h"] if stopped else 0):
        return 0, None
    quantum = caps["quantum"]
    if caps.get("hot"):
        end = hot_pwm(curve)
        if temp >= 95:
            return end, None
        if "fixed" in caps:
            requested = interpolate([*caps["fixed"][name], (95, end)], temp)
        else:
            requested = interpolate([*curve["points"], (95, curve["hot"])], temp) * 255 / 100
        guard = 0
    else:
        end = 255
        requested = interpolate(curve["points"], temp) * 255 / 100
        guard = math.ceil(floor_at(caps["guards"][name], temp))
    quantized = min(end, round(requested / quantum) * quantum)
    value = max(caps["min_pwm"], quantized, guard)
    reason = None
    if value > quantized:
        reason = "hot" if guard == value else "minimum"
    return value, reason


def target(caps, name, curve, temp, stopped):
    return evaluate(caps, name, curve, temp, stopped)[0]


def ramp(current, wanted, up, down):
    if not current or not wanted:
        return wanted
    return max(current - down, min(wanted, current + up))


class Policy:
    """One policy per authenticated connection. Times are CLOCK_BOOTTIME ms."""
    def __init__(self, profile, motion=None, board="ayn,odin3", ramp=None):
        self.caps = fan_capabilities(board)
        self.ramp = ramp
        self.profile = profile
        self.accepted = self.applied = self.profiles = None
        self.epoch = 1
        self.preview = None
        self.last_action = -1
        self.preview_off = False
        self.deadline = self.next_step = None
        self.normal = self.last_tick = self.filtered = None
        self.motion = motion or Motion()
        self.reason = "automatic"
        self.target = self.pwm = None

    def enable_hot(self):
        self.caps = fan_capabilities(self.caps["board"], hot=True)

    def status(self):
        return dict(profile=self.profile, epoch=self.epoch, accepted=self.accepted,
                    applied=self.applied, pwm=self.pwm, target=self.target,
                    temp_mc=None if self.filtered is None else math.floor(self.filtered * 1000),
                    preview=self.preview and self.preview["profile"], reason=self.reason)

    def cancel(self):
        if self.preview is not None:
            self.next_step = 0
        self.epoch += 1
        self.preview = self.deadline = None

    def reset(self, profile, reason):
        self.cancel()
        self.profile, self.reason = profile, reason
        self.applied = self.filtered = self.normal = self.last_tick = self.target = None
        self.next_step = None

    def switch(self, profile):
        # A fast return must use the real shadow, not inherit the last
        # audition PWM as a new several-minute normal ramp.
        returning = self.preview is not None or self.next_step is not None
        previous, last_tick, filtered = self.normal, self.last_tick, self.filtered
        self.reset(profile, "automatic")
        self.normal, self.last_tick, self.filtered = previous, last_tick, filtered
        if returning:
            self.next_step = 0

    def expire(self, now):
        if self.deadline is not None and now >= self.deadline:
            self.cancel()
            return True
        return False

    def command(self, request, now):
        """True requests a fresh sample and plan, even between periodic ticks."""
        op = request["op"]
        fields = request.keys() - {"v", "lease", "seq", "op"}
        if op == "status":
            check(not fields)
            return False
        if op == "cancel":
            check(not fields)
            active = self.preview is not None
            self.cancel()
            return active
        if op == "apply":
            check(fields == {"rev", "profiles"})
            rev, profiles = integer(request["rev"]), request["profiles"]
            check(type(profiles) is dict and profiles.keys() == self.caps["defaults"].keys())
            for name, curve in profiles.items():
                validate(self.caps, name, curve)
            if self.accepted == rev:
                check(self.profiles == profiles, "stale")
                if self.preview is None:
                    return False
                self.cancel()
                return True
            check(self.accepted is None or rev > self.accepted, "stale")
            self.cancel()
            self.profiles, self.accepted, self.applied = profiles, rev, None
            return True
        check(op in ("renew", "preview") and "epoch" in fields)
        epoch = integer(request["epoch"], 1)
        if op == "preview":
            check(fields == {"epoch", "rev", "profile", "curve", "step", "at_ms"})
            validate(self.caps, request["profile"], request["curve"])
            integer(request["step"], 0, 17)
            at = integer(request["at_ms"])
            rev = integer(request["rev"])
        else:
            check(fields == {"epoch"})
        if epoch < self.epoch:
            raise OldEpoch("stale")
        check(epoch == self.epoch, "stale")
        if op == "renew":
            check(self.preview is not None, "stale")
            self.deadline = min(now + 1800, self.last_action + 30000)
            return False
        check(self.accepted == rev, "stale")
        check(self.reason not in ("sleep", "power", "sensor", "fault"), "unavailable")
        check(self.last_action < at and 0 <= now - at <= 1000, "stale")
        if self.preview is None:
            self.preview_off = self.pwm == 0
        else:
            check(self.preview["profile"] == request["profile"], "stale")
        self.preview, self.last_action = request, at
        self.deadline = at + 1800
        return True

    def plan(self, now, regular, current, temps, online, charging_pwm, smoothing):
        """temps is (top-three mean °C or None, unsmoothed peak °C)."""
        boosted = self.motion.consume(now)
        mean, peak = temps
        charge = charging_pwm if online is not False else 0
        guards = self.caps["guards"][self.profile]
        curve = self.profiles[self.profile]
        hot = self.caps.get("hot")
        if mean is None or online is None:
            temperature = max(peak, self.filtered or 0)
            guard = math.ceil(floor_at(guards, temperature))
            if hot and temperature >= 95:
                guard = max(guard, hot_pwm(curve))
            self.reset(self.profile, "sensor" if mean is None else "power")
            self.target = max(SAFE_PWM, guard, current, charge, self.motion.floor(now))
            return self.target, SAFE_START
        if self.filtered is None:
            self.filtered = mean
        elif regular:
            self.filtered = self.filtered * smoothing + mean * (1 - smoothing)
        temp = int(self.filtered)
        temperature = max(peak, self.filtered)
        if hot:
            guard = hot_pwm(curve) if temperature >= 95 else 0
        else:
            guard = math.ceil(floor_at(guards, temperature))
        safety = max(guard, charge)
        was_off = (current if self.normal is None else self.normal) == 0
        wanted, limited = evaluate(self.caps, self.profile, curve, temp, was_off)
        if not wanted and peak >= curve["points"][0][0] + (curve["h"] if was_off else 0):
            wanted = self.caps["min_pwm"]
            limited = "demand"
        if self.normal is None:
            # A reconnect can observe the previous lease's elevated output.
            # The temporary floor must never seed the slow normal ramp.
            self.normal = wanted if boosted else current
        # Real history advances only on the original timer. A delayed tick
        # grants at most one step. Extra preview redraws never earn a step.
        if regular or self.last_tick is None:
            elapsed = 3000 if self.last_tick is None else min(3000, now - self.last_tick)
            up, down = self.ramp or ((18, 36, 60)[curve["up"]], (3, 6, 12)[curve["down"]])
            self.normal = ramp(self.normal, wanted, round(up * elapsed / 3000),
                               round(down * elapsed / 3000))
            self.last_tick = now
        elif not wanted or not self.normal:
            self.normal = wanted
        self.normal = max(self.normal, safety)
        self.target = wanted
        self.reason = "normal"
        goal = normal_floor = self.normal
        start_curve = curve
        required = wanted
        if self.preview:
            draft, name, step = (self.preview[key] for key in ("curve", "profile", "step"))
            # A hotter draft can raise the live floor, but must not become
            # the normal ramp history after cancellation or expiry.
            if hot and guard and name == self.profile:
                guard = max(guard, hot_pwm(draft))
                safety = max(guard, charge)
            simulated = 15 + 5 * step if step else temp
            self.target, preview_limit = evaluate(self.caps, name, draft, simulated, self.preview_off)
            self.preview_off = self.target == 0
            demand, demand_limit = wanted, limited
            if name == self.profile or not self.normal:
                start_curve = draft
            if name == self.profile and draft != curve:
                demand, demand_limit = evaluate(self.caps, name, draft, temp, current == 0)
                if not demand and peak >= draft["points"][0][0] + (draft["h"] if not current else 0):
                    demand = self.caps["min_pwm"]
                # Only a real change to this profile can audition a lower
                # output. Moving the simulated temperature cannot do so.
                if demand < wanted:
                    normal_floor = min(demand, self.normal)
            required = max(demand, self.target)
            goal = max(normal_floor, required)
            self.reason = "demand" if goal > self.target else "preview"
            limited = demand_limit if demand > self.target else preview_limit
        # Compare against the requested target, before the ramp and safety
        # floors. A connected charger or a warm sensor alone is not a limit.
        # At 95°C the endpoint can equal the curve target while still
        # overriding the normal ramp. Report that active protection too.
        if safety > required or (hot and guard and guard == safety == required):
            self.reason = "hot" if guard == safety else "charging"
        elif self.caps.get("linked") or limited == "hot":
            self.reason = limited or self.reason
        if self.caps.get("linked") and self.motion.floor(now) > max(safety, goal, required):
            self.reason = "boost"
        # Clamp both the goal and the post-ramp write. A periodic increase
        # can land between preview steps, including while returning to normal.
        safety = max(safety, self.motion.floor(now), normal_floor)
        goal = max(safety, goal)
        # Keep the boost out of the normal ramp history. Only the hardware
        # readback starts its timer, and later edits cannot change that floor.
        if current == 0 and goal:
            if self.preview is None:
                # A cold audition may have stopped the physical output while
                # the normal ramp kept running on the previous curve.
                self.normal = max(self.normal, wanted)
                goal = max(goal, wanted)
            boost = (Start(0, 0) if "fixed" in self.caps else
                     start_floor(start_curve))
            if self.caps.get("linked") and boost.pwm > goal:
                self.reason = "boost"
            self.next_step = None
            return max(goal, boost.pwm, self.caps["min_pwm"]), boost
        if self.preview or self.next_step is not None:
            if boosted and not self.motion.until and current == boosted and goal < current:
                # A short boost can end before even the first preview ramp.
                output = goal
            elif now >= self.motion.next_ramp:
                self.motion.next_ramp = now + 300
                output = ramp(current, goal, 24, 24)
            else:
                output = current if goal else 0
            output = max(safety, output)
            self.next_step = self.motion.next_ramp if output != goal else None
        else:
            output = goal
        return (max(output, self.caps["min_pwm"]) if output else 0), None
