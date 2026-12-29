#!/usr/bin/env python3
"""Record Home's real X11 output and commands, without a session or a database."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import time

from PIL import Image, ImageChops, ImageDraw, ImageGrab, __version__ as pillow

ui = runpy.run_path(str(Path(__file__).with_name("ui-smoke.py")))
send, read, xd = (ui[k] for k in ("send", "read", "xd"))
clock = time.monotonic


def digest(path):
    with open(path, "rb") as fp:
        return hashlib.file_digest(fp, "sha256").hexdigest()


def fixtures(tmp):
    games, colors = [], {}
    logo = Image.new("RGBA", (360, 96))
    draw = ImageDraw.Draw(logo)
    for x in range(18, 340, 58):
        draw.ellipse((x, 12, x + 48, 84), fill=(255, 255, 255, 170 + x // 5))
    logo.save(tmp / "logo.png")
    for i in range(33):
        name = f"Game {i:02}"
        if i == 1:
            name += " 星空旅途 Special Edition With a Very Long Title"
        game = dict(id=f"g{i:02}", name=name, runner="native", available=True,
                    added=100-i, last_played=0, favorite=i % 3 == 0)
        if i != 2:
            # The unique color is an independent on-screen ID even after a reorder.
            color = (32 + i % 4 * 56, 40 + (i // 4) % 4 * 51, 70 + i // 16 * 73)
            colors[color] = game["id"]
            path = tmp / f"{i}.png"
            Image.new("RGB", (360, 200), color).save(path)
            game["art"] = dict(cover=str(path), hero=str(path))
            if i == 0:
                game["art"]["logo"] = str(tmp / "logo.png")
        games.append(game)
    return games, colors


def grab():
    return ImageGrab.grab(xdisplay=os.environ["DISPLAY"]).convert("RGB")


def activation(active, generation):
    return {"Activation": dict(active=active, visible=True, task="home", generation=generation)}


class Run:
    def __init__(self, link, out, light, reduced, games, colors):
        out.mkdir(parents=True)
        self.link, self.out, self.games, self.colors = link, out, games, colors
        self.edge = (98, 147, 0) if light else (194, 244, 109)
        w, h = grab().size
        self.unit = min(w / 960, h / 536)
        self.pitch = (w - 56*self.unit) / 7
        # Middle of a card, well clear of badges and the footer on both sizes.
        self.y = round(h - 152*self.unit)
        self.x = round(36*self.unit + 1.4*self.pitch)
        send(link, {"Theme": dict(light=light, reduced=reduced)})
        send(link, {"HomeTab": "library"})

    def nav(self, button, count=1):
        for _ in range(count):
            send(self.link, {"Navigate": button})

    def publish(self, games):
        send(self.link, {"Library": dict(games=games, apps=[])})

    def still(self, name):
        # A ping alone is not a presentation or image-loading fence.
        time.sleep(.50)
        prev = grab()
        for _ in range(30):
            time.sleep(.09)
            frame = grab()
            if not ImageChops.difference(prev, frame).getbbox():
                assert frame.getextrema()[0][1] > 35
                frame.save(self.out / f"{name}.png")
                return frame
            prev = frame
        raise RuntimeError(f"never settled: {name}")

    def record(self, name, events):
        # Timestamp before and after XGetImage. Encode only after the last event.
        frames, actions = [], []
        start = clock()
        todo = iter(events)
        event = next(todo, None)
        while True:
            before = clock()
            frame = grab()
            after = clock()
            frames.append((before-start, after-start, frame))
            elapsed = (after-start)*1000
            if event and elapsed >= event[0]:
                event[1]()
                actions.append([round(elapsed, 2), round((clock()-start)*1000, 2)])
                event = next(todo, None)
            if not event and elapsed > actions[-1][1] + 340:
                break
            time.sleep(max(0, .012 - (clock()-before)))
        folder = self.out / name
        folder.mkdir()
        trace, previous = [], None
        for i, (begin, end, frame) in enumerate(frames):
            if previous is None or ImageChops.difference(previous, frame).getbbox():
                file = f"{i:03}.png"
                frame.save(folder / file, compress_level=1)
                previous = frame
            # Restrict the measurement to the card area. Save every pixel above too.
            area = frame.crop((0, round(128*self.unit), frame.width, frame.height-round(54*self.unit)))
            masks = [ch.point([255 if j == c else 0 for j in range(256)])
                     for ch, c in zip(area.split(), self.edge)]
            # Only long vertical segments are from the outline, not header buttons.
            line = ImageChops.multiply(ImageChops.multiply(*masks[:2]), masks[2])
            for distance in (1, 2, 4, 8, 16, 32):
                line = ImageChops.multiply(line, ImageChops.offset(line, 0, -distance))
            edge = line.crop((0, 0, area.width, area.height-63)).getbbox()
            if edge:
                edge = [*edge[:3], edge[3]+63]
                edge = [x + (round(128*self.unit) if n % 2 else 0) for n, x in enumerate(edge)]
            trace.append(dict(begin=round(begin*1000, 2), end=round(end*1000, 2), file=file,
                              edge=edge, card=self.visible(frame)))
        (folder / "trace.json").write_text(json.dumps(dict(actions=actions, frames=trace), indent=2))
        return trace

    def visible(self, frame):
        color = frame.getpixel((self.x, self.y))
        return self.colors.get(color)

    def screens(self):
        self.publish([])
        self.still("empty")
        self.publish(self.games[:1])
        self.still("one-logo")
        self.publish(self.games[:32])
        assert self.visible(self.still("library-32")) == "g01"
        self.nav("right")
        self.still("long-title")
        self.nav("right")
        self.still("missing-art")
        self.nav("left", 2)
        self.publish(self.games)
        assert self.visible(self.still("library-33")) == "g01"
        self.nav("up")
        self.still("play")
        self.nav("right")
        self.still("options")
        send(self.link, {"GameState": dict(id="g00", state=dict(running=True, stoppable=True))})
        self.nav("right")
        self.still("stop")
        send(self.link, {"GameState": dict(id="g00", state=dict(running=False, stoppable=False))})
        self.still("stop-removed")
        self.nav("down")
        self.nav("right", 32)
        self.still("overflow")
        self.nav("left", 32)
        self.still("before-cover")
        self.record("cover", [(0, lambda: send(self.link, activation(False, 2))),
                              (240, lambda: send(self.link, activation(True, 3)))])
        self.still("after-cover")
        self.record("focus", [(0, lambda: self.nav("right"))])
        self.record("reverse", [(0, lambda: self.nav("right")), (62, lambda: self.nav("left"))])
        self.nav("right", 2)
        time.sleep(.46)
        self.x = round(36*self.unit + 4.2*self.pitch)
        self.record("scroll", [(0, lambda: self.nav("right"))])
        self.record("drag", [
            (0, lambda: xd("mousemove", self.x+160, self.y, "mousedown", 1)),
            (55, lambda: xd("mousemove", self.x+50, self.y)),
            (110, lambda: xd("mousemove", self.x-60, self.y)),
            (295, lambda: xd("mouseup", 1))])
        self.record("enter-grid", [(0, lambda: self.nav("down"))])
        grid = self.still("grid")
        xd("key", "Menu")
        self.still("menu")
        # Home asks Session for the menu. Infer the selected installation
        # from the first row's ring after the drag, not a fixed column.
        y = round(203*self.unit)
        left = next(x for x in range(grid.width) if grid.getpixel((x, y)) == self.edge)
        column = round((left - 32*self.unit) / self.pitch)
        assert 0 <= column < 7
        assert self.commands() == [{"Game": dict(id=self.games[column]["id"], action="Menu")}]
        xd("key", "Escape")
        time.sleep(.26)
        send(self.link, {"HomeTab": "favorites"})
        self.still("favorites")
        send(self.link, {"HomeTab": "library"})
        send(self.link, {"Status": dict(clock="17:40", wifi=True, battery="78%",
                                        bluetooth=True, keyboard_routing=True)})
        self.nav("search")
        assert read(self.link)["command"]["Editor"]["token"] > 0
        time.sleep(.28)
        xd("type", "special")
        self.nav("y")
        assert not read(self.link)["command"]["Editor"]["visible"]
        self.still("search")
        self.nav("a")
        assert read(self.link)["command"] == {"Game": dict(id="g01", action="Play")}


    def commands(self):
        send(self.link, {"Ping": 804})
        result = []
        while True:
            command = read(self.link)["command"]
            if command == {"Pong": 804}:
                return result
            result.append(command)

    def probe(self, case, button):
        # Each client starts at g00. Keep each image and every command, including
        # zero commands. The additional A reveals selection or confirms the menu.
        self.publish(self.games)
        self.x = round(36*self.unit + 4.2*self.pitch)
        if case == "grid":
            self.y = round(203*self.unit)
        xd("mousemove", self.x, self.y)
        time.sleep(.55)
        if case in ("scroll", "reverse", "reuse"):
            self.nav("right", 3)
        if case == "reuse":
            self.nav("right", 19)
            time.sleep(.5)
            self.nav("left", 19)
        if case == "grid":
            self.nav("down")
            time.sleep(.4)
            self.nav("down")
        time.sleep(.45)
        assert self.visible(grab()) == "g04"
        events = []
        if case == "brake":
            events = [(0, lambda: xd("mousemove", self.x+140, self.y, "mousedown", 1)),
                      (44, lambda: xd("mousemove", self.x, self.y)),
                      (88, lambda: xd("mousemove", self.x-110, self.y, "mouseup", 1,
                                      "mousemove", self.x, self.y))]
        elif case == "reverse":
            events = [(0, lambda: self.nav("right")), (95, lambda: self.nav("left"))]
        elif case in ("focus", "scroll", "grid", "reuse"):
            events = [(0, lambda: self.nav("down" if case == "grid" else "right"))]
        down = 158 if case in ("brake", "reverse") else 48
        btn = 3 if button == "context" else 1
        events.append((down, lambda: xd("mousedown", btn)))
        if case == "cover":
            events.extend([(down+42, lambda: send(self.link, activation(False, 2))),
                           (down+122, lambda: send(self.link, activation(True, 3)))])
        if case == "reorder":
            reordered = [dict(g, added=101) if g["id"] == "g05" else g for g in self.games]
            events.append((down+42, lambda: self.publish(reordered)))
        events.append((down + (190 if case in ("cover", "reorder") else 8),
                       lambda: xd("mouseup", btn)))
        if button == "double":
            events.extend([(down+68, lambda: xd("mousedown", 1)),
                           (down+80, lambda: xd("mouseup", 1))])
        trace = self.record("input", events)
        direct = self.commands()
        self.nav("a")
        probe = self.commands()
        times = json.loads((self.out / "input/trace.json").read_text())["actions"]
        hits = [next(f["card"] for f in trace if f["end"] == tm[0]) for tm in times]
        result = dict(point=[self.x, self.y], visible_at_events=hits, direct=direct, probe=probe)
        print(case, button, result, flush=True)
        (self.out / "result.json").write_text(json.dumps(result, indent=2))


def probes(app, out, tmp, games, colors):
    for case in ["focus", "scroll", "grid", "reverse", "reuse", "cover", "reorder", "brake"]:
        buttons = ["single", "double", "context"] if case in ("focus", "scroll", "grid") else [
            "double" if case == "brake" else "single"]
        for button in buttons:
            with ui["client"](app, "home", tmp) as (link, _):
                run = Run(link, out / "r15" / f"{case}-{button}", False, False, games, colors)
                run.probe(case, button)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("home", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--theme", choices=["light", "dark"])
    parser.add_argument("--motion", choices=["normal", "reduced"])
    parser.add_argument("--only-r15", action="store_true")
    args = parser.parse_args()
    if os.getenv("WD_ISOLATED") != "1":
        parser.error("run on a private Xvfb display (see docs/validation/library-baseline.md)")
    app = args.home.resolve()
    w, h = grab().size
    assert (w, h) in [(1280, 720), (1024, 768)]
    out = args.out.resolve() / f"{w}x{h}"
    out.mkdir(parents=True)
    font = subprocess.check_output(["fc-match", "-f", "%{file}", "Noto Sans CJK SC"], text=True)
    with tempfile.TemporaryDirectory(prefix="wdeck-library-") as directory:
        tmp = Path(directory)
        games, colors = fixtures(tmp)
        meta = dict(binary=digest(app), font=font, font_sha256=digest(font), pillow=pillow,
                    backend=os.getenv("SLINT_BACKEND"), size=[w, h],
                    data=json.loads(json.dumps(games).replace(str(tmp), "FIXTURE")),
                    images={p.name: digest(p) for p in sorted(tmp.glob("*.png"))})
        (out / "manifest.json").write_text(json.dumps(meta, indent=2))
        if args.only_r15 or not (args.theme or args.motion):
            probes(app, out, tmp, games, colors)
        if args.only_r15:
            return
        for theme in ([args.theme] if args.theme else ["dark", "light"]):
            for motion in ([args.motion] if args.motion else ["normal", "reduced"]):
                folder = out / f"{theme}-{motion}"
                print(folder, flush=True)
                with ui["client"](app, "home", tmp) as (link, _):
                    run = Run(link, folder, theme == "light", motion == "reduced", games, colors)
                    run.screens()


if __name__ == "__main__":
    main()
