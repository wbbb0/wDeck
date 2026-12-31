"""WD_ISOLATED=1 xvfb-run -a python3 -B apps/home/tests/curve.py target/debug/wdeck-home"""
import os
from pathlib import Path
import runpy
import sys
import tempfile
import time

smoke = runpy.run_path(str(Path(__file__).resolve().parents[3] / "tools/ui-smoke.py"))
read, send = (smoke[k] for k in ("read", "send"))


def page(revision, boost=False):
    fixture = smoke["quick_page"](revision, 0, 0, 0, "editor", "")["Page"]
    row = dict(fixture["fields"][2], value="", icon="")
    axis = dict(min=20, max=100, step=1, unit="°C")
    graph = dict(x=axis, y=dict(axis, min=0, unit="%"), minimum=8, gap=3, monotone=True,
                 baseline=True, band=4, points=[[42, 16], [55, 24], [65, 40], [80, 70]],
                 limits=[[25, 65], [30, 70], [35, 80], [40, 88]],
                 lower_bound=[[75, 36], [80, 48], [85, 70], [90, 95]])
    labels = ["实时"] + [f"{n}°C" for n in range(20, 101, 5)]
    rows = [dict(row, key="shape", label="曲线", control={"Curve": graph}),
            dict(row, key="input", label="模拟温度", range_edit={"Preview": labels},
                 control={"Range": dict(min=0, max=17, step=1, value=0)}),
            dict(row, key="stop", label="低温停转", control={"Toggle": True}),
            dict(row, key="gap", label="滞回区间", range_edit="Band", range_format="Celsius",
                 control={"Range": dict(min=0, max=5, step=1, value=4)}),
            dict(row, key="boost", label="起转增压", control={"Toggle": boost}),
            dict(row, key="strength", label="增压强度", disabled=not boost, range_edit="Deferred",
                 range_format="Percent", control={"Range": dict(min=20, max=100, step=5, value=50)}),
            dict(row, key="duration", label="增压时长", disabled=not boost, range_edit="Deferred",
                 range_format="Seconds", control={"Range": dict(min=200, max=3000, step=100, value=1000)})]
    for key, title in (("rise", "升速响应"), ("fall", "降速响应")):
        rows.append(dict(row, key=key, label=title,
                         control={"Choice": dict(items=["缓慢", "标准", "快速"], index=1)}))
    for nav, title in (("x", "恢复默认"), ("y", "保存当前"), ("b", "返回")):
        rows.append(dict(row, key=nav, label=title, control="Action",
                         footer=dict(nav=nav, emphasis="Normal")))
    return dict(fixture, title="风扇曲线", note="42°C 停转 · 46°C 起转", style="List",
                primary_fields=["shape", "input"], fields=rows, tabs=True,
                steps=["节能", "均衡", "性能"], step=1,
                settings_navigation=dict(route="fan_curve", movement="replay"))


def exercise(link, tmp, task):
    def command():
        return read(link)["command"]

    def nav(*keys):
        for key in keys:
            send(link, {"Navigate": key})

    def fence():
        send(link, {"Ping": 23})
        assert command() == {"Pong": 23}

    def preview(serial, reset=False):
        send(link, {"Preview": dict(revision=1, serial=serial, active=1, reset=reset,
                                   marker=None if reset else [63, 37], text="实际 42°C · 输出 24%")})

    preview(0)
    fence()
    frame = smoke["screenshot"](tmp, "curve")
    first_point = (292, 398)
    second_point = (381, 387)

    def ring(image, point):
        x, y = point
        # Probe above the disc, clear of the line and the number.
        return any(g > 210 and b < 140 for _, g, b in
                   (image.getpixel((x, y - dy)) for dy in range(21, 25)))

    if frame.size == (1280, 720):
        assert ring(frame, first_point) and not ring(frame, second_point)
    nav("right", "a")
    if frame.size == (1280, 720):
        editing = smoke["screenshot"](tmp, "editing")
        assert ring(editing, second_point) and not ring(editing, first_point)
        x, y = second_point
        assert min(editing.getpixel((x - 10, y))) > 225
    nav("up")
    initial = command()["Preview"]
    assert initial["phase"] == "Update" and initial["value"] == "1,55,25", initial
    preview(initial["serial"])
    nav("x", "y", "rb", "right", "b")
    end = command()["Preview"]
    if end["phase"] == "Update":
        end = command()["Preview"]
    assert end["phase"] == "End" and end["value"] == "1,56,25", end
    assert command() == {"Field": dict(key="shape", value=end["value"], revision=1)}
    nav("right", "x", "y", "b")
    fence()
    send(link, {"Page": page(2)})
    nav("down", "down", "a", "right", "b")
    for phase in ("Update", "End"):
        data = command()["Preview"]
        assert data["phase"] == phase and data["key"] == "input" and data["value"] == "1", data
    fence()
    nav("right", "down", "a", "left")
    assert command()["Preview"]["value"] == "3"
    send(link, {"Preview": dict(revision=2, serial=3, active=1, reset=True, marker=None, text="")})
    nav("y")
    assert command() == {"Field": dict(key="y", value="", revision=2)}
    fence()

    # Move a real X11 pointer twice. The handle moves under the captured
    # contact between events, and a status reply must not interrupt it.
    if frame.size == (1280, 720):
        send(link, {"Page": page(3)})
        fence()
        xd = smoke["xd"]
        xd("mousemove", *second_point, "click", 1)
        fence()
        xd("mousemove", *first_point, "mousedown", 1, "mousemove", 310, 393)
        first = command()["Preview"]
        assert first["phase"] == "Update" and first["key"] == "shape", first
        send(link, {"Preview": dict(revision=3, serial=first["serial"], active=0,
                                    reset=False, marker=[50, 20], text="试听")})
        fence()
        xd("mousemove", 339, 391, "mouseup", 1)
        end = command()["Preview"]
        if end["phase"] == "Update":
            end = command()["Preview"]
        assert end["phase"] == "End" and end["value"].startswith("0,49,"), end
        assert command() == {"Field": dict(key="shape", value=end["value"], revision=3)}
        fence()

    # Lose the input generation between submitting a draft and receiving
    # its answer. The session drops the stale Field and replays the same grant.
    draft = dict(page(4), cursor="shape", cursor_request=42)
    send(link, {"Page": draft})
    if frame.size == (1280, 720):
        assert command()["Preview"]["phase"] == "Cancel"
    fence()
    nav("a", "up", "a")
    assert command()["Preview"]["phase"] == "Update"
    assert command()["Preview"]["phase"] == "End"
    assert command()["Field"]["revision"] == 4
    smoke["activate_client"](link, task, 2, active=False)
    cancel = command()["Preview"]
    assert cancel["phase"] == "Cancel"
    smoke["activate_client"](link, task, 3, page=draft)
    nav("b", "a", "right", "b", "y")
    send(link, {"Ping": 24})
    actual = command()
    assert actual == {"Field": dict(key="b", revision=4, value="")}, actual
    assert command() == {"Pong": 24}
    send(link, {"SettingsBack": dict(revision=4)})
    assert "SettingsReturn" in command()
    send(link, {"SettingsBack": dict(revision=4)})
    fence()

    # A normal toggle starts an audition without an explicit Preview command.
    toggle = dict(page(5), cursor="stop", cursor_request=43)
    send(link, {"Page": toggle})
    nav("a")
    assert command() == {"Field": dict(key="stop", revision=5, value="false")}
    smoke["activate_client"](link, task, 4, active=False)
    cancel = command()["Preview"]
    assert cancel["phase"] == "Cancel" and not cancel["key"], cancel
    smoke["activate_client"](link, task, 5, page=toggle)
    nav("a")
    assert command() == {"Field": dict(key="stop", revision=5, value="false")}
    send(link, {"Page": toggle})
    nav("down", "a", "right")
    assert command()["Preview"]["value"] == "5"
    # Service-initiated return cannot remain blocked behind local adjustment.
    send(link, {"SettingsBack": dict(revision=5)})
    assert "SettingsReturn" in command()
    fence()

    # A discard confirmation sends the return handshake from the dialog.
    modal = dict(page(6), id="discard", style="Confirm", tabs=False, steps=[], step=0,
                 cursor="cancel", primary_fields=[], settings_navigation=None)
    menu = modal["fields"]
    modal["fields"] = [dict(menu[-1], key="cancel"), dict(menu[-2], key="discard")]
    modal["fields"][1]["footer"]["emphasis"] = "Warning"
    send(link, {"Page": modal})
    fence()
    # Let the shared confirmation guard expire after the previous Y press.
    time.sleep(0.5)
    nav("y")
    assert command() == {"Field": dict(key="discard", revision=6, value="")}
    send(link, {"SettingsBack": dict(revision=6)})
    assert "SettingsReturn" in command()
    fence()

    # The taller parameter column scrolls independently. Skip the unavailable
    # strength, then enable it and return to the selected chart point.
    send(link, {"Theme": dict(reduced=True)})
    send(link, {"Page": dict(page(7), cursor="boost", cursor_request=44)})
    nav("down", "up")
    if frame.size == (1280, 720):
        # The previous dialog covers the sampled sliders. Wait for a painted
        # frame, preserving the selection produced by the navigation above.
        for generation, light in enumerate((True, False), 6):
            send(link, {"Theme": dict(light=light, reduced=True)})
            smoke["activate_client"](link, task, generation)
            disabled = smoke["screenshot"](tmp, "disabled")
            for x, y in ((820, 457), (940, 457), (820, 540), (902, 540)):
                color = disabled.getpixel((x, y))
                assert max(color) == min(color) and 90 < color[0] < 165, color
            assert disabled.getpixel((820, 292))[1] > 210  # enabled hysteresis
        xd("mousemove", 940, 457, "click", 1)
        xd("mousedown", 1, "mousemove", 1080, 457, "mouseup", 1)
        fence()
    nav("a")
    assert command() == {"Field": dict(key="boost", revision=7, value="true")}
    send(link, {"Page": page(8, boost=True)})
    if frame.size == (1280, 720):
        enabled = smoke["screenshot"](tmp, "enabled")
        for x, y in ((820, 457), (940, 457), (820, 540), (902, 540)):
            assert enabled.getpixel((x, y)) == enabled.getpixel((820, 292))
    nav("down", "a", "right", "b")
    for phase in ("Update", "End"):
        data = command()["Preview"]
        assert (data["phase"], data["key"], data["value"]) == (phase, "strength", "55"), data
    assert command() == {"Field": dict(key="strength", revision=8, value="55")}
    send(link, {"Page": page(9, boost=True)})
    nav("down", "down", "down", "left", "a", "up", "a")
    assert command()["Preview"]["phase"] == "Update"
    assert command()["Preview"]["phase"] == "End"
    assert command()["Field"]["key"] == "shape"
    fence()

    if frame.size == (1280, 720):
        # All four requested points sit one degree apart at zero. The
        # protected output must still be visible above the numbered line.
        for i, pos in enumerate(((292, 421), (299, 400), (306, 379), (313, 421))):
            revision = 10 + i
            draft = page(revision)
            graph = draft["fields"][0]["control"]["Curve"]
            graph.update(linked=True, gap=1, minimum=16, limits=[[20, 47]] + [[20, 100]] * 3,
                         points=[[42 + n, 0] for n in range(4)])
            send(link, {"Page": draft})
            send(link, {"Theme": dict(light=bool(i % 2), reduced=True)})
            fence()
            xd("mousemove", *pos, "click", 1)
            image = smoke["screenshot"](tmp, f"dense-{i}")
            r, g, _ = image.getpixel((455, 398))
            assert r > g  # protected output
            r, g, _ = image.getpixel((455, 421))
            assert g > r  # request
            nav("a", "right", "a")
            value = f"{i},{43 + i},0"
            for phase in ("Update", "End"):
                data = command()["Preview"]
                assert (data["phase"], data["value"]) == (phase, value), data
            assert command() == {"Field": dict(key="shape", revision=revision, value=value)}
            fence()

        def endpoint(revision, value, phases=("Update", "End")):
            for phase in phases:
                data = command()["Preview"]
                assert (data["phase"], data["value"]) == (phase, value), data
            assert command() == {"Field": dict(key="shape", value=value, revision=revision)}
            fence()

        # The last point has a fixed temperature. Clicking its disabled
        # horizontal control or dragging sideways cannot emit a preview.
        draft = page(14)
        graph = draft["fields"][0]["control"]["Curve"]
        graph.update(linked=True, gap=1, minimum=16, lower_bound=[],
                     points=[[42, 16], [55, 24], [65, 40], [90, 80], [95, 100]],
                     limits=[[20, 47]] + [[20, 94]] * 3 + [[95, 95]],
                     y_limits=[[0, 100]] * 4 + [[80, 100]])
        send(link, {"Page": draft})
        send(link, {"Theme": dict(light=False, reduced=True)})
        fence()
        xd("mousemove", 656, 278, "click", 1)
        assert ring(smoke["screenshot"](tmp, "fixed"), (656, 278))
        xd("mousedown", 1, "mousemove", 520, 278, "mouseup", 1)
        xd("mousemove", 79, 512, "click", 1)
        nav("a", "left", "right")
        fence()
        nav("down", "a")
        endpoint(14, "4,95,99")

        send(link, {"Page": dict(draft, revision=15)})
        fence()
        xd("mousemove", 656, 278, "mousedown", 1, "mousemove", 470, 410, "mouseup", 1)
        endpoint(15, "4,95,80")

        # A fully fixed prefix retains its line but no selectable handles.
        # The sole endpoint and simulation row share the width of the form.
        points = [[44, 13], [53, 19], [60, 22], [70, 25], [75, 31],
                  [78, 41], [84, 60], [90, 80], [95, 93]]
        graph.update(minimum=13, baseline=False, band=0, points=points,
                     limits=[[x, x] for x, _ in points],
                     y_limits=[[y, y] for _, y in points[:-1]] + [[80, 100]])
        draft.update(revision=16, note="", fields=draft["fields"][:2] + draft["fields"][-3:])
        send(link, {"Page": draft})
        send(link, {"Theme": dict(light=True, reduced=True)})
        fence()
        xd("mousemove", 860, 366, "click", 1)
        xd("mousemove", 79, 512, "click", 1)
        fence()
        xd("mousemove", 1197, 513, "click", 1)
        endpoint(16, "8,95,94", ("End",))


if __name__ == "__main__":
    if os.environ.get("WD_ISOLATED") != "1":
        raise SystemExit("Use a private Xvfb display")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        task = smoke["management_task"]()
        with smoke["client"](str(Path(sys.argv[1]).resolve()), {"app": "settings"}, tmp,
                             page=page(1), task=task) as (sock, _):
            exercise(sock, tmp, task)
