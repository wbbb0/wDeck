#!/usr/bin/env python3
"""Compare two full library-baseline runs. Motion and ID probes require review."""
import argparse
import json
from pathlib import Path

from PIL import Image, ImageChops


def load(path):
    return json.loads(path.read_text())


def pixels(first, second):
    with Image.open(first) as a, Image.open(second) as b:
        if a.mode != b.mode or a.size != b.size:
            return f"{a.mode} {a.size} -> {b.mode} {b.size}"
        diff = ImageChops.difference(a, b)
        box = diff.getbbox()
        if box:
            red, green, blue = diff.split()
            mask = ImageChops.lighter(red, ImageChops.lighter(green, blue))
            return f"{a.width*a.height-mask.histogram()[0]} pixels, bbox {box}"
    return None


def sequence(path):
    trace = load(path)
    times = trace["actions"]
    rows = trace["frames"]
    if not rows or not times or any(not (path.parent / f["file"]).is_file() for f in rows):
        raise ValueError(f"missing trace data in {path}")
    return rows


def describe(rows):
    start, end = rows[0]["edge"], rows[-1]["edge"]
    changed = [f for f in rows if f["edge"] != start]
    xs = [f["edge"][0] for f in rows if f["edge"]]
    return dict(start=start, end=end, distinct=len({tuple(f["edge"] or ()) for f in rows}),
                missing=sum(f["edge"] is None for f in rows),
                first_change_ms=changed[0]["end"] if changed else None,
                travel_x=(max(xs)-min(xs)) if xs else None)


def compare(a, b):
    failures, checked = 0, 0
    for size in ["1024x768", "1280x720"]:
        left, right = a / size, b / size
        first, second = load(left / "manifest.json"), load(right / "manifest.json")
        print(size, first.pop("binary"), second.pop("binary"))
        if first != second:
            raise ValueError(f"fixture or environment mismatch in {size}")
        for mode in ("dark-normal", "light-normal", "dark-reduced", "light-reduced"):
            ref, new = left / mode, right / mode
            names = {p.name for p in ref.glob("*.png")}
            if len(names) != 17 or names != {p.name for p in new.glob("*.png")}:
                raise ValueError(f"incomplete static set in {size}/{mode}")
            for name in sorted(names):
                checked += 1
                delta = pixels(ref / name, new / name)
                if delta:
                    failures += 1
                    print("DIFF", size, mode, name, delta)
            for label, directory in (("ref", ref), ("new", new)):
                delta = pixels(directory / "before-cover.png", directory / "after-cover.png")
                if delta:
                    failures += 1
                    print("RESTORE", size, mode, label, delta)
            for case in ("focus", "reverse", "scroll", "drag", "enter-grid", "cover"):
                traces = [sequence(root / case / "trace.json") for root in (ref, new)]
                print("MOTION", size, mode, case, *map(describe, traces))
        probes = {p.name for p in (left / "r15").iterdir()}
        if len(probes) != 14 or probes != {p.name for p in (right / "r15").iterdir()}:
            raise ValueError(f"incomplete R15 set in {size}")
        for case in sorted(probes):
            for label, folder in (("ref", left), ("new", right)):
                root = folder / "r15" / case
                sequence(root / "input/trace.json")
                print("R15", size, case, label, load(root / "result.json"))
    print(f"Static pairs {checked}, differences {failures}. Review MOTION and R15 separately.")
    return int(bool(failures))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    raise SystemExit(compare(args.baseline, args.candidate))
