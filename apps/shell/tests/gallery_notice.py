"""WD_ISOLATED=1 xvfb-run -a python3 -B apps/shell/tests/gallery_notice.py target/debug/wdeck-shell [output]"""
import os
from pathlib import Path
import runpy
import sys
import tempfile

from PIL import Image

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
read, send, xd = (smoke[k] for k in ("read", "send", "xd"))
marker = (13, 155, 187)


def exercise(link, host, art, out):
    def frame(name, visible):
        for _ in range(12):
            image = smoke["screenshot"](out, f"{host}-gallery-{name}")
            count = image.histogram()[13]
            if count > 250 and visible:
                if sum(1 for pixel in image.getdata() if pixel == marker) > 250:
                    return image
            elif not visible and not any(pixel == marker for pixel in image.getdata()):
                return image
        raise AssertionError(f"{host}: picture visibility in {name}")

    def command():
        return read(link)["command"]

    def expect(expected):
        result = command()
        assert result == expected, (expected, result)

    send(link, {"Theme": dict(reduced=True)})
    if host == "shell":
        smoke["activate_client"](link, host, 2, active=False)
    toast = dict(id="0", generation=46, title="已保存截图", body="山海 · 12 月 29 日 18:24",
                 ticket=42, remaining_ms=8000, enter=False)
    send(link, {"Toast": toast})
    image = frame("text", False)
    w, h = image.size
    scale = min(w/960, h/536)
    xd("mousemove", int(w-98*scale), int(53*scale), "mousedown", 1)
    # Adding an image does not re-arm a banner or steal a held press.
    send(link, {"Toast": dict(toast, thumbnail=str(art))})
    frame("banner", True)
    xd("mouseup", 1)
    expect({"OpenBanner": 42})
    send(link, {"Toast": toast})
    frame("shield", False)
    send(link, {"Toast": None})
    send(link, {"Activation": dict(generation=3, active=True, visible=True,
                                    sidebar=host == "switcher", task=host)})
    send(link, {"Tabs": {"tab": "notices"}})
    page = smoke["quick_page"](31, 0, 0, 0, "rail.notices", "")["Page"]
    base = dict(page["fields"][2], icon="", value="", control="Action")
    header = "notices.open.0"
    page.update(title="通知", style="Feed", notice_expanded=header, notice_banner=46,
                body=toast["body"], cursor=header, cursor_request=1,
                notice_thumbnail=str(art), fields=[
                    dict(base, key=header, label=toast["title"], value="截图库",
                         timestamp="18:24", detail=toast["body"]),
                    dict(base, key="notices.gallery", label="在图库中查看"),
                    dict(base, key="notices.close", label="消除")])
    send(link, {"Page": page})
    expect({"NoticePresented": dict(revision=31, key=header)})
    frame("expanded", True)
    send(link, {"Navigate": "a"})
    expect({"Field": dict(revision=31, key="notices.gallery", value="")})
    send(link, {"Page": dict(page, notice_thumbnail="", revision=32)})
    expect({"NoticePresented": dict(revision=32, key=header)})
    frame("withdrawn", False)
    send(link, {"Navigate": "down"})
    send(link, {"Navigate": "a"})
    expect({"Field": dict(revision=32, key="notices.close", value="")})


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        art = tmp / "shot.png"
        Image.new("RGB", (320, 180), marker).save(art)
        out = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else tmp
        out.mkdir(parents=True, exist_ok=True)
        binary = Path(sys.argv[1]).resolve()
        for role in ("shell", "switcher"):
            with smoke["client"](binary.with_name(f"wdeck-{role}"), role, tmp) as (sock, _):
                exercise(sock, role, art, out)
