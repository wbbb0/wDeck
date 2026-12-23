#!/usr/bin/env python3
"""Verify a closed PE fixture's report against its actual portable and prefix files."""

import argparse
import json
from pathlib import Path


def value(path):
    lines = path.read_bytes().splitlines()
    if len(lines) != 2 or lines[0] != b"WDECK-FIXTURE-1" or not lines[1].isdigit():
        raise ValueError("invalid synthetic save contents")
    return int(lines[1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("game", type=Path, help="directory containing the selected fixture executable")
    parser.add_argument("prefix", type=Path, help="the disposable Proton compatdata directory or pfx itself")
    parser.add_argument("--arch", type=int, choices=(32, 64), required=True)
    parser.add_argument("--portable-read", type=int, required=True)
    parser.add_argument("--profile-read", type=int, required=True)
    parser.add_argument("--input", action="store_true", help="require exactly one deliberate F6 and one left click")
    parser.add_argument("--media", action="store_true", help="require playback API success and decoded AVI frames")
    parser.add_argument("--graphics", action="store_true", help="require CJK glyphs and D3D11 hardware device")
    args = parser.parse_args()
    prefix = args.prefix / "pfx" if (args.prefix / "pfx").is_dir() else args.prefix
    report = json.loads((args.game / "fixture-result.json").read_text())
    assert report["phase"] == "closed" and report["arch"] == args.arch, report
    assert report["portable_read"] == args.portable_read, report
    assert report["profile_read"] == args.profile_read, report
    assert report["portable_written"] == args.portable_read + 1, report
    assert report["profile_written"] == args.profile_read + 1, report
    profile = list((prefix / "drive_c" / "users").glob(
        f"*/AppData/Roaming/wDeckFixture-{args.arch}/続き/記録.sav",
    ))
    assert len(profile) == 1, profile
    assert value(args.game / "save" / "第一章.sav") == report["portable_written"]
    assert value(profile[0]) == report["profile_written"]
    if args.input:
        assert all(report[field] == 1 for field in ("f6_down", "f6_up", "left_down", "left_up")), report
        assert report["mouse_moves"] > 0, report
    if args.media:
        assert report["video_open"] and report["video_frames"] and report["audio_api_ok"], report
    if args.graphics:
        assert report["cjk_glyphs"] and report["d3d11_ok"], report
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
