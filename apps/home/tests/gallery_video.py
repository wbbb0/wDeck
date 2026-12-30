"""Exercise two four-second animated test sources, landscape AVC and portrait HEVC.

WD_ISOLATED=1 xvfb-run -a python3 -B apps/home/tests/gallery_video.py \
    target/debug/wdeck-home h264.mp4 hevc.mp4 [output]
"""
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

from PIL import ImageGrab

gallery = runpy.run_path(str(Path(__file__).with_name("gallery.py")))
smoke, send, read, xd = (gallery[k] for k in ("smoke", "send", "read", "xd"))


def exercise(link, task, clips, art, out):
    def nav(button):
        send(link, {"Navigate": button})

    def command(expected):
        reply = read(link)["command"]["Gallery"]
        assert reply["action"] == expected, reply
        return reply["serial"]

    def project(index, revision, serial):
        grant = gallery["viewer"](clips[index], f"id-{index}")
        width, height = [(640, 360), (360, 640)][index]
        grant.update(video=True, width=width, height=height, duration_ms=4000)
        page = gallery["page"](revision, art, serial=serial, cursor=index, viewer=grant)
        for row in page["gallery"]["items"][:2]:
            row.update(video=True, duration_ms=4000)
        return page

    def wait_for(predicate, label):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            image = ImageGrab.grab().convert("RGB")
            if predicate(image):
                image.thumbnail((1152, 648))
                image.save(out / (label + ".png"))
                return
            time.sleep(.05)
        raise AssertionError(label)

    def center(image):
        w, h = image.size
        return image.crop((w//2-h//5, h//6, w//2+h//5, h*2//3)).resize((90, 60))

    def content():
        return center(ImageGrab.grab().convert("RGB")).tobytes()

    def picture(image):
        # Color bars from the synthetic movies, never white loading or error text.
        # A pending gallery grid can still be visible just after a projection.
        return any(max(rgb)-min(rgb) > 180 for rgb in center(image).getdata())

    def settled():
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            before = content()
            time.sleep(.35)
            if before == content():
                return before
        raise AssertionError("playback did not pause")

    send(link, {"Theme": dict(reduced=True)})
    nav("a")
    serial = command({"View": "id-0"})
    for index, label in enumerate(("avc", "hevc")):
        projected = project(index, index*2+2, serial)
        send(link, {"Page": projected})
        wait_for(picture, label + "-opened")
        source = settled()
        nav("a")
        wait_for(lambda frame: picture(frame) and center(frame).tobytes() != source,
                 label + "-playing")
        nav("a")
        settled()
        nav("left")
        settled()
        w, h = ImageGrab.grab().size
        y = h - round(77 * min(w / 960, h / 536))
        start = content()
        xd("mousemove", w//3, y, "mousedown", 1, "mousemove", w*2//3, y, "mouseup", 1)
        wait_for(lambda frame: picture(frame) and center(frame).tobytes() != start,
                 label + "-scrubbed")
        nav("a")
        time.sleep(.3)
        smoke["activate_client"](link, task, 3 + 2*index, active=False)
        settled()
        smoke["activate_client"](link, task, 4 + 2*index, page=projected)
        settled()
        if index == 0:
            nav("a")
            nav("rb")
            serial = command({"View": "id-1"})
            send(link, {"Page": gallery["page"](3, art, serial=serial, opening="id-1")})
        else:
            nav("right")
            nav("b")
            serial = command("CloseView")
            send(link, {"Page": gallery["page"](5, art, serial=serial)})
            nav("b")
            assert read(link)["command"] == "Back"


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    binary, landscape, portrait = (Path(value).resolve() for value in sys.argv[1:4])
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        art = gallery["pictures"](tmp)
        task = smoke["management_task"]()
        out = Path(sys.argv[4]).resolve() if len(sys.argv) > 4 else tmp
        out.mkdir(parents=True, exist_ok=True)
        with smoke["client"](binary, {"app": "gallery"}, tmp, task=task,
                             page=gallery["page"](1, art)) as (sock, _):
            exercise(sock, task, (landscape, portrait), art, out)
