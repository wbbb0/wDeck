"""Drive the real download manager with isolated pages and a private X display."""
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
send, read, key, xd = (smoke[k] for k in ("send", "read", "key", "xd"))


def page(revision, ids, tab=0, *, cursor="", done=40):
    base = smoke["quick_page"](revision, 0, 0, 0, "downloads", cursor)["Page"]
    template = dict(base["fields"][2], icon="", value="")
    fields = [
        dict(template, key=name, label=label, control="Action",
             footer=dict(nav=nav, emphasis="Normal", show_hint=False))
        for name, label, nav in [
            ("tab-prev", "上一页", "lb"), ("tab-next", "下一页", "rb"),
            ("downloads.add", "添加链接", "new"), ("downloads.more", "更多", "select"),
        ]
    ]
    for i in ids:
        label, state, detail, quick, total = [
            ("Northern Lights - " + "Soundtrack Edition " * 5 + ".zip", "下载中 · 8.2 MB/s",
             "410 MB / 1 GB · 剩余约 1 分钟", "暂停", 100),
            ("用户手册.pdf", "等待网络", "已下载 240 KB", "暂停", 0),
            ("海上之旅.7z", "需要处理", "空间不足 · 还需 2.1 GB", "处理", 100),
            ("地图更新包.zip", "已暂停", "512 MB / 1 GB", "继续", 100),
            ("演示视频.webm", "正在保存", "已下载 450 MB", "", 0),
        ][i % 5]
        if tab:
            label, state, detail, quick, total = f"资料包 {i}.zip", "已完成", "27 MB", "打开所在位置", 0
        fields.append(dict(template, key=f"task.{i}", label=label, value=state,
                           danger=not tab and i % 5 == 2, detail=detail, icon="file" if i == 1 else "package",
                           control={"Download": dict(done=done, total=total, quick=quick)}))
    return dict(base, title="下载管理", style="List", note="8.2 MB/s", fields=fields,
                steps=["下载中 64 · 需处理", "已完成 200"], tabs=True, step=tab,
                cursor_request=revision if cursor else 0)


def exercise(link, win, task, out):
    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def fence():
        smoke["browse_applied"](link)

    def expect(revision, name, value=""):
        smoke["expect_page_field"](link, revision, name, value)

    def click(x, y, button=1):
        xd("mousemove", *smoke["header_coordinates"](frame, (x, y)), "click", button)

    def show(p):
        send(link, {"Page": p})
        fence()

    def x_badge(image, y):
        # Only the focused pill has ink to the left of its centered action label.
        box = smoke["header_coordinates"](image, (775, y - 11, 802, y + 11))
        low, high = image.crop(box).convert("L").getextrema()
        return high - low > 100

    for light in (False, True):
        send(link, {"Theme": dict(light=light, reduced=True)})
        fence()
        frame = smoke["screenshot"](out, "list-light" if light else "list-dark")
        assert x_badge(frame, 158) and not x_badge(frame, 240)
        click(300, 158)
        expect(1, "task.0")
        click(789, 158)
        expect(1, "task.0", "quick")
        click(300, 240, 3)
        expect(1, "task.1", "menu")
        moved = smoke["screenshot"](out, "moved-light" if light else "moved-dark")
        assert not x_badge(moved, 158) and x_badge(moved, 240)
        click(535, 30)
        expect(1, "downloads.add")
        click(685, 30)
        expect(1, "downloads.more")
        nav("lt")
        fence()
    key("Down", "Return", "space", "shift+F10", "Menu")
    for action in ("", "quick", "menu"):
        expect(1, "task.1", action)
    expect(1, "downloads.add")
    nav("down", "x", "y", "a", "new", "select")
    for action in ("quick", "menu", ""):
        expect(1, "task.2", action)
    expect(1, "downloads.add")
    expect(1, "downloads.more")
    nav("lt", "up", "a", "right", "a", "down", "a")
    expect(1, "downloads.add")
    expect(1, "downloads.more")
    expect(1, "task.0")
    nav("down", "down", "down", "down", "x")
    fence()  # Saving has no quick action.
    nav("down", "down", "down", "down", "down", "down", "down", "a")
    expect(1, "task.11")
    show(page(1, range(64), done=72))
    nav("x")
    expect(1, "task.11", "quick")
    show(page(2, range(1, 64)))
    nav("a")
    expect(2, "task.11")
    show(page(3, [i for i in range(1, 64) if i != 11]))
    nav("y", "rb")
    expect(3, "task.12", "menu")
    expect(3, "tab-next")
    show(page(4, range(100, 300), 1))
    history = smoke["screenshot"](out, "history")
    assert x_badge(history, 158)
    # Switching from pause to locate changes the pill, never the footer.
    footer = (0, frame.height - smoke["header_coordinates"](frame, (42,))[0], *frame.size)
    assert not smoke["ImageChops"].difference(frame.crop(footer), history.crop(footer)).getbbox()
    click(789, 158)
    expect(4, "task.100", "quick")
    click(300, 90)
    expect(4, "step-0")
    nav("lb")
    expect(4, "tab-prev")
    show(page(5, range(64)))
    nav("a")
    expect(5, "task.12")
    detail = smoke["quick_page"](6, 0, 0, 0, "detail", "")["Page"]
    show(smoke["management_page"](dict(detail, style="List"), task, 2, "push"))
    send(link, {"ManagementBack": dict(revision=6)})
    assert read(link)["command"] == {"ManagementReturn": dict(revision=6, target=1)}
    show(smoke["management_page"](page(7, range(64)), task, 1, "back"))
    nav("a")
    expect(7, "task.12")
    show(page(8, range(64), cursor="task.0"))
    x, y = smoke["header_coordinates"](frame, (855, 158))
    with smoke["browser_press"](link, win, x, y):
        show(page(8, range(64), cursor="task.0", done=80))
    expect(8, "task.0", "quick")
    with smoke["browser_press"](link, win, x, y):
        show(page(9, range(1, 64)))
    fence()  # Rebinding the pressed row must not apply X to its replacement.
    click(350, 150, 5)
    time.sleep(.25)
    nav("a")
    command = read(link)["command"]["Field"]
    assert command["revision"] == 9 and int(command["key"].split(".")[1]) > 1, command
    nav("lt")
    fence()
    x, y = smoke["header_coordinates"](frame, (855, 400))
    xd("mousemove", x, y, "mousedown", 1, "mousemove", x, y - 240, "sleep", .15, "mouseup", 1)
    time.sleep(.35)
    fence()
    nav("a")
    command = read(link)["command"]["Field"]
    assert command["value"] == "" and int(command["key"].split(".")[1]) > 1, command
    show(dict(page(10, []), body="下载完成，请前往已完成查看", note="",
              steps=["下载中 0", "已完成 200"]))
    smoke["screenshot"](out, "empty")
    click(605, 30)
    expect(10, "downloads.add")
    click(720, 30)
    expect(10, "downloads.more")
    nav("x", "y")
    fence()
    nav("a", "right", "a", "b")
    expect(10, "downloads.add")
    expect(10, "downloads.more")
    assert read(link)["command"] == "Back"
    show(page(11, range(64)))
    nav("a")
    expect(11, "task.0")
    nav("down", "down")
    smoke["activate_client"](link, task, 2, active=False, visible=False)
    nav("a", "x", "y", "new", "select")
    fence()
    smoke["activate_client"](link, task, 3, page=page(11, range(64)))
    nav("x")
    expect(11, "task.2", "quick")
    send(link, {"SuspendPage": dict(revision=11)})
    nav("a", "x", "y", "new", "select", "rb")
    fence()
    send(link, {"RetireManagement": dict(task=task)})
    show(page(12, range(64)))
    nav("x", "a", "new", "select")
    fence()


def firefox(app, pages, out, light):
    theme = "light" if light else "dark"
    task = smoke["management_task"]()
    # Before the first handshake the only running tasks are wDeck's own.
    pages = pages.copy()
    tasks = page(1, range(64))
    for name in ("hint", "list"):
        fields = [f for f in pages[name]["fields"] if f.get("footer")]
        pages[name] = dict(pages[name], fields=fields + tasks["fields"][4:], steps=tasks["steps"])
    initial = dict(pages["hint"], revision=1)
    with smoke["client"](app, {"app": "downloads"}, out, task=task, page=initial) as (link, _):
        link.settimeout(5)
        send(link, {"Theme": dict(light=light, reduced=True)})

        def show(name, revision):
            send(link, {"Page": dict(pages[name], revision=revision)})
            smoke["browse_applied"](link)
            return smoke["screenshot"](out, f"firefox-{name}-{theme}")

        def nav(*buttons):
            for button in buttons:
                send(link, {"Navigate": button})

        def expect(revision, field, value=""):
            smoke["expect_page_field"](link, revision, field, value)

        nav("down")
        hinted = show("hint", 2)
        nav("select")
        expect(2, "downloads.more")
        regular = show("list", 3)
        # The one-time prompt shares the existing footer. No rows move.
        box = smoke["header_coordinates"](regular, (0, 0, 958, 461))
        assert not smoke["ImageChops"].difference(regular, hinted).crop(box).getbbox()
        assert smoke["ImageChops"].difference(regular, hinted).getbbox()
        nav("x")
        expect(3, "task.1", "quick")
        show("more", 4)
        key("Down", "Down", "Return")
        expect(4, "hide-install-hint")
        nav("up", "a")
        expect(4, "browser")
        waiting = show("waiting", 5)
        xd("mousemove", *smoke["header_coordinates"](waiting, (250, 155)), "click", 1)
        expect(5, "install")
        nav("down")
        show("outdated", 6)
        nav("a")
        expect(6, "open")
        key("Down", "Return")
        expect(6, "check")
        show("settings", 7)
        nav("a", "b")
        expect(7, "check")
        assert read(link)["command"] == "Back"


def switcher(link, out):
    action = {"Internal": dict(label="关闭")}
    card = dict(id=smoke["management_task"](), title="下载管理", subtitle="", art="",
                foreground=True, attention=False, close=action)

    def nav(*buttons):
        for button in buttons:
            send(link, {"Navigate": button})

    def tasks(n):
        note = f"下载管理 · {n} 项下载将暂停" if n else ""
        send(link, {"Tasks": [dict(card, close_note=note)]})
        smoke["browse_applied"](link)

    def closed():
        assert read(link)["command"] == {"Close": dict(id=card["id"], action=action)}
        smoke["browse_applied"](link)

    send(link, {"Theme": dict(light=False, reduced=True)})
    tasks(3)
    nav("x")
    smoke["browse_applied"](link)
    time.sleep(.25)
    first = smoke["screenshot"](out, "pause-three")
    tasks(1)
    second = smoke["screenshot"](out, "pause-one")
    diff = smoke["ImageChops"].difference(first, second).getbbox()
    assert diff and diff[2] - diff[0] < first.width / 8, diff
    nav("b")
    smoke["browse_applied"](link)
    nav("x", "right")
    smoke["browse_applied"](link)
    time.sleep(.5)  # The original confirmation guard must expire only once.
    tasks(0)
    nav("a")
    closed()
    tasks(2)
    time.sleep(.5)
    nav("x", "y")
    closed()
    nav("x")
    smoke["browse_applied"](link)
    send(link, {"Tasks": [dict(card, id=smoke["management_task"]())]})
    nav("y")
    smoke["browse_applied"](link)


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    destination = Path(sys.argv[2]).resolve()
    destination.mkdir(parents=True, exist_ok=True)
    app = Path(sys.argv[1]).resolve()
    if len(sys.argv) > 3:
        pages = json.loads(Path(sys.argv[3]).read_bytes())
        for light in (False, True):
            firefox(app, pages, destination, light)
    owner = smoke["management_task"]()
    with tempfile.TemporaryDirectory() as directory:
        with smoke["client"](app, {"app": "downloads"}, Path(directory), task=owner,
                             page=page(1, range(64))) as (sock, window):
            exercise(sock, window, owner, destination)
        with smoke["client"](app.with_name("wdeck-switcher"), "switcher", Path(directory)) as (sock, _):
            switcher(sock, destination)
