"""Read the physical board identity once at each Armada adapter boundary."""
from pathlib import Path
from typing import NamedTuple


class Handheld(NamedTuple):
    name: str
    compatible: str
    lid: bool
    bottom: bool


POCKET_DS = Handheld("AYANEO Pocket DS", "ayaneo,pocketds", True, True)
ODIN_3 = Handheld("AYN Odin 3", "ayn,odin3", False, False)
SUPPORTED = (POCKET_DS, ODIN_3)


def detect(root=Path("/sys/firmware/devicetree/base")):
    name = (root / "model").read_bytes().removesuffix(b"\0").decode("ascii")
    board = (root / "compatible").read_bytes().split(b"\0", 1)[0].decode("ascii")
    for device in SUPPORTED:
        if name == device.name and board == device.compatible:
            return device
    raise RuntimeError("unrecognized handheld model or board")


if __name__ == "__main__":
    try:
        print("dual" if detect().bottom else "single")
    except (OSError, UnicodeError, RuntimeError) as error:
        raise SystemExit("wDeck cannot identify the handheld") from error
