"""Check the profile contract shared with Armada's configuration reader."""
import runpy
import unittest
from pathlib import Path


for_board = runpy.run_path(str(Path(__file__).with_name("profiles.py")))["for_board"]


class ProfileTest(unittest.TestCase):
    def test_policy_shape_limits_and_fan_protection(self):
        for board, policies in (("ayn,odin3", (0, 6)), ("ayaneo,pocketds", (0, 3, 7))):
            sections = for_board(board)
            self.assertEqual(set(sections), {"profile.eco", "profile.balanced", "profile.performance"})
            previous = None
            for name in ("eco", "balanced", "performance"):
                with self.subTest(board=board, profile=name):
                    values = sections["profile." + name]
                    self.assertTrue(all(isinstance(v, str) for v in values.values()))
                    self.assertEqual(values["cpu_underclock"], "custom")
                    self.assertEqual(values["gpu_min"], "0.0")
                    caps = {k for k in values if k.startswith("cpu_max_")}
                    self.assertEqual(caps, {f"cpu_max_policy{p}" for p in policies})
                    limits = [int(values[k]) for k in sorted(caps)] + [int(values["gpu_max_mhz"])]
                    if previous:
                        self.assertTrue(all(a <= b for a, b in zip(previous, limits)))
                        self.assertLess(previous[-1], limits[-1])
                    previous = limits
                    points = [tuple(map(int, pair.split(":"))) for pair in values["fan_curve"].split(",")]
                    self.assertEqual(points[0], (0, 51))
                    self.assertEqual(points[-1][1], 255)
                    self.assertLessEqual(points[-1][0], 90 if name == "performance" else 96)
                    for (a, low), (b, high) in zip(points, points[1:]):
                        self.assertLess(a, b)
                        self.assertLessEqual(low, high)

    def test_unsupported_board_never_uses_another_boards_limits(self):
        with self.assertRaises(KeyError):
            for_board("unknown")


if __name__ == "__main__":
    unittest.main()
