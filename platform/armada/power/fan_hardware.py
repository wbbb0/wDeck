"""Fan sensor and actuator checks, called only inside Armada powerd."""
from pathlib import Path
import math
import re
import time

from fan_policy import Motion, SAFE_START, floor_at
from profiles import fan_capabilities


PWM_PARENT = Path("/sys/devices/platform/pwm-fan/hwmon")
SUPPLIES = Path("/sys/class/power_supply")
CONTROL_PREFIXES = ("cpu", "gpu", "video", "mem")


def now_ms():
    return time.clock_gettime_ns(time.CLOCK_BOOTTIME) // 1_000_000


def text(path):
    return path.read_text(encoding="ascii").strip()


def external_power():
    """Unknown is not battery power. Preserve the vendor scope exclusions."""
    found = False
    online = False
    try:
        for supply in SUPPLIES.iterdir():
            kind = text(supply / "type")
            if not kind or kind == "Unknown":
                return None
            if kind == "Battery":
                continue
            try:
                if text(supply / "scope") == "Device":
                    continue
            except FileNotFoundError:
                pass  # scope is optional
            value = text(supply / "online")
            if value not in ("0", "1"):
                return None
            found = True
            online |= value == "1"
    except (OSError, ValueError):
        return None
    return online if found else None


def identity(power):
    hwmon = power.fan_hwmon.resolve(strict=True)
    if (hwmon.parent != PWM_PARENT or not re.fullmatch(r"hwmon[0-9]+", hwmon.name)
            or text(hwmon / "name") != "pwmfan"
            or power.fan_enable.resolve(strict=True) != hwmon / "pwm1_enable"
            or text(power.fan_enable) != "3"
            or power.fan_pwm.resolve(strict=True) != hwmon / "pwm1"):
        raise ValueError("unverified pwm-fan node")
    return hwmon


class Hardware:
    def __init__(self, power, vendor, motion=None, board="ayn,odin3"):
        self.power, self.vendor = power, vendor
        self.caps = fan_capabilities(board)
        self.motion = motion or Motion()
        self.hwmon = identity(power)
        self.zones = [(temp, text(temp.parent / "type").lower()) for temp in power.temp_paths]
        if (len(self.zones) < 3 or len(set(self.zones)) != len(self.zones) or
                not all(name.startswith(CONTROL_PREFIXES) for _, name in self.zones) or
                any(not any(name.startswith(group) for _, name in self.zones)
                    for group in ("cpu", "gpu"))):
            raise ValueError("incomplete thermal coverage")
        self.confirmed = self.read()
        self.pending = 0

    def check_grant(self):
        cfg = self.power.fan_config
        if (cfg["min_pwm"] != self.caps["min_pwm"] or cfg["max_pwm"] != 255 or
                cfg["pwm_quantum"] != self.caps["quantum"] or
                not 1 <= cfg["ramp_up"] <= 255 or not 1 <= cfg["ramp_down"] <= 255 or
                self.confirmed != self.power.last_pwm):
            raise ValueError("unexpected fan configuration or output")
        # Vendor discovery can silently miss an unreadable type. Reconcile
        # once per grant, also checking fan bindings on non-control zones.
        thermal = self.zones[0][0].parent.parent
        discovered = set()
        for zone in thermal.iterdir():
            if not zone.name.startswith("thermal_zone"):
                continue
            kind = text(zone / "type").lower()
            if not kind:
                raise ValueError("unknown thermal zone")
            if kind.startswith(CONTROL_PREFIXES):
                sensor = zone / "temp"
                if not 1000 <= int(text(sensor)) <= 150000:
                    raise ValueError("invalid thermal reading")
                discovered.add((sensor, kind))
            for link in zone.iterdir():
                if re.fullmatch(r"cdev[0-9]+", link.name) and text(link / "type") == "pwm-fan":
                    raise ValueError("kernel thermal zone controls pwm-fan")
        if discovered != set(self.zones):
            raise ValueError("thermal coverage changed")

    def read(self):
        if identity(self.power) != self.hwmon:
            raise ValueError("pwm-fan changed")
        value = int(text(self.power.fan_pwm))
        if not 0 <= value <= 255 or (not value and not self.caps["stop"]):
            raise ValueError("invalid PWM")
        return value

    def sample(self):
        start = now_ms()
        values = []
        peak = 0
        valid = True
        for path, kind in self.zones:
            try:
                value = int(text(path))
                peak = max(peak, min(150000, value) / 1000)
                if (not 1000 <= value <= 150000 or
                        text(path.parent / "type").lower() != kind):
                    valid = False
                values.append(value // 1000)
            except (OSError, ValueError):
                valid = False
        online = external_power()
        # Do not use a partially read batch, including one spanning sleep.
        mean = None
        if valid and now_ms() - start <= 500:
            mean = sum(sorted(values, reverse=True)[:3]) // 3
        return (mean, peak), online

    def confirm(self, pwm, current, boost):
        if not (self.caps["min_pwm"] <= pwm <= 255 or (pwm == 0 and self.caps["stop"])):
            raise ValueError("unsupported fan output")
        if current != pwm and not self.vendor.write_text(self.power.fan_pwm, pwm):
            raise OSError("fan output failed")
        if self.read() != pwm:
            raise OSError("fan output unconfirmed")
        self.power.last_pwm = self.confirmed = pwm
        self.pending = 0
        if current == 0 and pwm:
            self.motion.start(now_ms(), boost or SAFE_START)

    def emergency(self):
        """A failed write may have taken effect. Never lower a known protection.
        A telemetry failure must not prevent independent PWM confirmation.
        """
        power = self.power
        try:
            (_, peak), online = self.sample()
            guards = self.caps["guards"][power.profile]
            guard = math.ceil(floor_at(guards, max(peak, power.smoothed_temp)))
            charge = power.fan_config["charging_pwm"] if online is not False else 0
            current = self.read()
            pwm = max(self.vendor.FAN_SAFE_PWM, guard, charge, current,
                      self.confirmed, self.pending, power.last_pwm)
        except Exception:
            # Without a usable reading only full output is conservative, and
            # only a positively identified actuator may receive that command.
            if identity(power) != self.hwmon:
                raise ValueError("pwm-fan changed")
            current, pwm = None, 255
        self.confirm(pwm, current, SAFE_START)

    def commit(self, pwm, mean, boost, *, expected=None):
        power = self.power
        self.pending = pwm
        current = self.read()
        if current != (power.last_pwm if expected is None else expected):
            raise OSError("unexpected fan output change")
        self.confirm(pwm, current, boost)
        if power.connection:
            variant = self.vendor.GLib.Variant
            power.emit_properties({"FanPwm": variant("u", pwm),
                                   "FanRpm": variant("u", power.fan_rpm_value()),
                                   "Temperature": variant("u", mean or 0)})

    def restore(self, policy):
        """Return to today's Armada target now, including when leaving zero."""
        power = self.power
        (mean, peak), online = self.sample()
        charge = power.fan_config["charging_pwm"] if online is not False else 0
        if power.suspended:
            target = power.suspend_target_pwm(int(peak) if mean is not None else 0)
        else:
            target = power.target_pwm(mean) if mean is not None else self.vendor.FAN_SAFE_PWM
            target = max(target, math.ceil(floor_at(policy.caps["guards"][power.profile], peak)))
        current = self.read()
        if mean is None or online is None or current != power.last_pwm:
            target = max(target, current, self.vendor.FAN_SAFE_PWM)
        if not power.suspended:
            target = max(target, self.motion.floor(now_ms()))
        if not current:
            target = max(target, self.vendor.FAN_SAFE_PWM)
        power.smoothed_temp = float(mean or 0)
        self.commit(max(target, charge, policy.caps["min_pwm"]), mean, SAFE_START, expected=current)
