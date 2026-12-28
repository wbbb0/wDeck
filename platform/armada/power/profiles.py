"""Session-only Armada limits. See docs/validation/power-profiles.md for measurements."""

# CPU policy maximums in kHz, automatic GPU ceiling in MHz, temperature °C to PWM.
# Leave the bottom of the GPU range and the active governor free to idle.
_PROFILES = {
    "ayn,odin3": {
        "eco": ({0: 1785600, 6: 1958400}, 734,
                "0:51,55:51,65:64,74:80,80:104,84:153,90:204,96:255"),
        "balanced": ({0: 2227200, 6: 2246400}, 900,
                     "0:51,48:51,60:72,70:88,77:96,80:112,84:153,90:204,96:255"),
        "performance": ({0: 2400000, 6: 2649600}, 967,
                        "0:51,43:51,55:80,65:88,74:96,78:112,82:153,86:204,90:255"),
    },
    "ayaneo,pocketds": {
        "eco": ({0: 1344000, 3: 1785600, 7: 1843200}, 615,
                "0:51,57:51,66:56,72:72,78:104,84:153,90:204,96:255"),
        "balanced": ({0: 1555200, 3: 1920000, 7: 1977600}, 719,
                     "0:51,50:51,60:56,70:72,75:88,78:104,84:153,90:204,96:255"),
        "performance": ({0: 1555200, 3: 1920000, 7: 2092800}, 794,
                        "0:51,46:51,58:56,68:72,74:80,78:104,82:153,86:204,90:255"),
    },
}


def for_board(board: str) -> dict[str, dict[str, str]]:
    """Return fresh values for the three existing Armada profile sections."""
    return {
        "profile." + name: {
            "cpu_governor": "schedutil",
            "cpu_underclock": "custom",
            **{f"cpu_max_policy{policy}": str(freq) for policy, freq in caps.items()},
            "gpu_min": "0.0",
            "gpu_max": "1.0",
            "gpu_max_mhz": str(gpu),
            "fan_curve": curve,
        }
        for name, (caps, gpu, curve) in _PROFILES[board].items()
    }


def cpu_limits(board):
    """All big-cluster limits and signatures come from the measured presets."""
    return {name: caps.copy() for name, (caps, _, _) in _PROFILES[board].items()}
