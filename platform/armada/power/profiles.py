"""Session-only Armada limits. See docs/validation/power-profiles.md for measurements."""

# Armada clamps all curves on the board to the same running minimum.
_FAN_MIN_PWM = {"ayn,odin3": 40, "ayaneo,pocketds": 32}
_ODIN_GUARDS = {
    "eco": "80:104,84:153,90:204,96:255",
    "balanced": "77:96,80:112,84:153,90:204,96:255",
    "performance": "78:112,82:153,86:204,90:255",
}

# CPU maxima (kHz), automatic GPU ceiling (MHz), end of the idle plateau
# (°C), then the remaining temperature-to-PWM points.
# Leave the bottom of the GPU range and the active governor free to idle.
_PROFILES = {
    "ayn,odin3": {
        "eco": ({0: 1785600, 6: 1958400}, 734, 46,
                "55:48,65:56,74:72," + _ODIN_GUARDS["eco"]),
        "balanced": ({0: 2227200, 6: 2246400}, 900, 43,
                     "50:48,55:56,65:64,72:80," + _ODIN_GUARDS["balanced"]),
        "performance": ({0: 2400000, 6: 2649600}, 967, 39,
                        "45:48,52:56,62:72,70:80,74:88," + _ODIN_GUARDS["performance"]),
    },
    "ayaneo,pocketds": {
        "eco": ({0: 1344000, 3: 1785600, 7: 1843200}, 615, 46,
                "56:48,65:56,72:64,75:80,78:104,84:153,90:204,96:255"),
        "balanced": ({0: 1555200, 3: 1920000, 7: 1977600}, 719, 44,
                     "53:48,60:56,70:64,75:80,78:104,84:153,90:204,96:255"),
        "performance": ({0: 1555200, 3: 1920000, 7: 2092800}, 794, 42,
                        "50:48,58:56,68:64,74:80,78:104,82:153,86:204,90:255"),
    },
}


def for_board(board: str) -> dict[str, dict[str, str]]:
    """Return only the changes to the three presets and the running fan floor."""
    floor = _FAN_MIN_PWM[board]
    settings = {
        "profile." + name: {
            "cpu_governor": "schedutil",
            "cpu_underclock": "custom",
            **{f"cpu_max_policy{policy}": str(freq) for policy, freq in caps.items()},
            "gpu_min": "0.0",
            "gpu_max": "1.0",
            "gpu_max_mhz": str(gpu),
            "fan_curve": f"0:{floor},{idle_until}:{floor},{curve}",
        }
        for name, (caps, gpu, idle_until, curve) in _PROFILES[board].items()
    }
    settings["fan"] = {"min_pwm": str(floor)}
    return settings


def cpu_limits(board):
    """All big-cluster limits and signatures come from the measured presets."""
    return {name: caps.copy() for name, (caps, *_) in _PROFILES[board].items()}


def fan_capabilities(board="ayn,odin3", hot=False):
    """Build negotiated defaults separately from the vendor fallback profiles."""
    caps = dict(board=board, stop=board == "ayn,odin3", min_pwm=_FAN_MIN_PWM[board],
                quantum=8, max_restart=51, defaults={}, guards={})
    if hot:
        caps.update(hot=True, linked=True, boost=caps["stop"])
    if board == "ayaneo,pocketds":
        caps["fixed"] = {}
        for name, (_, _, idle, curve) in _PROFILES[board].items():
            points = [list(map(int, pair.split(":"))) for pair in curve.split(",")]
            # The original high segment still protects the fault/recovery path.
            caps["guards"][name] = points[-4:]
            caps["fixed"][name] = [[idle, caps["min_pwm"]]] + points[:-1]
            caps["defaults"][name] = dict(hot=100, stop=False, h=0, up=1, down=1)
        return caps

    for name, (second, third, last) in {
            "eco": ([65, 23], [80, 41], 92),
            "balanced": ([65, 26], [77, 38], 92),
            "performance": ([62, 29], [78, 45], 88),
    }.items():
        first = _PROFILES[board][name][2]
        end = [last - 2, 80] if hot else [last, 100]
        curve = dict(points=[[first, 16], second, third, end], stop=True, h=3, up=1, down=1)
        if hot:
            curve["hot"] = 100
        caps["defaults"][name] = curve
        caps["guards"][name] = [list(map(int, pair.split(":"))) for pair in _ODIN_GUARDS[name].split(",")]
    return caps
