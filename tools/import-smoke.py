#!/usr/bin/env python3
"""Exercise the real importer over private IPC on a network-isolated X server."""
import argparse
import importlib.util
from pathlib import Path
import tempfile
import time

from PIL import ImageGrab

spec = importlib.util.spec_from_file_location("controls", Path(__file__).with_name("controls-smoke.py"))
controls = importlib.util.module_from_spec(spec)
spec.loader.exec_module(controls)
smoke = controls.smoke
navigate, ping = controls.navigate, controls.ping
show, expect_field = controls.show, controls.expect_field


def field(key, label, control="Action", **kwargs):
    return dict(dict(key=key, label=label, control=control, value="", detail="", icon="",
                     disabled=False, primary=False), **kwargs)


def footer(key, label, nav):
    return field(key, label, footer=dict(nav=nav, emphasis="Primary" if nav == "y" else "Normal",
                                         show_hint=nav not in ("lb", "rb")))


def exercise_task_switch(link):
    # Both pickers share a window. Returning to one must restore its own
    # listing and cursor, without issuing a new Pick or selecting in the other.
    def activate(gen, name):
        task = f"import:{name}"
        smoke.send(link, {"Activation": dict(generation=gen, active=True, visible=True, task=task)})
        page = smoke.quick_page(gen, 42, 40, 0, task + "/source", "")["Page"]
        page.update(title="导入", style="List")
        smoke.send(link, {"Page": page})
        ping(link, gen)

    listings = {}
    for gen, name in [(2, "a"), (3, "b")]:
        activate(gen, name)
        path = "/" + name
        smoke.send(link, {"Pick": dict(purpose="Entry", path=path)})
        request = smoke.read(link)["command"]["Browse"]
        assert request["path"] == path, request
        listings[name] = request
        entries = [dict(path=item, name=item, directory=False, size=None, detail="", icon="")
                   for item in ("one.exe", "two.exe")]
        smoke.browse_reply(link, request, entries, parent=path)
        smoke.browse_applied(link)
        if name == "a":
            navigate(link, "down")

    for gen in range(4, 15):
        activate(gen, "ab"[gen % 2])
    for gen, name, row in [(14, "a", 1), (15, "b", 0)]:
        if gen == 15:
            activate(gen, "b")
        navigate(link, "a")
        smoke.send(link, {"Ping": 100 + gen})
        controls.expect(link, smoke.local_selection(listings[name], "Entry", row))
        controls.expect(link, {"Pong": 100 + gen})
        smoke.send(link, {"ImportPickerClosed": dict(task="import:" + name)})
    print("Independent importer pickers and selection after ten task switches passed")


def exercise_task_drafts(link):
    def activate(gen, name, *, secret=False, page=True):
        task = f"import:{name}"
        smoke.send(link, {"Activation": dict(generation=gen, active=True, visible=True, task=task)})
        if page:
            data = smoke.quick_page(gen, 0, 0, 0, task + "/text", "")["Page"]
            text = {"Text": dict(secret=secret, limit=64)}
            rows = [field("name", "名称", text, keep_edit=True)]
            rows += [field(f"line-{i}", f"第 {i} 行") for i in range(40)]
            data.update(title="导入", style="List", fields=rows)
            smoke.send(link, {"Page": data})
        ping(link, gen)

    for gen, name in [(20, "a"), (21, "b")]:
        activate(gen, name)
        navigate(link, "a")
        ping(link, 100 + gen)
        smoke.xd("type", "Draft" + name)
        ping(link, 200 + gen)

    # A covered base may change twice before either page has arrived.
    activate(22, "a", page=False)
    navigate(link, "y")
    ping(link, 222)
    activate(23, "b")
    smoke.key("Return")
    expect_field(link, 23, "name", "Draftb")
    for _ in range(30):
        navigate(link, "down")
    ping(link, 223)
    activate(24, "a")
    smoke.key("Return")
    expect_field(link, 24, "name", "Drafta")
    activate(25, "b")
    smoke.send(link, {"ImportClosed": dict(task="import:a")})
    navigate(link, "a")
    expect_field(link, 25, "line-29", "")

    # Attach an existing workflow after its view closed. Its old draft must
    # be gone, and the still-open task must keep its own selection.
    activate(26, "a", secret=True)
    navigate(link, "a")
    ping(link, 226)
    smoke.xd("type", "fixture")
    activate(27, "b")
    navigate(link, "a")
    expect_field(link, 27, "line-29", "")
    activate(28, "a", secret=True)
    navigate(link, "down")
    navigate(link, "a")
    expect_field(link, 28, "line-0", "")
    print("Task-local text, fresh permits, long-list focus, close and secret retirement passed")


def exercise_late_listing(link):
    def pick(gen, name):
        task = "import:" + name
        smoke.send(link, {"Activation": dict(generation=gen, active=True, visible=True, task=task)})
        page = smoke.quick_page(gen, 0, 0, 0, task + "/pick", "")["Page"]
        page.update(style="List", title="导入")
        smoke.send(link, {"Page": page})
        smoke.send(link, {"Pick": dict(purpose="Entry", path="/" + name)})
        return smoke.read(link)["command"]["Browse"]

    a = pick(30, "a")
    b = pick(31, "b")
    smoke.browse_reply(link, b, [dict(path="B.exe", name="B.exe", directory=False,
                                     size=None, detail="", icon="")], parent="/b")
    smoke.browse_reply(link, a, [dict(path="A.exe", name="A.exe", directory=False,
                                     size=None, detail="", icon="")], parent="/a")
    smoke.browse_applied(link)
    smoke.send(link, {"ImportPickerClosed": dict(task="import:a")})
    navigate(link, "a")
    controls.expect(link, smoke.local_selection(b, "Entry", 0))
    smoke.send(link, {"ImportPickerClosed": dict(task="import:b")})
    smoke.send(link, {"Activation": dict(generation=32, active=True, visible=True, task="import:a")})
    data = smoke.quick_page(32, 0, 0, 0, "import:a/review", "")["Page"]
    data.update(style="List", fields=[field("review", "核对")])
    smoke.send(link, {"Page": data})
    navigate(link, "a")
    expect_field(link, 32, "review", "")
    print("Reversed directory replies and task-specific picker revocation passed")


def exercise(link, directory, output):
    pictures = smoke.fixtures(directory)
    header = dict(task="import-a", phase="下载中", step=2, details=True, speed=32 << 20,
                  done=68 << 25, total=100 << 25)
    tabs = ["资料搜索", "文字资料", "图片素材", "入库预览"]
    text = {"Text": dict(secret=False, limit=128)}
    actions = [footer("prev", "上一页", "lb"), footer("next", "下一页", "rb"),
               footer("cancel", "取消导入", "select"), footer("back", "返回", "b"),
               footer("review", "核对入库", "y")]

    def editor(tab, revision, fields, **kwargs):
        data = smoke.quick_page(revision, 0, 0, 0, f"editor/import-a/{tab}", "")["Page"]
        data.update(title="导入", style="Wizard", tabs=True, metadata_editor=True, steps=tabs, step=tab,
                    fields=fields + actions, **kwargs)
        data["import"] = header
        return data

    frame = ImageGrab.grab()
    unit = min(frame.width / 960, frame.height / 536)
    width = frame.width / unit
    native = lambda *values: tuple(round(value * unit) for value in values)

    def pointer(x, y, *args):
        smoke.xd("mousemove", *native(x, y), *args)
        time.sleep(.1)

    def shot(name):
        return smoke.screenshot(output, name)

    def body(img):
        return img.crop((0, round(61 * unit), frame.width, frame.height - round(56 * unit))).tobytes()

    def heading(img):
        return img.crop((0, 0, frame.width, round(114 * unit))).tobytes()

    sources = [field(f"source-{i}", name, primary=i == 0, value="✓" if i == 0 else "")
               for i, name in enumerate(["Bangumi", "Steam", "IGDB", "VNDB", "本地文件"])]
    results = [field("search", "搜索", primary=True),
               field("status", "Bangumi", "Read", value="当前来源请求失败，检查连接后可重试", disabled=True)]
    results += [field(f"result-{i}", f"星海漫游 {i + 1}", detail="2026 · PC / Switch 2")
                for i in range(8)]
    search = editor(0, 39, [field("query", "游戏名或编号", text, value="星海漫游"), *sources, *results],
                    sources=len(sources))
    show(link, search)
    first = shot("search")
    # The transfer must not take the error's slot or redraw the result list.
    smoke.send(link, {"ImportProgress": dict(header, task="another", done=1)})
    ping(link, 401)
    assert heading(shot("stale")) == heading(first)
    smoke.send(link, {"ImportProgress": dict(header, done=80 << 25)})
    ping(link, 402)
    changed = shot("transfer")
    assert heading(first) != heading(changed) and body(first) == body(changed)
    navigate(link, "down")
    navigate(link, "right")
    navigate(link, "a")
    expect_field(link, 39, "search", "")
    navigate(link, "left")
    navigate(link, "down")
    expect_field(link, 39, "source-1", "")
    pointer(100, 306, "click", 1)
    expect_field(link, 39, "source-2", "")
    navigate(link, "rb")
    expect_field(link, 39, "next", "")
    print("Source rail, independent transfer progress and stale task guard passed")

    category = {"Choice": dict(items=["ADV", "RPG", "ACT"], index=1)}
    fields = [field("title", "游戏名称", text, candidate_text=True, value="星海漫游", details="title-values", keep_edit=True,
                    default_value="旧标题", detail="本地文件"),
              field("category", "分类", category, inline=True, keep_edit=True),
              field("maker", "制作组", text, candidate_text=True, keep_edit=True),
              field("date", "发行日期", text, candidate_text=True, inline=True, keep_edit=True),
              field("alias", "别名", text, candidate_text=True, value="Stellar Tide", keep_edit=True)]
    basic = editor(1, 41, fields)
    show(link, dict(basic, revision=40))
    shot("text")
    navigate(link, "a")
    expect_field(link, 40, "title-values", "")
    smoke.key("Return")
    expect_field(link, 40, "title-values", "")
    pointer(150, 175, "click", 1)
    expect_field(link, 40, "title-values", "")
    navigate(link, "x")
    navigate(link, "lt")
    smoke.send(link, {"ImportProgress": dict(header, done=85 << 25)})
    ping(link, 403)
    navigate(link, "y")
    expect_field(link, 40, "title", "星海漫游")
    smoke.key("space")
    smoke.xd("type", "New title")
    show(link, basic)
    smoke.key("Return")
    expect_field(link, 41, "title", "New title")
    # A stale replay must not replace the latest editing grant.
    show(link, dict(basic, revision=40))
    pointer(150, 175, "click", 3)
    smoke.key("Return")
    expect_field(link, 41, "title", "星海漫游")
    pointer(width / 2 - 32, 175, "click", 1)
    smoke.key("End")
    smoke.xd("type", "!")
    smoke.key("Return")
    expect_field(link, 41, "title", "星海漫游!")
    pointer(121, frame.height / unit - 26, "click", 1)
    smoke.key("Return")
    expect_field(link, 41, "title", "星海漫游")
    navigate(link, "right")
    shot("category-focus")
    navigate(link, "x")
    ping(link, 404)
    navigate(link, "a")
    time.sleep(.25)
    shot("category")
    # The dropdown still owns LT and Select.
    navigate(link, "select")
    navigate(link, "lt")
    navigate(link, "down")
    navigate(link, "a")
    expect_field(link, 41, "category", "1")
    navigate(link, "select")
    expect_field(link, 41, "cancel", "")
    navigate(link, "left")
    navigate(link, "down")
    for nav in ("a", "x"):
        navigate(link, nav)
        navigate(link, "y")
        expect_field(link, 41, "maker", "")
    navigate(link, "up")
    print("A selects, X edits, pencil and footer targets, revision refresh and dropdown priority passed")

    # A held click cannot straddle entry to and exit from the progress sheet.
    pointer(150, 175, "mousedown", 1)
    navigate(link, "lt")
    ping(link, 410)
    progress = shot("detail")
    # Each statistic has a distinct label on the left and value on the right.
    panel_top = (frame.height / unit - 54 - 300) / 2
    for row in range(5):
        y = panel_top + 115 + row * 34
        for dx in (-211, 115):
            rect = native(width / 2 + dx, y, width / 2 + dx + 96, y + 28)
            assert progress.crop(rect).convert("L").getextrema()[1] >= 125, (row, dx)
    for nav in ("a", "x", "y", "lb", "rb", "select", "rt", "lt", "down"):
        navigate(link, nav)
    navigate(link, "b")
    ping(link, 411)
    smoke.xd("mouseup", 1)
    navigate(link, "a")
    expect_field(link, 41, "title-values", "")
    pointer(75, 30, "click", 1)
    pointer(60, 145, "click", 1)
    pointer(90, 170, "click", 4)
    navigate(link, "y")
    ping(link, 412)
    smoke.send(link, {"ImportProgress": dict(header, done=93 << 25)})
    ping(link, 413)
    assert body(shot("detail-updated")) != body(progress)
    # A retry can reuse one file and reread another. Both counts and the
    # explanation must be visible without disturbing the editor underneath.
    active = dict(header, done=93 << 25, download={"Active": dict(
        retained=25 << 25, downloaded=68 << 25, restarted="Local")})
    smoke.send(link, {"ImportProgress": active})
    ping(link, 415)
    resumed = shot("detail-resumed")
    expanded = (frame.height / unit - 54 - 400) / 2
    for row in (5, 6):
        y = expanded + 115 + row * 34
        for dx in (-211, 115):
            rect = native(width / 2 + dx, y, width / 2 + dx + 96, y + 28)
            assert resumed.crop(rect).convert("L").getextrema()[1] >= 125, (row, dx)
    def explanation(img, top, rows):
        y = top + 115 + rows * 34
        rect = native(width / 2 - 211, y, width / 2 + 150, y + 26)
        return img.crop(rect).convert("L").getextrema()[1] >= 110
    assert explanation(resumed, expanded, 7)
    smoke.send(link, {"ImportProgress": dict(header, phase="等待处理", done=None, speed=None,
                                               download={"PendingCheck": {"durable": 25 << 25}})})
    ping(link, 416)
    pending = shot("detail-pending")
    assert explanation(pending, (frame.height / unit - 54 - 230) / 2, 2)
    smoke.send(link, {"ImportProgress": dict(active, task="another")})
    ping(link, 417)
    assert body(shot("detail-stale")) == body(pending)
    # A background transition is projected only after B, without auto-closing
    # or forwarding that B to the new confirmation.
    failure = dict(basic, id="error", style="Confirm", revision=42, tabs=False, steps=[],
                   fields=[footer("dismiss", "关闭", "b"), footer("retry", "重试", "y")],
                   title="来源断开", cursor="dismiss")
    failure["import"] = dict(header, phase="等待处理", total=None, speed=None)
    show(link, failure)
    navigate(link, "y")
    ping(link, 414)
    smoke.key("Escape")
    navigate(link, "y")
    expect_field(link, 42, "retry", "")
    show(link, dict(basic, revision=43))
    smoke.key("Prior")
    pointer(40, frame.height / unit - 26, "click", 1)
    navigate(link, "y")
    expect_field(link, 43, "review", "")
    print("Exclusive LT details, held-pointer guard, deferred page and B/Escape footer passed")

    cards = [field(f"pic-{i}", f"素材 {i + 1}", {"Image": pictures[i % len(pictures)]["art"]["hero"]},
                   detail="Steam · 卡片" if i == 0 else "Steam", value="720 × 420", primary=i == 0)
             for i in range(24)]
    gallery = editor(2, 44, [*cards, field("local-art", "选择本地图片")])
    show(link, gallery)
    time.sleep(.3)
    top = shot("art")
    for _ in range(5):
        navigate(link, "down")
    ping(link, 441)
    time.sleep(.25)
    bottom = shot("scrolled")
    assert heading(top) == heading(bottom) and body(top) != body(bottom)
    navigate(link, "a")
    expect_field(link, 44, "pic-20", "")
    pointer(width / 2 + 222, 88, "click", 1)
    expect_field(link, 44, "step-3", "")
    print("Fixed editor tabs, virtualized gallery and pointer switching passed")

    preview = dict(title="星海漫游", platform="Switch 2", art=pictures[0]["art"])
    notes = [field(f"value-{i}", label, "Read", value=value, disabled=True)
             for i, (label, value) in enumerate([
                 ("游戏名称", "星海漫游"), ("游戏分类", "RPG"),
                 ("发行日期", "2026"), ("别名", "Stellar Tide"), ("平台", "Switch 2"),
                 ("运行器", "Banana Native"), ("关联来源", "Bangumi · 123"),
                 ("多语言别名", "星海漫游 · Stellar Tide " * 12),
                 ("作品编号", "123"), ("卡片图片", "Steam · 720 × 420"),
                 ("背景图片", "本地 · 720 × 420"), ("启动入口", "Game.nup")])]
    notes += [field("path-0", "安装位置", "Path", disabled=True, detail="/example/星海漫游/",
                    value="很长的文件夹/" * 3),
              field("path-1", "续", "Path", disabled=True, detail="更多目录/", value="Game.nup")]
    preview_page = editor(3, 45, [*notes, field("entry", "更换启动文件")], recent=preview)
    show(link, preview_page)
    time.sleep(.35)
    preview_top = shot("preview")
    pointer(100, 300, "click", 1)
    navigate(link, "a")
    navigate(link, "select")
    ping(link, 451)
    navigate(link, "b")
    for _ in range(len(notes)):
        navigate(link, "down")
    ping(link, 452)
    time.sleep(.25)
    preview_end = shot("preview-scrolled")
    if frame.width >= frame.height:
        left = native(40, 134, 455, 419)
        assert preview_top.crop(left).tobytes() == preview_end.crop(left).tobytes()
    navigate(link, "a")
    expect_field(link, 45, "entry", "")
    navigate(link, "up")
    navigate(link, "a")
    ping(link, 453)
    time.sleep(.25)
    shot("preview-path")
    navigate(link, "b")
    navigate(link, "lb")
    expect_field(link, 45, "prev", "")
    show(link, dict(gallery, revision=46))
    navigate(link, "a")
    expect_field(link, 46, "pic-20", "")
    smoke.send(link, {"Theme": {"light": True}})
    show(link, dict(preview_page, revision=47))
    shot("preview-light")
    print("Inert library preview, local reader and per-tab focus restoration passed")

    def confirm(revision, accepted):
        toggle = field("platform-confirm", "确认这是 Switch 2 游戏", {"Toggle": accepted},
                       detail="NUP 容器不区分平台")
        rows = [field("origin-0", "来源", "Path", detail="/sample/Game.nup", disabled=True),
                field("final-name", "游戏名", "Read", value="星海漫游", disabled=True),
                toggle, *notes[1:], dict(footer("confirm", "确认入库", "y"), disabled=not accepted),
                footer("back", "返回修改", "b")]
        data = dict(failure, id="import-a/Confirm", title="核对游戏信息", revision=revision,
                    fields=rows, primary="confirm", cursor="final-name", note="复制到库，保留原目录")
        data["import"] = dict(header, phase="等待确认", step=3, done=100 << 25, speed=None)
        return data

    show(link, confirm(48, False))
    shot("platform")
    navigate(link, "select")
    navigate(link, "y")
    ping(link, 481)
    navigate(link, "down")
    navigate(link, "a")
    expect_field(link, 48, "platform-confirm", "true")
    show(link, confirm(49, True))
    shot("platform-checked")
    # A refresh must leave focus on the switch. It can be toggled off again.
    navigate(link, "a")
    expect_field(link, 49, "platform-confirm", "false")
    show(link, confirm(50, False))
    navigate(link, "y")
    ping(link, 501)
    pointer(width / 2 + 174, 251, "click", 1)
    expect_field(link, 50, "platform-confirm", "true")
    show(link, confirm(51, True))
    for _ in range(len(notes) - 1):
        navigate(link, "down")
    ping(link, 510)
    time.sleep(.25)
    shot("platform-last")
    navigate(link, "down")
    navigate(link, "right")
    ping(link, 511)
    time.sleep(.25)
    shot("platform-end")
    navigate(link, "a")
    expect_field(link, 51, "confirm", "")
    navigate(link, "b")
    expect_field(link, 51, "back", "")
    print("Explicit platform confirmation, disable/re-enable, focus and scrolling passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        with smoke.client(args.app.resolve(), "import", Path(tmp)) as (sock, _):
            sock.settimeout(5)
            exercise_task_switch(sock)
            exercise_task_drafts(sock)
            exercise_late_listing(sock)
        with smoke.client(args.app.resolve(), "import", Path(tmp)) as (sock, _):
            sock.settimeout(5)
            exercise(sock, Path(tmp), args.out)
