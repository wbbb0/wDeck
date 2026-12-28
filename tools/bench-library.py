#!/usr/bin/env python3
"""Measure isolated wDeck Home and sidebar workloads on Linux and a private X server."""

import argparse
import bisect
from contextlib import contextmanager
import ctypes as C
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import secrets
import select
import socket
import struct
import subprocess
import tempfile
import threading
import time
import zlib


def now():
    return time.monotonic_ns() // 1000


def texture(path, width, height, index, variant):
    """A different deterministic RGB composition for every ID and artwork role."""
    base = ((37 * index + 29 * variant) % 151, (61 * index + 41) % 151,
            (97 * index + 53 * variant) % 151)
    colors = [bytes((v + 17 * band + k * 7) % 245 for k, v in enumerate(base))
              for band in range(13)]
    rows = []
    for y in range(height):
        band = y * 13 // height
        x = (index * 71 + y * (variant * 2 + 1)) % (width * 2)
        x = min(x, 2 * width - x)
        radius = abs(height // 3 - y) // 2 + width // 8
        left, right = max(0, x - radius), min(width, x + radius)
        row = colors[band] * left + colors[(band + 4) % 13] * (right - left)
        row += colors[(band + 8) % 13] * (width - right)
        # Encode the complete ID into visible geometry as well as color.
        if height * 5 // 6 <= y < height * 9 // 10:
            step = width // 12
            blocks = [bytes([239 if index & (1 << n) else 16]) * (3 * step)
                      for n in range(10)]
            row = row[:3 * step] + b"".join(blocks) + row[33 * step:]
        rows.append(b"\x00" + row)
    data = bytearray(b"\x89PNG\r\n\x1a\n")
    for kind, payload in [(b"IHDR", struct.pack(">2I5B", width, height, 8, 2, 0, 0, 0)),
                          (b"IDAT", zlib.compress(b"".join(rows), 1)), (b"IEND", b"")]:
        data.extend(struct.pack(">I", len(payload)) + kind + payload)
        data.extend(struct.pack(">I", zlib.crc32(kind + payload)))
    path.write_bytes(data)
    return hashlib.sha256(data).hexdigest()


def fixtures(directory, count):
    directory.mkdir()
    games, hashes = [], set()
    for index in range(count):
        cover, hero = (directory / f"{index:04d}-{role}.png" for role in ("cover", "hero"))
        hashes.add(texture(cover, 320, 480, index, 1))
        hashes.add(texture(hero, 720, 420, index, 2))
        games.append(dict(id=f"bench-{index:04d}", name=f"Geometry {index:04d}", runner="native",
                          available=True, last_played=count - index, favorite=index % 3 == 0,
                          developer="Synthetic geometry", art={"cover": str(cover), "hero": str(hero)}))
    if len(hashes) != 2 * count:
        raise RuntimeError("fixture artwork is duplicated")
    return games, dict(files=len(hashes), cover_px=[320, 480], hero_px=[720, 420],
                       sha256=hashlib.sha256("".join(sorted(hashes)).encode()).hexdigest())


PROTOCOL = 2


def packet(event):
    data = json.dumps(event, separators=(",", ":")).encode()
    return struct.pack("<HI", PROTOCOL, len(data)) + data


def read_exact(channel, size):
    result = bytearray()
    while len(result) < size:
        data = channel.recv(size - len(result))
        if not data:
            raise EOFError("private UI channel closed")
        result.extend(data)
    return result


def receive(channel):
    version, size = struct.unpack("<HI", read_exact(channel, 6))
    if version != PROTOCOL or not 0 < size <= 128 * 1024:
        raise ValueError(f"invalid UI packet version={version} size={size}")
    return json.loads(read_exact(channel, size))


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=4)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def xauth(path, display, cookie):
    fields = (socket.gethostname().encode(), str(display).encode(), b"MIT-MAGIC-COOKIE-1", cookie)
    path.write_bytes(struct.pack(">H", 256) + b"".join(struct.pack(">H", len(x)) + x for x in fields))
    path.chmod(0o600)


@contextmanager
def display(root, out, args):
    # Only these child processes get a display and home. In particular there is no
    # externally supplied DISPLAY, DBus session, Steam path, or running session IPC.
    env = {key: value for key, value in os.environ.items()
           if key in ("PATH", "LANG", "LC_ALL", "TZ")}
    for name in ("home", "state", "data", "cache", "config", "run"):
        (root / name).mkdir(mode=0o700)
    env.update(HOME=str(root / "home"), XDG_STATE_HOME=str(root / "state"),
               XDG_CACHE_HOME=str(root / "cache"), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), XDG_RUNTIME_DIR=str(root / "run"),
               XAUTHORITY=str(root / "auth"), WDECK_PIPE="stdin",
               SLINT_BACKEND="winit-femtovg", WDECK_TIMING="1")
    if args.software_gl:
        env["LIBGL_ALWAYS_SOFTWARE"] = "1"
    width, height = args.geometry
    cookie = secrets.token_bytes(16)
    auth = Path(env["XAUTHORITY"])
    xauth(auth, 101, cookie)
    processes = []
    with (out / "display.log").open("wb") as log:
        def start(arguments, **kwargs):
            process = subprocess.Popen(arguments, env=env, cwd=root, stdout=log, stderr=log,
                                       stdin=subprocess.DEVNULL, **kwargs)
            processes.append(process)
            return process

        try:
            if args.server == "weston":
                name = "wdeck-bench"
                weston = start(["weston", "--backend=headless", "--renderer=gl", "--shell=kiosk",
                                "--no-config", "--socket=" + name, "--idle-time=0", f"--width={width}",
                                f"--height={height}", f"--log={out / 'weston.log'}"])
                for _ in range(160):
                    if (root / "run" / name).is_socket() or weston.poll() is not None:
                        break
                    time.sleep(.05)
                if not (root / "run" / name).is_socket():
                    raise RuntimeError("private Weston did not create its socket")
                env["WAYLAND_DISPLAY"] = name
                command = ["Xwayland", "-geometry", f"{width}x{height}"]
            else:
                command = ["Xvfb", "-screen", "0", f"{width}x{height}x24", "+extension", "GLX"]
            reader, writer = os.pipe()
            try:
                server = start(command + ["-nolisten", "tcp", "-noreset", "-auth", str(auth),
                                          "-displayfd", str(writer)], pass_fds=(writer,))
            finally:
                os.close(writer)
            try:
                number = os.read(reader, 32).decode().strip() if select.select([reader], [], [], 8)[0] else ""
            finally:
                os.close(reader)
            if not number.isdigit() or server.poll() is not None:
                raise RuntimeError("private X server did not provide a display number")
            xauth(auth, number, cookie)
            env["DISPLAY"] = ":" + number
            # Xlib reads this via the process environment for authentication.
            previous = os.environ.get("XAUTHORITY")
            os.environ["XAUTHORITY"] = str(auth)
            try:
                with X11(env["DISPLAY"]) as x:
                    yield env, x, {f"display_{p.args[0]}": p.pid for p in processes}
            finally:
                if previous is None:
                    os.environ.pop("XAUTHORITY", None)
                else:
                    os.environ["XAUTHORITY"] = previous
        finally:
            for process in reversed(processes):
                stop(process)


def bind(library, name, returns, *arguments):
    function = getattr(library, name)
    function.restype = returns
    function.argtypes = arguments
    return function


class X11:
    def __init__(self, display_name):
        library = C.CDLL("libX11.so.6")
        pointer, word, integer = C.c_void_p, C.c_ulong, C.c_int
        # XInitThreads must precede the first connection. Every observer owns
        # its own connection, and the main connection is only used in main.
        if not library.XInitThreads():
            raise RuntimeError("Xlib thread initialization failed")
        self.display_name = display_name
        self.close = bind(library, "XCloseDisplay", integer, pointer)
        self.sync = bind(library, "XSync", integer, pointer, integer)
        self.map = bind(library, "XMapRaised", integer, pointer, word)
        self.unmap = bind(library, "XUnmapWindow", integer, pointer, word)
        self.focus = bind(library, "XSetInputFocus", integer, pointer, word, integer, word)
        self.pending = bind(library, "XPending", integer, pointer)
        self.next = bind(library, "XNextEvent", integer, pointer, pointer)
        self.fd_for = bind(library, "XConnectionNumber", integer, pointer)
        self.image = bind(library, "XGetImage", pointer, pointer, word, integer, integer,
                          C.c_uint, C.c_uint, word, integer)
        self.pixel = bind(library, "XGetPixel", word, pointer, integer, integer)
        self.destroy_image = bind(library, "XDestroyImage", integer, pointer)
        opening = bind(library, "XOpenDisplay", pointer, C.c_char_p)
        self.connection = opening(display_name.encode())
        if not self.connection:
            raise RuntimeError("could not connect to the private display")

    def show(self, window, focus=True):
        self.map(self.connection, window)
        if focus:
            self.focus(self.connection, window, 2, 0)
        self.sync(self.connection, 0)

    def hide(self, window):
        self.unmap(self.connection, window)
        self.sync(self.connection, 0)

    def pixels(self, window, x, y):
        frame = self.image(self.connection, window, x, y, 20, 20, C.c_ulong(-1).value, 2)
        if not frame:
            raise RuntimeError("cannot read private test window")
        try:
            return [self.pixel(frame, px, py) for py in range(0, 20, 2) for px in range(0, 20, 2)]
        finally:
            self.destroy_image(frame)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close(self.connection)


@contextmanager
def drawable_changes(display_name, window):
    """Observe X11 damage timestamps on a separate connection, if available."""
    times = []
    try:
        library = C.CDLL("libXdamage.so.1")
    except OSError:
        yield None
        return
    pointer, word, integer = C.c_void_p, C.c_ulong, C.c_int
    query = bind(library, "XDamageQueryExtension", integer, pointer, C.POINTER(integer), C.POINTER(integer))
    create = bind(library, "XDamageCreate", word, pointer, word, integer)
    destroy = bind(library, "XDamageDestroy", None, pointer, word)
    with X11(display_name) as observer:
        connection = observer.connection
        event_type, error_type = integer(), integer()
        if not query(connection, C.byref(event_type), C.byref(error_type)):
            yield None
            return
        handle = create(connection, window, 0)  # XDamageReportRawRectangles
        observer.sync(connection, 0)
        fd = observer.fd_for(connection)
        done = threading.Event()

        def watch():
            event = (C.c_long * 24)()
            while not done.is_set():
                if select.select([fd], [], [], .05)[0]:
                    while observer.pending(connection):
                        observer.next(connection, event)
                        if C.cast(event, C.POINTER(integer))[0] == event_type.value:
                            times.append(now())

        thread = threading.Thread(target=watch, daemon=True)
        thread.start()
        try:
            yield times
        finally:
            done.set()
            thread.join()
            destroy(connection, handle)
            observer.sync(connection, 0)


class Client:
    def __init__(self, process, channel, window, role, log, launched):
        self.process = process
        self.channel = channel
        self.window = window
        self.role = role
        self.log = log
        self.launched = launched
        self.challenge = 0
        self.generation = 0

    def activate(self, generation, *content, show=None):
        target = dict(generation=generation, window=self.window, task=self.role, sidebar=False)
        self.channel.sendall(packet({"PrepareFrame": target}))
        if receive(self.channel)["command"] != {"FramePrepared": target}:
            raise RuntimeError("unexpected preparation reply")
        result = self.commands(activation(self.role, True, True, generation), *content)
        if show is not None:
            show(self.window)
            result["mapped"] = now()
        frame = dict(target=target, content=len(content))
        self.channel.sendall(packet({"PresentFrame": frame}))
        ready = receive(self.channel)
        if ready["command"] != {"FrameReady": frame} or ready["generation"] != generation:
            raise RuntimeError("unexpected frame reply")
        self.channel.sendall(packet({"CommitFrame": frame}))
        return result

    def commands(self, *events, expect=None):
        self.challenge += 1
        pong = {"Pong": self.challenge}
        for event in events:
            if "Activation" in event:
                self.generation = event["Activation"]["generation"]
        data = b"".join(packet(event) for event in (*events, {"Ping": self.challenge}))
        start = now()
        self.channel.sendall(data)
        commands = []
        while True:
            request = receive(self.channel)
            command = request["command"]
            # Scrolling, hiding or moving a tile can asynchronously retire its
            # launch bounds. Keep positive anchors and all user commands in
            # the assertions below.
            if self.role == "home" and isinstance(command, dict) and "LaunchAnchor" in command:
                if command["LaunchAnchor"]["rect"] is None:
                    continue
            if request["generation"] != self.generation:
                raise RuntimeError(f"unexpected UI generation {request}")
            if command == pong:
                break
            commands.append(command)
        end = now()
        if expect is not None and commands != [expect]:
            raise RuntimeError(f"expected {expect}, received {commands}")
        return dict(start=start, fence=end, commands=commands)

    def select_id(self):
        result = self.commands({"Navigate": "a"})["commands"]
        if len(result) == 2 and "LaunchAnchor" in result[0]:
            if result[0]["LaunchAnchor"]["task"] != result[1].get("Game", {}).get("id"):
                raise RuntimeError(f"Launch animation attached to another game: {result}")
            result = result[1:]
        if len(result) != 1 or result[0].get("Game", {}).get("action") != "Play":
            raise RuntimeError(f"Home has no selected synthetic game: {result}")
        return result[0]["Game"]["id"]

    def renders(self):
        pattern = rb"^timing " + self.role.encode() + rb" render (\d+)$"
        return [int(match) for match in re.findall(pattern, self.log.read_bytes(), re.M)]


def activation(role, active, visible, generation=1):
    return {"Activation": dict(generation=generation, active=active, visible=visible, task=role)}


@contextmanager
def client(binaries, role, root, env, log):
    parent, child = socket.socketpair()
    with parent, child, log.open("wb") as stderr:
        parent.settimeout(8)
        launched = now()
        process = subprocess.Popen([str(binaries / ("wdeck-" + role))], env=env, cwd=root,
                                   stdin=child, stdout=stderr, stderr=stderr)
        child.close()
        try:
            hello = {"Hello": dict(role=role, theme={}, status={"clock": "17:40", "battery": "78%"})}
            parent.sendall(packet(hello))
            online = receive(parent)["command"]["Online"]["window"]
            with drawable_changes(env["DISPLAY"], online) as damage:
                obj = Client(process, parent, online, role, log, launched)
                yield obj, damage
            parent.sendall(packet("Exit"))
            if process.wait(timeout=6):
                raise RuntimeError(f"{role} exited with {process.returncode}; see {log}")
        finally:
            stop(process)


def counters(pid, memory=False):
    root = Path("/proc", str(pid))
    fields = (root / "stat").read_text().rsplit(")", 1)[1].split()
    result = {"cpu_ticks": int(fields[11]) + int(fields[12])}
    if memory:
        result["rss_kib"] = int(fields[21]) * os.sysconf("SC_PAGE_SIZE") // 1024
        try:
            rollup = (root / "smaps_rollup").read_text()
            result["pss_kib"] = int(re.search(r"^Pss:\s+(\d+)", rollup, re.M)[1])
            result["pss_components_kib"] = {
                kind.lower(): int(size)
                for kind, size in re.findall(r"^Pss_(Anon|File|Shmem):\s+(\d+)", rollup, re.M)
            }
        except (OSError, TypeError):
            pass
    engines = {}
    try:
        fdinfo = list((root / "fdinfo").iterdir())
    except OSError:
        fdinfo = []
    clients = set()
    for file in fdinfo:
        try:
            data = file.read_text()
        except OSError:
            continue
        identity = re.search(r"^drm-client-id:\s+(\d+)", data, re.M)
        if identity is None or identity[1] in clients:
            continue
        clients.add(identity[1])
        for engine, ns in re.findall(r"^drm-engine-([\w.-]+):\s+(\d+) ns", data, re.M):
            engines[engine] = engines.get(engine, 0) + int(ns)
    if engines:
        result["drm_engine_ns"] = engines
    return result


def temperatures():
    readings = {}
    for sensor in sorted(Path("/sys/class/thermal").glob("thermal_zone*")):
        try:
            device = (sensor / "type").read_text().strip()
            readings[f"{sensor.name}/{device}"] = int((sensor / "temp").read_text()) / 1000
        except (OSError, ValueError):
            continue
    for device in sorted(Path("/sys/class/hwmon").glob("hwmon*")):
        for value in sorted(device.glob("temp*_input")):
            try:
                chip = (device / "name").read_text().strip()
                readings[f"{device.name}/{chip}/{value.name}"] = int(value.read_text()) / 1000
            except (OSError, ValueError):
                continue
    return readings or None


@contextmanager
def resources(processes):
    def sample(memory=False):
        return {role: counters(pid, memory) for role, pid in processes.items()}

    stop_sampling = threading.Event()
    samples = [sample(memory=True)]

    def watch():
        while not stop_sampling.wait(1):
            samples.append(sample(memory=True))

    sampler = threading.Thread(target=watch, daemon=True)
    start_temperature = temperatures()
    start_time, before = now(), sample()
    result = {}
    sampler.start()
    try:
        yield result
    finally:
        end_time, after = now(), sample()
        stop_sampling.set()
        sampler.join()
        samples.append(sample(memory=True))
        seconds = max((end_time - start_time) / 1e6, 1e-6)
        hz = os.sysconf("SC_CLK_TCK")
        for role in processes:
            usage = after[role]["cpu_ticks"] - before[role]["cpu_ticks"]
            result[role] = {
                "cpu_percent_one_core": round(usage / hz / seconds * 100, 2),
                "pss_peak_sampled_kib": max((s[role].get("pss_kib", 0) for s in samples), default=0) or None,
                "rss_peak_sampled_kib": max(s[role]["rss_kib"] for s in samples),
                "pss_end_components_kib": samples[-1][role].get("pss_components_kib") or None,
                "drm_engine_ns_delta": {
                    name: final - before[role]["drm_engine_ns"][name]
                    for name, final in after[role].get("drm_engine_ns", {}).items()
                    if name in before[role].get("drm_engine_ns", {})
                    and final >= before[role]["drm_engine_ns"][name]
                } or None,
            }
        result.update(seconds=round(seconds, 3), samples=len(samples),
                      temperature_start_c=start_temperature, temperature_end_c=temperatures())


def distribution(items):
    values = sorted(items)
    if not values:
        return {"n": 0}
    return dict(n=len(values), **{name: round(values[math.ceil(q * len(values)) - 1], 3)
                                  for name, q in (("min", .000001), ("p50", .5), ("p95", .95),
                                                  ("p99", .99), ("max", 1))})


def profile(client, damage, stimuli, finish, threshold, continuous):
    renders = client.renders()
    drawable = sorted(damage) if damage is not None else []
    first_render, first_update, dispatch_fence = [], [], []
    for index, stimulus in enumerate(stimuli):
        start, end = stimulus["start"], stimulus["fence"]
        until = min(finish, next_start(stimuli, index), stimulus.get("until", finish))
        dispatch_fence.append((end - start) / 1000)
        raw = bisect.bisect_left(renders, start)
        if raw < len(renders) and renders[raw] < until:
            first_render.append((renders[raw] - start) / 1000)
            update = bisect.bisect_left(drawable, renders[raw])
            if update < len(drawable) and drawable[update] < until:
                first_update.append((drawable[update] - start) / 1000)
    left = stimuli[0]["start"]
    active = [stamp for stamp in renders if left <= stamp <= finish]
    spacing = [(second - first) / 1000 for first, second in zip(active, active[1:])]
    return dict(stimuli=len(stimuli), input_to_dispatch_fence_ms=distribution(dispatch_fence),
                input_to_first_render_callback_ms=distribution(first_render),
                input_to_first_x11_damage_after_render_ms=distribution(first_update) if damage is not None else None,
                unmatched_render_callbacks=len(stimuli) - len(first_render),
                unmatched_x11_damage=len(stimuli) - len(first_update) if damage is not None else None,
                render_callback_count=len(active),
                continuous_render_callback_spacing_ms=distribution(spacing) if continuous else None,
                continuous_render_callback_intervals_over_threshold=sum(ms > threshold for ms in spacing)
                if continuous else None,
                threshold_ms=threshold,
                raw=dict(stimuli=stimuli, render_callback_us=active,
                         x11_damage_us=[t for t in drawable if left <= t <= finish] if damage is not None else None))


def next_start(stimuli, index):
    return stimuli[index + 1]["start"] if index + 1 < len(stimuli) else math.inf


def wait_until(usec):
    time.sleep(max(0, usec - now()) / 1e6)


def paced(client, damage, steps, period_ms, processes, threshold):
    with resources({**processes, client.role: client.process.pid}) as stats:
        stimuli = []
        period = round(period_ms * 1000)
        for direction in steps:
            result = client.commands({"Navigate": direction})
            if result["commands"]:
                raise RuntimeError(f"unexpected command on {direction}: {result['commands']}")
            stimuli.append(dict(result, direction=direction, until=result["start"] + period))
            wait_until(result["start"] + period)
        finish = now()
    result = profile(client, damage, stimuli, finish, threshold, continuous=True)
    return dict(result, target_input_period_ms=period_ms, resources=stats)


def start_home(home, damage, games, x, geometry, threshold):
    x.show(home.window)
    home.activate(1, {"HomeTab": "library"})
    time.sleep(.35)
    sx, sy = geometry[0] * 3 // 4, geometry[1] // 4
    blank = x.pixels(home.window, sx, sy)
    result = home.commands({"Library": {"games": games, "apps": []}})
    # Probe in the hero image area, away from the title and featured row. Check
    # for a material change over most of the sampled region.
    first_pixel = None
    until = result["start"] + 2_500_000
    while now() < until:
        frame = x.pixels(home.window, sx, sy)
        if sum(a != b for a, b in zip(blank, frame)) >= 85:
            first_pixel = now()
            break
        time.sleep(.01)
    if first_pixel is None:
        raise RuntimeError("hero region did not change after loading synthetic artwork")
    time.sleep(.28)
    rendered = home.renders()
    record = profile(home, damage, [result], now(), threshold, continuous=False)
    record["launch_to_first_render_callback_ms"] = (
        round((rendered[0] - home.launched) / 1000, 3) if rendered else None)
    record["library_send_to_first_hero_region_change_ms"] = round((first_pixel - result["start"]) / 1000, 3)
    if home.select_id() != games[0]["id"]:
        raise RuntimeError("initial featured entry does not match the fixture")
    return record


def route(name, count, columns, events):
    if name in ("horizontal", "rapid"):
        limit = min(32, count) - 1
        cycle = ["right"] * limit + ["left"] * limit
        period = 47 if name == "rapid" else 95
        expected = limit - abs(events % len(cycle) - limit)
    elif count <= columns:
        cycle = ["down", "up"]
        period = 120
        expected = 0
    else:
        rows = (count + columns - 1) // columns
        limit = rows - 1
        cycle = ["down"] * limit + ["up"] * limit
        period = 95
        position = events % len(cycle)
        expected = min(abs(limit - abs(position - limit)) * columns, count - 1)
    return [cycle[i % len(cycle)] for i in range(events)], period, f"bench-{expected:04d}"


def prepare_route(home, name, count, columns):
    home.commands({"Navigate": "lt"})
    # The reset restores the region. Move back to the first featured card.
    for _ in range(min(32, count) - 1):
        home.commands({"Navigate": "left"})
    if name == "vertical" and count > columns:
        home.commands({"Navigate": "down"})
    time.sleep(.36)
    if home.select_id() != "bench-0000":
        raise RuntimeError("could not position the benchmark at the first synthetic game")


def navigation(args, count, root, out, label, games, env, x, processes, name):
    with client(args.binaries, "home", root, env, out / f"{label}-{name}.log") as (home, damage):
        startup = start_home(home, damage, games, x, args.geometry, args.long_frame_ms)
        width, height = args.geometry
        columns = max(4, min(10, math.floor((width / min(width / 960, height / 536) - 56) / 124)))
        if name == "vertical" and count > columns:
            home.commands({"Navigate": "down"})
            time.sleep(.36)
        directions, period, expected = route(name, count, columns, args.events)
        result = {"startup": startup, "expected_final_selection": expected, "viewport_columns": columns}
        if name == "vertical":
            result["movement"] = "grid_scroll" if count > columns else "recent_grid_snap_only"
        if name == "horizontal":
            result["movement"] = "recent_strip_scroll" if min(count, 32) > columns else "recent_selection_only"
        for state in ("cold", "warm"):
            if state == "warm":
                prepare_route(home, name, count, columns)
            result[state] = paced(home, damage, directions, period, processes, args.long_frame_ms)
            actual = home.select_id()
            if actual != expected:
                raise RuntimeError(f"{count} {name} {state}: expected selected {expected}; got {actual}")
            print(f"{label} {name} {state}: {len(directions)} input events, final {actual}", flush=True)
        return result


def quick_page():
    fields = []
    for key, title, icon, on, details in [
            ("quick.wifi", "Wi-Fi", "wifi", True, "wifi"),
            ("quick.bluetooth", "蓝牙", "bluetooth", False, "bluetooth"),
            ("quiet", "免打扰", "bell", False, ""),
            ("quick.mute", "静音", "volume", False, "audio"),
            ("quick.light", "浅色模式", "palette", False, ""),
            ("reduced", "减少动态效果", "quick", False, "")]:
        fields.append(dict(key=key, label=title, detail="", details=details, span=1, icon=icon,
                           value="已开启" if on else "已关闭", control={"Toggle": on}, disabled=False, primary=False))
    for key, label, icon, low, step, value in [("brightness", "主屏亮度", "sun", 1, 1, 42),
                                                ("volume", "音量", "volume", 0, 5, 40)]:
        fields.append(dict(key=key, label=label, detail="", value="", icon=icon, span=2,
                           control={"Range": dict(min=low, max=100, step=step, value=value)},
                           disabled=False, primary=False))
    return {"Page": dict(id="rail.controls", revision=1, title="控制中心", note="", art="", style="ControlCenter",
                         fields=fields, cursor="", primary="", secondary="", steps=[], step=0, error="")}


def transitions(args, root, out, label, games, env, x, processes):
    with client(args.binaries, "home", root, env, out / f"{label}-activation.log") as (home, hd):
        start_home(home, hd, games, x, args.geometry, args.long_frame_ms)
        with client(args.binaries, "shell", root, env, out / f"{label}-sidebar.log") as (shell, sd):
            both = {**processes, "home": home.process.pid, "shell": shell.process.pid}
            generation = 1

            def next_generation():
                nonlocal generation
                # The session increments its focus epoch on each handoff. An
                # old hidden interval's purge timer must not match a later one.
                generation += 1
                return generation

            def open_sidebar():
                stamp = now()
                epoch = next_generation()
                home.commands(activation("home", False, True, epoch))
                result = shell.activate(epoch, quick_page(), show=x.show)
                return dict(result, start=stamp)

            def close_sidebar():
                epoch = next_generation()
                x.hide(shell.window)
                shell.commands(activation("shell", False, False, epoch))
                x.show(home.window)
                home.activate(epoch)

            def background(seconds):
                home.commands(activation("home", False, False, next_generation()))
                x.hide(home.window)
                time.sleep(seconds)
                stamp = now()
                x.show(home.window)
                return dict(home.activate(next_generation()), start=stamp)

            side_cold = open_sidebar()
            time.sleep(.30)
            side = {"first_open": profile(shell, sd, [side_cold], now(), args.long_frame_ms, continuous=False)}
            side["first_open"]["launch_to_map_sync_ms"] = (
                round((side_cold["mapped"] - shell.launched) / 1000, 3))
            shell.commands({"Navigate": "rb"}, expect={"Shelf": {"tab": "system"}})
            close_sidebar()
            time.sleep(.25)

            thaw = background(8.35)
            time.sleep(.38)
            foreground = {"after_cache_purge": profile(home, hd, [thaw], now(), args.long_frame_ms, continuous=False)}
            for name, obj, damage, target, open_step, close_step in [
                ("foreground", home, hd, foreground, lambda: background(.075), lambda: None),
                ("sidebar", shell, sd, side, open_sidebar, close_sidebar),
            ]:
                with resources(both) as stats:
                    stimuli = []
                    for _ in range(args.events):
                        stimulus = open_step()
                        stamp = stimulus["start"]
                        stimuli.append(dict(stimulus, until=stamp + 160_000))
                        wait_until(stamp + 160_000)
                        close_step()
                        if name == "sidebar":
                            time.sleep(.075)
                    finish = now()
                target["warm"] = dict(profile(obj, damage, stimuli, finish, args.long_frame_ms, continuous=False),
                                      resources=stats)
                print(f"{label} {name}: {len(stimuli)} warm handoffs", flush=True)

            if home.select_id() != games[0]["id"]:
                raise RuntimeError("workspace handoffs lost the selected synthetic game")
            with resources(both) as idle:
                time.sleep(args.idle_seconds)
        return dict(foreground=foreground, sidebar=side, idle=idle, focus_epochs="increment_per_handoff")


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while block := handle.read(1024 * 1024):
            digest.update(block)
    return digest.hexdigest()


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, help="directory with wdeck-home and wdeck-shell")
    parser.add_argument("output", type=Path, help="new output directory for JSON and logs")
    parser.add_argument("--label", required=True, help="build label or revision")
    parser.add_argument("--sizes", nargs="+", type=int, default=[7, 200, 1000], choices=[7, 200, 1000])
    parser.add_argument("--scenes", nargs="+", default=["horizontal", "vertical", "rapid", "transitions"],
                        choices=["horizontal", "vertical", "rapid", "transitions"])
    parser.add_argument("--events", type=int, default=100)
    parser.add_argument("--server", choices=["xvfb", "weston"], default="xvfb")
    parser.add_argument("--geometry", default="1280x720")
    parser.add_argument("--software-gl", action="store_true")
    parser.add_argument("--long-frame-ms", default=12.5, type=float)
    parser.add_argument("--idle-seconds", default=5.0, type=float)
    args = parser.parse_args()
    if (not re.fullmatch(r"\d+x\d+", args.geometry) or args.events < 1
            or args.long_frame_ms <= 0 or args.idle_seconds <= 0):
        parser.error("invalid geometry, event count, or duration")
    args.geometry = tuple(map(int, args.geometry.split("x")))
    if not (640 <= args.geometry[0] <= 3840 and 400 <= args.geometry[1] <= 2160):
        parser.error("geometry must be within 640x400 and 3840x2160")
    args.binaries = args.binaries.resolve(strict=True)
    args.output = args.output.resolve()
    return args


def main():
    args = parse_args()
    out = args.output
    out.mkdir(mode=0o700, parents=True)
    summary = dict(label=args.label, kernel=platform.release(), arch=platform.machine(),
                   geometry=args.geometry, display=args.server, software_gl=args.software_gl,
                   events_per_pass=args.events,
                   binary_sha256={role: sha256(args.binaries / ("wdeck-" + role)) for role in ("home", "shell")},
                   clock="CLOCK_MONOTONIC microseconds", smoke_protocol=f"UI stdin socketpair v{PROTOCOL}",
                   interpretation={
                       "dispatch": "IPC send through UI event handling and following Pong receipt",
                       "render": "Slint AfterRendering callback before external presentation",
                       "damage": "observer receipt of X11 drawable damage following a render, not scanout",
                       "pairing": "First timestamp in each disjoint input window; ongoing animations can contribute",
                       "cold": "fresh Home artwork cache before traversal, first screen preloaded; OS caches retained",
                       "warm": "repeat same route within the same client; bounded cache evictions possible",
                       "frames": "renderer callback intervals; virtual display offers no physical presentation timing",
                   }, cases={})
    report = out / "report.json"
    with tempfile.TemporaryDirectory(prefix="wdeck-bench-") as scratch:
        root = Path(scratch)
        with display(root, out, args) as (env, x, processes):
            for size in args.sizes:
                games, corpus = fixtures(root / str(size), size)
                key = str(size)
                summary["cases"][key] = {"fixture": corpus}
                for scene in args.scenes:
                    if scene == "transitions":
                        result = transitions(args, root, out, key, games, env, x, processes)
                    else:
                        result = navigation(args, size, root, out, key, games, env, x, processes, scene)
                    summary["cases"][key][scene] = result
                    pending = out / "report.json.part"
                    pending.write_text(json.dumps(summary, indent=2) + "\n")
                    pending.replace(report)
    print(report, flush=True)


if __name__ == "__main__":
    main()
