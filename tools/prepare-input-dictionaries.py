#!/usr/bin/env python3
"""Developer-only generator. Ordinary builds use the checked-in tables."""
import argparse
import hashlib
from pathlib import Path
import re
import struct
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "crates/ui/dictionaries"
RIME = "rime/rime-pinyin-simp/615f87326eb3a03bc529c1e0c63b2f6bd30fa456/"
MOZC = "google/mozc/83e3c2bc7dd937cdfaeefc12dffce68a1e4a58bb/"
DICTIONARY = MOZC + "src/data/dictionary_oss/"
SOURCES = {
    "rime-AUTHORS": (RIME + "AUTHORS", "f4cff0fcbca4668ac449c24a53be547e162bc60cce63fdc5d5906801a452edc4"),
    "rime-LICENSE": (RIME + "LICENSE", "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30"),
    "rime-pinyin_simp.dict.yaml": (RIME + "pinyin_simp.dict.yaml", "e341598343a0f0f2035bb1aafc34a7f3bb7887deeecb3f60796262aaa2983e6b"),
    "mozc-README.txt": (DICTIONARY + "README.txt", "6b1de66bc6fa30e0b45dc45b8c8f6c57bd78aff923c261a3efffac8eb86f7bac"),
    "mozc-LICENSE": (MOZC + "LICENSE", "44cdd923b91ea9199293abecc2762c70c87dbf1e581c027a94c416368d1a648c"),
}
for n, digest in enumerate((
    "5b81c3daccdb4cd61606d61f136ed1f553df64ffde3f3ebcb586e389fb298f83",
    "1cc98c17fb138adacfa380074519923b3509fa6b153eb2bb71ca0889e090c80a",
    "5541d559213a80dfd63c81b1e6976f20d5321342103cdb1e3b8aeb727fb4f99f",
    "2f40116c3fc09edea0989f2856f556a34d25f1cc239b56e7243e175c30290a8f",
    "1b08889c527afc3dad403f89452d1fc60187fed8131eb1101ffadb0ecb82bc9a",
    "614b4b8246173e68d80bfaae897dfb4990eac3ee9c8bb2eedc3c1f2a3d681d00",
    "f22dd6184e46e49ec302b42746626af3d4e0ecd269b3b96316e57343af777c34",
    "d05ecfb3d4e4ae721637dba56ff63057255ebb8e350b0e2996796df9323a5755",
    "b5446c22b68efed2f8b070abd8b127d352a74c21398e59ab40dbf5b4f8ae8906",
    "1258bf824c44186917a6501884f336b7c04aad1983e7d7e60573800ef39aa886",
)):
    filename = f"dictionary0{n}.txt"
    SOURCES["mozc-" + filename] = (DICTIONARY + filename, digest)


def collect(directory, allow_download):
    directory.mkdir(parents=True, exist_ok=True)
    for name, (url, digest) in SOURCES.items():
        path = directory / name
        fetch = allow_download and not path.exists()
        if fetch:
            with urllib.request.urlopen("https://raw.githubusercontent.com/" + url, timeout=60) as stream:
                data = stream.read(9_000_000)
        else:
            data = path.read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError("unexpected upstream file: " + name)
        if fetch:
            path.write_bytes(data)


def pinyin(directory):
    with (directory / "rime-pinyin_simp.dict.yaml").open(encoding="utf-8") as source:
        for line in source:
            if "\t" in line:
                word, reading, weight = line.rstrip("\n").split("\t")
                yield reading.replace(" ", ""), word, -int(weight)


def japanese(directory):
    for path in sorted(k for k in SOURCES if k.startswith("mozc-dictionary")):
        with (directory / path).open(encoding="utf-8") as source:
            for line in source:
                reading, _, _, score, word, *_ = line.rstrip("\n").split("\t")
                if (len(word) == 1 or int(score) <= 6000) and re.fullmatch(
                        "[ぁ-ゖー]{1,20}", reading) and re.search("[一-龥]", word):
                    yield reading, word, int(score)


def table(entries):
    index = {}
    for key, word, cost in entries:
        if (not 0 < len(key) <= 32 or not 0 < len(word) <= 12
                or not key.isprintable() or not word.isprintable()):
            continue
        group = index.setdefault(key, {})
        group[word] = min(group.get(word, cost), cost)
    # Binary-search offsets into a read-only body. No per-process hash tables.
    body = bytearray()
    offsets = bytearray()
    count = 0
    for key, scores in sorted(index.items()):
        offsets.extend(struct.pack("<I", len(body)))
        words = sorted(scores, key=lambda w: (scores[w], w))[:256]
        count += len(words)
        body.extend("\t".join([key, *words]).encode("utf-8"))
    offsets.extend(struct.pack("<I", len(body)))
    return b"WDI1" + struct.pack("<I", len(index)) + offsets + body, count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="upstream source cache, outside the repository")
    parser.add_argument("--download", action="store_true", help="fetch missing upstream files")
    parser.add_argument("--check", action="store_true", help="compare without modifying the repository")
    args = parser.parse_args()
    collect(args.directory, args.download)
    if not args.check:
        OUT.mkdir(parents=True, exist_ok=True)

    def publish(name, data):
        path = OUT / name
        if args.check:
            if path.read_bytes() != data:
                raise ValueError("regenerate " + name)
        else:
            path.write_bytes(data)

    for name, entries in [("pinyin", pinyin), ("japanese", japanese)]:
        data, count = table(entries(args.directory))
        print(name, count, "candidates,", len(data), "bytes", hashlib.sha256(data).hexdigest())
        publish(name + ".wdict", data)
    notice = ["wDeck local input tables. Derived, filtered and reordered by tools/prepare-input-dictionaries.py.",
              "Simplified Chinese dictionary: https://github.com/" + RIME.replace("simp/", "simp/tree/"),
              "Japanese dictionary: https://github.com/" + DICTIONARY.replace("mozc/", "mozc/tree/"),
              "Upstream notices follow."]
    for name in ["rime-AUTHORS", "rime-LICENSE", "mozc-LICENSE", "mozc-README.txt"]:
        notice.extend(["", name, (args.directory / name).read_text(encoding="utf-8").rstrip()])
    publish("Dictionaries.txt", ("\n".join(notice) + "\n").encode("utf-8"))


if __name__ == "__main__":
    main()
