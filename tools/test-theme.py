#!/usr/bin/env python3
"""Check the Slint palette without a display, a game library or device settings."""
from itertools import combinations
from math import dist
from pathlib import Path
import re
import unittest


UI = Path(__file__).resolve().parents[1] / "crates/ui/ui"
SOURCE = (UI / "theme.slint").read_text(encoding="utf-8")
HEX = r"#([0-9a-fA-F]{6})"
SWATCHES = re.findall(
    rf"\{{\s*light:\s*{HEX},\s*dark:\s*{HEX},\s*ink:\s*{HEX},\s*edge:\s*{HEX}\s*\}}",
    SOURCE,
)


def linear(rgb):
    return tuple(v / 12.92 if v <= 0.04045 else ((v + 0.055) / 1.055) ** 2.4
                 for v in (c / 255 for c in bytes.fromhex(rgb)))


def luminance(rgb):
    r, g, b = linear(rgb)
    return 0.2126*r + 0.7152*g + 0.0722*b


def contrast(a, b):
    low, high = sorted((luminance(a), luminance(b)))
    return (high + 0.05) / (low + 0.05)


def mix(fill, paper, percent):
    # Slint weights the receiver by the given percentage for opaque colors.
    return bytes(int((a*percent + b*(100-percent) + 50) // 100)
                 for a, b in zip(bytes.fromhex(fill), bytes.fromhex(paper))).hex()


def oklab(rgb):
    r, g, b = linear(rgb)
    long = (0.4122214708*r + 0.5363325363*g + 0.0514459929*b) ** (1/3)
    medium = (0.2119034982*r + 0.6806995451*g + 0.1073969566*b) ** (1/3)
    short = (0.0883024619*r + 0.2817188376*g + 0.6299787005*b) ** (1/3)
    return (0.2104542553*long + 0.7936177850*medium - 0.0040720468*short,
            1.9779984951*long - 2.4285922050*medium + 0.4505937099*short,
            0.0259040371*long + 0.7827717662*medium - 0.8086757660*short)


class Theme(unittest.TestCase):
    def test_persisted_fills(self):
        self.assertEqual(len(SWATCHES), 16)
        for index, expected in enumerate((
            "a4e82c 22deb1 35c6ff 6395ff b38aff ff76b9 ff806b ffba28",
            "c2f46d 60e4b2 62d5ff 91adff c49fff ffa7d2 ff9789 ffcc62",
        )):
            self.assertEqual([row[index].lower() for row in SWATCHES[:8]], expected.split())

    def test_distinct_fills(self):
        # Regression margin for this grid, not a color-vision accessibility guarantee.
        for index, mode in enumerate(("light", "dark")):
            colors = [oklab(row[index]) for row in SWATCHES]
            distance, a, b = min((dist(colors[a], colors[b]), a, b)
                                 for a, b in combinations(range(len(colors)), 2))
            self.assertGreaterEqual(distance, 0.06, (mode, a, b))

    def test_contrast(self):
        on_accent = re.search(rf"on-accent:\s*{HEX}", SOURCE).group(1)
        capacity = (UI / "capacity.slint").read_text(encoding="utf-8")
        weights = re.search(r"self.chosen \? (\d+)% : (\d+)%", capacity)
        overlay, opacity = re.search(
            r"background:\(parent.highlighted \? Palette\.(\w+) : [^)]+\)\.with-alpha\(([\d.]+)\)",
            capacity).groups()
        layer = 100 * float(opacity)
        sheet = (UI / "sheet.slint").read_text(encoding="utf-8")
        disabled = 100 * float(re.search(
            r"accent\.with-alpha\(root.data.disabled \? ([\d.]+) : 1\)", sheet).group(1))
        pick = int(re.search(r"pick:\s*fill\.mix\(surface,\s*(\d+)%\)", SOURCE).group(1))
        surfaces = {name: (light, dark) for name, light, dark in re.findall(
            rf"(\w+)\s*[:=]\s*bright\s*\?\s*{HEX}\s*:\s*{HEX}", SOURCE)}
        for mode in (0, 1):
            colors = {name: pair[mode] for name, pair in surfaces.items()}
            self.assertGreaterEqual(contrast(colors["low"], colors["ink"]), 2.5)
            for tint, (light, dark, ink, edge) in enumerate(SWATCHES):
                with self.subTest(mode=("light", "dark")[mode], tint=tint):
                    fill = dark if mode else light
                    paper = colors["surface"]
                    backgrounds = [colors["bg"], colors["raised"], paper, mix(fill, paper, pick)]
                    for bg in backgrounds:
                        for text in (colors["ink"], colors["subtle"], colors["low"], dark if mode else ink):
                            self.assertGreaterEqual(contrast(text, bg), 4.5, (text, bg))
                    self.assertGreaterEqual(contrast(on_accent, fill), 4.5)
                    for bg in backgrounds:
                        self.assertGreaterEqual(contrast(on_accent, mix(fill, bg, disabled)), 4.5)
                    # CapacityMap uses stronger hover and selected blends.
                    for weight in map(int, weights.groups()):
                        bg = mix(fill, paper, weight)
                        part = paper if overlay == "paper" else colors[overlay]
                        for surface in (bg, mix(part, bg, layer)):
                            backgrounds.append(surface)
                            for text in (colors["ink"], colors["subtle"]):
                                self.assertGreaterEqual(contrast(text, surface), 4.5, (text, surface))
                    for bg in backgrounds:
                        self.assertGreaterEqual(contrast(dark if mode else edge, bg), 3, bg)


if __name__ == "__main__":
    unittest.main()
