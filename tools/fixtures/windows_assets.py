#!/usr/bin/env python3
"""Generate original audiovisual fixtures and a manifest for the Win32 demo."""

import argparse
import hashlib
import json
import math
import struct
import wave
from pathlib import Path

TITLE = "検証 VN"
PORTABLE_SEED = 7
ARCHES = {"x86": 0x014C, "x64": 0x8664}
WIDTH, HEIGHT, FPS, FRAMES = 160, 90, 8, 16


def chunk(fourcc, payload):
    return fourcc + struct.pack("<I", len(payload)) + payload + bytes(len(payload) % 2)


def list_chunk(fourcc, payload):
    return chunk(b"LIST", fourcc + payload)


def avi(path):
    # Each uncompressed bottom-up BGR frame has a four-byte-aligned stride.
    frame_bytes = WIDTH * HEIGHT * 3
    movie = bytearray()
    index = bytearray()
    for phase in range(FRAMES):
        samples = bytearray()
        for y in range(HEIGHT):
            for x in range(WIDTH):
                if 8 + phase * 7 <= x < 40 + phase * 7 and 24 <= y < 54:
                    samples.extend((40, 162, 248))
                else:
                    samples.extend((82 + y, 42 + x // 3, 26 + phase * 4))
        index.extend(struct.pack("<4sIII", b"00db", 0x10, len(movie) + 4, frame_bytes))
        movie.extend(chunk(b"00db", samples))
    avih = struct.pack(
        "<14I", 1_000_000 // FPS, frame_bytes * FPS, 0, 0x10, FRAMES,
        0, 1, frame_bytes, WIDTH, HEIGHT, 0, 0, 0, 0,
    )
    strh = struct.pack(
        "<4s4sIHH8I4h", b"vids", b"DIB ", 0, 0, 0,
        0, 1, FPS, 0, FRAMES, frame_bytes, 0xFFFFFFFF, 0,
        0, 0, WIDTH, HEIGHT,
    )
    strf = struct.pack("<IiiHHIIiiII", 40, WIDTH, HEIGHT, 1, 24, 0, frame_bytes, 0, 0, 0, 0)
    hdrl = list_chunk(b"hdrl", chunk(b"avih", avih) +
                      list_chunk(b"strl", chunk(b"strh", strh) + chunk(b"strf", strf)))
    path.write_bytes(chunk(b"RIFF", b"AVI " + hdrl + list_chunk(b"movi", movie) + chunk(b"idx1", index)))


def sound(path):
    rate = 22050
    frames = bytearray()
    for index in range(rate // 2):
        time = index / rate
        envelope = min(1.0, time / 0.03, (0.5 - time) / 0.07)
        frames.extend(struct.pack("<h", round(4600 * envelope * math.sin(2 * math.pi * 440 * time))))
    with wave.open(str(path), "wb") as stream:
        stream.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        stream.writeframes(frames)


def game_directory(out, arch):
    return out / "games" / TITLE / arch


def generate(out):
    metadata = {}
    # Generated DIB icons provide three sizes without carrying third-party media.
    sizes = (16, 32, 64)
    directory = bytearray(struct.pack("<HHH", 0, 1, len(sizes)))
    data = bytearray()
    for size in sizes:
        xor = bytearray()
        for y in range(size):
            for x in range(size):
                pixel = (158, 238, 65, 255) if x * 4 // size == y * 4 // size else (55, 35, 19, 255)
                xor.extend(pixel)
        mask = bytes(((size + 31) // 32) * 4 * size)
        dib = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, len(xor), 0, 0, 0, 0) + xor + mask
        directory.extend(struct.pack("<BBBBHHII", size, size, 0, 0, 1, 32, len(dib), 6+16*len(sizes)+len(data)))
        data.extend(dib)
    (out / "synthetic.ico").write_bytes(directory + data)
    for arch in ARCHES:
        game = game_directory(out, arch)
        (game / "save").mkdir(parents=True)
        (game / "wdeck-fixture.marker").write_bytes(b"WDECK-FIXTURE-1\n")
        (game / "save" / "第一章.sav").write_bytes(f"WDECK-FIXTURE-1\n{PORTABLE_SEED}\n".encode())
        avi(game / "clip.avi")
        sound(game / "tone.wav")
        metadata[arch] = str(game.relative_to(out))
    print(json.dumps(metadata))


def check_pe(file):
    data = file.read_bytes()
    if data[:2] != b"MZ":
        raise ValueError("not a Windows PE")
    offset, = struct.unpack_from("<I", data, 0x3C)
    if data[offset:offset + 4] != b"PE\0\0":
        raise ValueError("missing PE signature")
    machine, = struct.unpack_from("<H", data, offset + 4)
    optional_magic, = struct.unpack_from("<H", data, offset + 24)
    subsystem, = struct.unpack_from("<H", data, offset + 24 + 68)
    return machine, optional_magic, subsystem


def verify(out):
    samples, archives = {}, []
    for arch, machine in ARCHES.items():
        game = game_directory(out, arch)
        binary = game / f"wdeck-fixture-{arch}.exe"
        expected_magic = 0x10B if arch == "x86" else 0x20B
        assert check_pe(binary) == (machine, expected_magic, 2), binary
        paths = (path for path in game.rglob("*") if path.is_file())
        samples[arch] = {
            "machine": hex(machine),
            "relative_exe": binary.relative_to(out).as_posix(),
            "portable_seed": PORTABLE_SEED,
            "files": {path.relative_to(game).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
                      for path in sorted(paths)},
        }
    for file in sorted((out / "archives").glob("*")):
        if file.suffix in (".rar", ".rev"):
            archives.append({"path": file.relative_to(out).as_posix(), "bytes": file.stat().st_size,
                             "sha256": hashlib.sha256(file.read_bytes()).hexdigest()})
    data = {"synthetic": True, "games": samples, "archives": archives}
    (out / "manifest.json").write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"PE32 and PE32+ verified; {len(archives)} archive files")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("generate", "verify"))
    parser.add_argument("output", type=Path)
    options = parser.parse_args()
    (generate if options.mode == "generate" else verify)(options.output)
