"""WD_ISOLATED=1 xvfb-run -a python3 -B apps/home/tests/gallery.py target/debug/wdeck-home [output]"""
import os
from pathlib import Path
import runpy
import sys
import tempfile

from PIL import Image, ImageDraw

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
read, send, xd, key = (smoke[k] for k in ("read", "send", "xd", "key"))


def pictures(tmp):
    result = []
    colors = [("#295077", "#b6d7ec", "#142542"), ("#007c83", "#cdf09e", "#1a4256"),
              ("#522070", "#e26c94", "#1c1432"), ("#a34343", "#ffd37c", "#6c2d37")]
    for i, (sky, light, dark) in enumerate(colors):
        image = Image.new("RGB", (320, 180), sky)
        draw = ImageDraw.Draw(image)
        x = 52 + i * 58
        draw.ellipse((x, 24, x + 46, 70), fill=light)
        draw.polygon([(0, 120), (82, 61 + 18 * i), (156, 116), (272, 72),
                      (320, 103), (320, 180), (0, 180)], fill=dark)
        path = tmp / f"image-{i}.png"
        image.save(path)
        result.append(path)
    return result


def viewer(path, ident):
    st = path.stat()
    return dict(id=ident, source=str(path), dev=st.st_dev, ino=st.st_ino, size=st.st_size,
                ctime=st.st_ctime_ns // 10**9, ctime_ns=st.st_ctime_ns % 10**9,
                width=320, height=180, video=False, duration_ms=0)


def page(rev, art, **changes):
    result = smoke["quick_page"](rev, 0, 0, 0, "gallery", "")["Page"]
    items = [dict(id=f"id-{n}", title=f"山海 {n}", time="12 月 29 日 18:24",
                  thumbnail=str(art[n % len(art)]), video=n % 5 == 2,
                  bytes=1024, error="", can_trash=True, duration_ms=31400 if n % 5 == 2 else 0)
             for n in range(48)]
    window = dict(snapshot=1, serial=0, start=0, total=160, items=items, cursor=None,
                  locate=None, failed=None, frozen=False, note="", viewer=None, busy=False)
    window.update(changes)
    return dict(result, title="截图库", fields=[], style="List", gallery=window)


def exercise(link, task, art, out):
    def frame(name):
        return smoke["screenshot"](out, name)

    def nav(*keys):
        for button in keys:
            send(link, {"Navigate": button})

    def expect(action, snapshot=1):
        reply = read(link)["command"]
        data = reply["Gallery"]
        assert data["action"] == action and data["snapshot"] == snapshot, reply
        return data["serial"]

    def fence():
        send(link, {"Ping": 17})
        actual = read(link)["command"]
        assert actual == {"Pong": 17}, actual

    def refresh(rev, **opts):
        send(link, {"Page": page(rev, art, **opts)})
        fence()

    send(link, {"Theme": dict(light=False, reduced=True)})
    fence()
    initial = frame("gallery-dark")
    w, h = initial.size
    scale = min(w / 960, h / 536)
    x, y = int(112 * scale), int(107 * scale)
    assert initial.getpixel((x, y)) == (41, 80, 119), initial.getpixel((x, y))
    send(link, {"GalleryThumb": dict(snapshot=0, id="id-0", thumbnail=str(art[1]),
                                      duration_ms=0, error="")})
    fence()
    assert frame("gallery-stale-thumbnail").getpixel((x, y)) == (41, 80, 119)
    nav("x")
    serial = expect({"Freeze": True})
    refresh(2, serial=serial, frozen=True)
    key("Tab", "space")
    frame("gallery-selected")
    nav("y")
    data = read(link)["command"]["Gallery"]
    chosen = data["action"]["Trash"]
    assert not chosen["all"] and sorted(chosen["exceptions"]) == ["id-0", "id-1"], chosen
    refresh(3, serial=data["serial"], total=160, frozen=True)
    key("ctrl+a", "shift+Tab", "Return")
    nav("y")
    serial = expect({"Trash": {"all": True, "exceptions": ["id-0"]}})
    refresh(4, serial=serial, total=160, locate="id-6", frozen=True)
    frame("gallery-confirm-locate")
    nav("b")
    serial = expect({"Locate": False})
    refresh(5, serial=serial, total=160, frozen=True)
    nav("rb", "rb", "y")  # clear, then Y is disabled
    fence()
    nav("b")
    serial = expect({"Freeze": False})
    refresh(6, serial=serial)
    send(link, {"Theme": dict(light=True, reduced=False)})
    frame("gallery-light")
    xd("mousemove", x, y, "click", 1)
    fence()  # single mouse click only moves focus
    xd("click", 1)
    serial = expect({"View": "id-0"})
    grant = viewer(art[0], "id-0")
    refresh(7, serial=serial, viewer=grant)
    # The source is decoded asynchronously through the verified descriptor.
    for _ in range(15):
        picture = frame("gallery-fit")
        if picture.getpixel((w//2, h//2)) == (41, 80, 119):
            break
    else:
        raise AssertionError("missing decoded image")
    nav("a")
    original = frame("gallery-original")
    if w > 340:
        assert original.getpixel((w//2-161, h//2)) == (0, 0, 0)
        assert original.getpixel((w//2-159, h//2)) == (41, 80, 119)
    nav("rb")
    serial = expect({"View": "id-1"})
    refresh(8, serial=serial, viewer=dict(viewer(art[1], "id-1"), ino=0))
    frame("gallery-stale")
    nav("b")
    serial = expect("CloseView")
    refresh(9, serial=serial)
    # A drag, including a return to the initial cell, cannot select or open.
    xd("mousemove", x, y, "mousedown", 1, "mousemove", x+45, y, "sleep", .06,
       "mousemove", x, y, "mouseup", 1)
    fence()
    key("Menu")
    serial = expect({"Trash": dict(all=False, exceptions=["id-1"])})
    refresh(10, serial=serial, total=10000)
    nav("x")
    serial = expect({"Freeze": True})
    refresh(11, serial=serial, total=10000, frozen=True)
    nav("rb", "y")
    fence()  # an oversized batch must never be submitted or silently truncated
    nav("lt")
    for _ in range(30):
        nav("down")
    reply = read(link)["command"]["Gallery"]
    assert 0 < reply["action"]["Window"] < 10000, reply
    send(link, {"SuspendPage": dict(revision=11)})
    nav("a", "x", "y")
    fence()
    smoke["activate_client"](link, task, 2, active=False, visible=False)
    smoke["activate_client"](link, task, 3, page=page(12, art, total=0, items=[], snapshot=2))
    empty = frame("gallery-empty")
    # Returning to another snapshot must not replay the previous batch warning.
    area = empty.crop((int(w * .65), int(h * .80), int(w * .90), int(h * .85)))
    assert len(set(area.getdata())) == 1, "stale operation feedback"
    nav("x", "y", "a")
    fence()
    # An offer accepted in multi-select is reissued once after the fresh scan.
    refresh(13, snapshot=3, frozen=True, locate="id-6")
    nav("y")
    serial = expect({"Locate": True}, 3)
    refresh(14, serial=serial, snapshot=3)
    send(link, {"Page": page(15, art, serial=serial, snapshot=4, locate="id-6")})
    serial = expect({"Locate": True}, 4)
    refresh(16, serial=serial, snapshot=4, cursor=6)
    nav("x")
    expect({"Freeze": True}, 4)
    # A rejected Freeze must not leave the client in a local selection mode.
    refresh(17, serial=serial, snapshot=4)
    nav("x", "b")
    serial = expect({"Freeze": True}, 4)
    fence()
    send(link, {"Page": page(18, art, serial=serial, snapshot=4, frozen=True)})
    serial = expect({"Freeze": False}, 4)
    refresh(19, serial=serial, snapshot=4, cursor=0)
    nav("a")
    serial = expect({"View": "id-0"}, 4)
    refresh(20, serial=serial, snapshot=4, viewer=grant)
    nav("rb", "rb")
    serial = expect({"View": "id-1"}, 4)
    fence()  # no speculative request for ID 2 under the same revision
    refresh(21, serial=serial, snapshot=4, opening="id-1")
    shown = viewer(art[1], "id-1")
    refresh(22, serial=serial, snapshot=4, viewer=shown)
    nav("rb")
    expect({"View": "id-2"}, 4)
    refresh(23, serial=serial, snapshot=4, viewer=shown)  # rejected move
    nav("b")
    serial = expect("CloseView", 4)
    refresh(24, serial=serial, snapshot=4)
    nav("y")
    serial = expect({"Trash": dict(all=False, exceptions=["id-1"])}, 4)
    refresh(25, serial=serial, snapshot=4)
    nav("a", "b", "b")
    serial = expect({"View": "id-1"}, 4)
    fence()
    send(link, {"Page": page(26, art, serial=serial, snapshot=4, opening="id-1")})
    expect("CloseView", 4)
    # The worker finishes before the close is processed. Close on the new
    # viewer revision once, without leaking a Back to the management root.
    send(link, {"Page": page(27, art, serial=serial, snapshot=4, viewer=shown)})
    serial = expect("CloseView", 4)
    refresh(28, serial=serial, snapshot=4)
    # Resume with an empty, unauthorized projection, then a shifted listing.
    nav("right", "right")
    send(link, {"SuspendPage": dict(revision=28)})
    smoke["activate_client"](link, task, 4, active=False, visible=False)
    smoke["activate_client"](link, task, 5, page=page(29, art, total=0, items=[], snapshot=5))
    nav("a", "y")
    fence()
    shifted = page(30, art)["gallery"]["items"][1:]
    refresh(30, serial=serial, items=shifted, snapshot=6)
    nav("a")
    serial = expect({"View": "id-3"}, 6)
    refresh(31, serial=serial, items=shifted, cursor=9, snapshot=6)
    # A hundred newer captures push the selected ID outside the first window.
    send(link, {"SuspendPage": dict(revision=31)})
    smoke["activate_client"](link, task, 6, active=False, visible=False)
    smoke["activate_client"](link, task, 7, page=page(32, art, total=0, items=[], snapshot=7))
    newer = [dict(shifted[0], id=f"new-{i}") for i in range(100)]
    rows = newer + shifted
    send(link, {"Page": page(33, art, items=rows[:96], total=len(rows), snapshot=8)})
    nav("a")
    serial = expect({"Restore": {"id": "id-10", "index": 9}}, 8)
    fence()
    refresh(34, serial=serial, items=rows[51:], total=len(rows), start=51, cursor=109, snapshot=8)
    nav("a")
    serial = expect({"View": "id-10"}, 8)
    refresh(35, serial=serial, items=rows[51:], total=len(rows), start=51, snapshot=8)
    nav("b")
    assert read(link)["command"] == "Back"
    send(link, {"ManagementBack": dict(revision=35)})
    assert read(link)["command"] == {"ManagementReturn": dict(revision=35, target=None)}
    fence()


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        art = pictures(tmp)
        task = smoke["management_task"]()
        out = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else tmp
        out.mkdir(parents=True, exist_ok=True)
        with smoke["client"](str(Path(sys.argv[1]).resolve()), {"app": "gallery"}, tmp,
                             page=page(1, art), task=task) as (sock, _):
            exercise(sock, task, art, out)
