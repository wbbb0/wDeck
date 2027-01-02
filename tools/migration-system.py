"""Desktop maintenance from the independently verified kit. No privileged code lives here."""
from contextlib import contextmanager, ExitStack
import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import time

ADMIN = Path("/var/usrlocal/libexec/wdeck-admin")
TX = Path("/var/lib/wdeck-admin-transaction")
SYSTEM = "org.wdeck.System1"
OBJECT = "/org/wdeck/System1"
DBUS = "org.freedesktop.DBus"
LOGIN = "org.freedesktop.login1"
GROUP = {"armada-update": "Armada 系统更新服务", "power": "电源与散热服务"}
ACTION = {"install": "安装", "update": "更新", "repair": "修复", "disable": "移除", "restore": "撤销上次变更"}
STATE = {"enabled": "已登记", "absent": "未安装", "missing": "缺少文件", "conflict": "存在外部文件，保留现场",
         "recovering": "待核实", "unavailable": "暂时无法核实"}
RESULT = {0: "结果未知，请保留材料，稍后重新核对。", 1: "仍在验证，请稍后重新核对。",
          2: "已经受理，请稍后重新核对。", 3: "已完成。请完整退出并重新进入 wDeck。",
          4: "授权被拒绝。", 5: "已取消。", 6: "操作失败，请核对组件和服务状态。",
          7: "需要在独立 Plasma 桌面结束原会话后重试。"}
NO_ADMIN = "未核实匹配的独立管理员套件。请由管理员核对并配置套件，再选择「完成设置」。"
LATER = "系统组件尚未完成设置。保留工具和发行文件，稍后在独立 Plasma 桌面选择「完成设置」。"


class Deferred(Exception):
    """Safe user-facing reason to stop the current batch."""


def check(ok, message="状态已变化，请重新核对。"):
    if not ok:
        raise Deferred(message)


def root_directory(path):
    for parent in (*reversed(path.parents), path):
        info = parent.lstat()
        check(stat.S_ISDIR(info.st_mode) and info.st_uid == info.st_gid == 0 and not info.st_mode & 0o022, NO_ADMIN)
    return info


def recovering():
    try:
        info = root_directory(TX)
    except FileNotFoundError:
        return False
    check(stat.S_IMODE(info.st_mode) == 0o700, NO_ADMIN)
    return True


def administrator(api, identity):
    try:
        root_directory(ADMIN)
        def read(name, mode, limit):
            path = ADMIN / name
            info = path.lstat()
            check(stat.S_ISREG(info.st_mode) and info.st_uid == info.st_gid == 0 and info.st_nlink == 1
                  and stat.S_IMODE(info.st_mode) == mode, NO_ADMIN)
            return api["read_regular"](path, limit)
        record = api["decode"](read("admin.json", 0o644, 1024))
        return (type(record.get("version")) is type(record.get("serial")) is int
                and record == dict(identity, tool=api["digest"](read("wdeck-admin", 0o755, 1024**2)))
                and Path("/usr/bin/pkexec").is_file())
    except (OSError, Deferred, api["Failure"]):
        return False


def connection():
    from gi.repository import Gio
    flags = Gio.DBusConnectionFlags
    bus = Gio.DBusConnection.new_for_address_sync(
        "unix:path=/run/dbus/system_bus_socket", flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)
    bus.set_exit_on_close(False)
    return bus


def call(bus, dest, path, interface, method, request, args, result, *, fds=(), timeout=5000):
    from gi.repository import Gio, GLib
    files = Gio.UnixFDList.new()
    for fd in fds:
        files.append(fd)
    reply, _ = bus.call_with_unix_fd_list_sync(
        dest, path, interface, method, GLib.Variant("(" + request + ")", args),
        GLib.VariantType.new("(" + result + ")"), Gio.DBusCallFlags.NO_AUTO_START,
        timeout, files if fds else None, None)
    return reply.unpack()


def wait_idle():
    # Inventory activates the manager. It releases its shared installation
    # lock on idle exit. Never reactivate it while waiting for maintenance.
    from gi.repository import GLib
    try:
        bus = connection()
        try:
            deadline = time.monotonic() + 37
            while call(bus, DBUS, "/org/freedesktop/DBus", DBUS, "NameHasOwner", "s", (SYSTEM,), "b")[0]:
                check(time.monotonic() < deadline, "管理服务仍在使用，请稍后重试。")
                time.sleep(1)
        finally:
            bus.close_sync(None)
    except GLib.Error:
        raise Deferred("请稍后核实管理服务状态。") from None


def desktop():
    if os.getenv("WDECK_APP_RUN_ID") or os.getenv("WDECK_TRIAL") == "1":
        return False
    try:
        bus = connection()
        try:
            props = DBUS + ".Properties"
            _, path = call(bus, LOGIN, "/org/freedesktop/login1/seat/seat0", props, "Get",
                           "ss", (LOGIN + ".Seat", "ActiveSession"), "v")[0]
            own = call(bus, LOGIN, "/org/freedesktop/login1", LOGIN + ".Manager", "GetSessionByPID",
                       "u", (os.getpid(),), "o")[0]
            values = call(bus, LOGIN, path, props, "GetAll", "s", (LOGIN + ".Session",), "a{sv}")[0]
            return (path == own and values["Active"] and not values["Remote"] and not values["LockedHint"]
                    and values["Seat"][0] == "seat0" and values["User"][0] == os.getuid()
                    and values["Type"] == "wayland" and values["Desktop"].lower() in
                    {"kde", "plasma", "plasma-mobile", "armada-plasma", "armada-plasma-mobile"})
        finally:
            bus.close_sync(None)
    except Exception:
        return False


class Client:
    def __init__(self, api, bus):
        self.api, self.bus = api, bus
        if not self.daemon("NameHasOwner", "s", (SYSTEM,), "b"):
            self.daemon("StartServiceByName", "su", (SYSTEM, 0), "u")
        self.owner = self.daemon("GetNameOwner", "s", (SYSTEM,), "s")
        check(self.owner.startswith(":") and self.daemon("GetConnectionUnixUser", "s", (self.owner,), "u") == 0)

    def daemon(self, method, signature, args, result):
        return call(self.bus, DBUS, "/org/freedesktop/DBus", DBUS, method, signature, args, result)[0]

    def send(self, method, request, args, result, **options):
        reply = call(self.bus, self.owner, OBJECT, SYSTEM, method, request, args, result, **options)
        check(self.daemon("GetNameOwner", "s", (SYSTEM,), "s") == self.owner)
        return reply

    def inventory(self):
        raw, = self.send("Inventory", "", (), "ay")
        return self.api["validate_inventory"](bytes(raw))

    def reserve(self, group, action, fds):
        result = self.send("Reserve", "sasah", (action, [group], list(range(len(fds)))), "ayay",
                           fds=fds, timeout=120000)
        check(list(map(len, result)) == [16, 32])
        return tuple(map(bytes, result))

    def command(self, method, binding):
        op, target, status = self.send(method, "ayay", binding, "ayayy", timeout=300000 if method == "Apply" else 5000)
        check((bytes(op), bytes(target)) == binding and status in RESULT)
        return status


@contextmanager
def service(api):
    from gi.repository import GLib
    try:
        bus = connection()
        try:
            yield Client(api, bus)
        finally:
            bus.close_sync(None)
    except GLib.Error:
        raise Deferred("未能核实管理服务的响应，请保留材料并重新核对。") from None


def available_target(api, journal, target):
    # The discard record precedes every unlink. A complete tree is not
    # sufficient evidence that a prepared release is still eligible.
    try:
        record = journal.advisory_record()
    except (OSError, api["Failure"], ValueError, SystemExit):
        return False
    return not (record and "cleanup" in record and record["release"] == target)


def plan(inventory, targets):
    check(not inventory["pending"], "有系统操作待核实，完成前不能继续。")
    changes = {}
    for name, item in inventory["components"].items():
        status = item["status"]
        if status == "missing":
            changes[name] = "repair"
        elif name in targets:
            if status == "absent":
                changes[name] = "install"
            elif status == "enabled" and targets[name] != item["digest"]:
                changes[name] = "update"
    return changes


def describe(inventory, changes, candidate=True):
    lines = []
    for name, label in GROUP.items():
        item = inventory["components"][name]
        action = changes.get(name)
        note = STATE[item["status"]]
        if action in ("install", "update"):
            # Inventory does not disclose the protected release high-water
            # mark. Reserve must confirm eligibility before we offer a write.
            note += "，待核对版本" if candidate else "，请核对新版发行文件"
        elif action:
            note = ACTION[action]
        if item["digest"]:
            note += " · " + item["digest"][:12]
        lines.append(f"{label}　{note}")
    return "\n".join(lines)


class Setup:
    def __init__(self, api, tools, journal, target, key, choose, dialog):
        self.api, self.journal, self.target = api, journal, target
        self.choose, self.dialog, self.key = choose, dialog, key
        self.completed = []
        self.receipt = journal.base / "desktop-component.json"
        self.identity = api["decode"](api["read_regular"](tools / "identity.json", 1024))
        check(set(self.identity) == {"version", "serial", "key", "manifest"}
              and type(self.identity["version"]) is type(self.identity["serial"]) is int
              and self.identity["version"] == 1 and self.identity["serial"] == target["serial"]
              and self.identity["key"] == api["digest"](bytes.fromhex(key))
              and api["HEX"].fullmatch(self.identity["manifest"]), NO_ADMIN)

    def admin(self, action):
        message = {
            "setup": "安装或更新系统组件管理服务，登记本机信任。已有服务会核实来源，组件另行确认。",
            "recover": "恢复中断前的管理服务和授权配置，保留发行序号。",
            "revoke": "移除管理服务和授权配置，保留版本记录及前端。",
        }[action]
        check(administrator(self.api, self.identity), NO_ADMIN)
        if not self.choose(f"{message}\n目标 {self.target['tag']}\n会先等待管理服务空闲，最多约 40 秒。请在系统认证窗口中授权。",
                           {"yes": "继续"}):
            raise Deferred("已取消管理服务操作。")
        check(desktop())
        wait_idle()
        check(desktop() and recovering() == (action == "recover") and administrator(self.api, self.identity))
        result = subprocess.run(["/usr/bin/pkexec", "--disable-internal-agent", ADMIN / "wdeck-admin",
                                 action, self.identity["manifest"]], stdin=subprocess.DEVNULL,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                env=self.api["SYS"], timeout=300)
        check(result.returncode == 0, {126: "已取消授权。", 127: "未获得管理员授权。"}.get(
            result.returncode, "管理服务结果未核实，请保留原件并重新打开工具检查。"))
        check(not recovering(), "管理服务操作未完成，请先恢复。")

    def applies(self, selected, registered):
        if not registered:
            return selected == self.target["tag"]
        j = self.journal
        return (j.trust["key"] == self.key and j.trust["channel"] == "stable"
                and available_target(self.api, j, self.target)
                and selected == j.data["current"]["tag"]
                and (self.target == j.installable_prepared()
                     or self.target == j.data["current"] and j.data["pending"] is None))

    def candidate(self, stamp):
        j = self.journal
        if not hasattr(j, "data"):  # Initial setup before frontend enrollment.
            return True
        return (j.maintenance_candidate(self.target)
                and (self.target["serial"] != j.data["high"] or stamp == j.data["seen"]
                     or j.data["seen"] is None and self.target == j.data["current"]))

    def layouts(self):
        api, j = self.api, self.journal
        with api["installation"](recovery=True):
            registered = os.path.lexists(j.config)
            if registered:
                j.read_trusted()
            check(self.applies(j.selected(), registered), "请使用与当前选择或已准备版本匹配的安装与恢复工具。")
            releases = [self.target]
            if registered:
                releases.extend((j.data["active"], j.fallback()))
            layouts = []
            for index, release in enumerate(releases):
                if release is not None and release not in releases[:index]:
                    directory = j.releases / release["tag"]
                    api["validated"](directory, release)
                    layouts.append(api["INSTALL"]["release_layout"](directory))
            check(layouts[0], "需要与本工具匹配的签名版本。")
            return layouts

    @contextmanager
    def files(self, source):
        api, j = self.api, self.journal
        if source is None and os.path.lexists(j.config):
            with api["installation"](recovery=True):
                record = j.advisory_record()
                retained = bool(record and "cleanup" not in record and record["release"] == self.target
                                and record["manifest"] == self.identity["manifest"])
            if retained:
                # Only verification may request a replacement. Never retry a
                # failure from the caller after passing it any descriptors.
                with ExitStack() as stack:
                    try:
                        inputs = stack.enter_context(self.verified_files(j.materials, retained=True))
                    except (OSError, api["Failure"], Deferred):
                        if self.target != j.data["active"] or self.target != j.data["current"]:
                            raise
                        check(self.dialog("--msgbox", "本机保留的发行文件未通过核验。请重新选择同一版本的原始发行文件。")
                              is not None, "已取消选择。")
                    else:
                        yield inputs
                        return
        if source is None:
            folder = self.dialog("--getexistingdirectory", str(Path.home()))
            check(folder, "已取消选择。")
            source = Path(folder)
        with self.verified_files(source) as inputs:
            yield inputs

    @contextmanager
    def verified_files(self, source, *, retained=False):
        api = self.api
        check(source.is_absolute() and api["valid_location"](str(source)) and source.resolve() == source)
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
            scratch = Path(tmp)
            doc, stamp = api["manifest"]({"channel": "stable", "key": self.key}, scratch, str(source))
            check(doc["kind"] == "wdeck-release-2" and api["release"](doc) == self.target
                  and stamp == self.identity["manifest"] and self.candidate(stamp),
                  "发行文件与本次工具或本机登记不符。")
            paths = (scratch / "release.json", scratch / "release.sig",
                     source / ("bundle" if retained else doc["tag"] + ".tar.xz"))
            streams = [stack.enter_context(os.fdopen(os.open(p, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW),
                                                     "rb")) for p in paths]
            package = streams[-1]
            info = os.fstat(package.fileno())
            check(stat.S_ISREG(info.st_mode) and info.st_size == doc["size"]
                  and hashlib.file_digest(package, "sha256").hexdigest() == doc["sha256"], "完整包校验失败。")
            package.seek(0)
            yield [file.fileno() for file in streams]

    def finish(self, client, receipt, status):
        check(status not in (0, 1, 2), RESULT[status])
        if status == 3:
            observed = client.inventory()
            group, action = receipt["group"], receipt["action"]
            item = observed["components"][group]
            expected = ("absent",) if action == "disable" else ("absent", "enabled") if action == "restore" else ("enabled",)
            check(not observed["pending"] and item["status"] in expected
                  and (receipt["digest"] is None or item["digest"] == receipt["digest"]),
                  "系统回执与现场不一致，请由管理员核对。")
        self.receipt.unlink()
        self.api["INSTALL"]["sync_dir"](self.receipt.parent)
        check(status == 3, RESULT[status])

    def resume(self):
        receipt = self.api["decode"](self.api["read_regular"](self.receipt, 1024, private=True))
        check(set(receipt) == {"group", "action", "operation", "target", "digest"}
              and receipt["group"] in GROUP and receipt["action"] in ACTION)
        binding = tuple(bytes.fromhex(receipt[key]) for key in ("operation", "target"))
        check(list(map(len, binding)) == [16, 32])
        with service(self.api) as client:
            self.finish(client, receipt, client.command("Status", binding))
        return GROUP[receipt["group"]] + RESULT[3]

    def change(self, inventory, group, action, digest, fds, layouts):
        def current():
            return (desktop() and self.layouts() == layouts
                    and (not fds or self.candidate(self.identity["manifest"])))

        check(current())
        with service(self.api) as client:
            check(client.inventory() == inventory)
            binding = client.reserve(group, action, fds)
            receipt = dict(group=group, action=action, operation=binding[0].hex(),
                           target=binding[1].hex(), digest=digest)
            try:
                self.api["save"](self.receipt, receipt)
                message = ACTION[action] + GROUP[group]
                if digest:
                    message += "\n目标摘要 " + digest[:16]
                if action == "restore":
                    message += "\n恢复到上次登记的状态，可能移除此服务。"
                approved = self.choose(message + "\n请在系统窗口中授权。", {"yes": ACTION[action]})
                check(current() and client.inventory() == inventory)
            except BaseException:
                client.command("Cancel", binding)
                raise
            status = client.command("Apply" if approved else "Cancel", binding)
            self.finish(client, receipt, status)
            return client.inventory()

    def run(self, source=None, *, full=False):
        self.completed.clear()
        check(desktop(), "请退出 wDeck，回到独立 Plasma 桌面后继续。")
        with self.api["INSTALL"]["session_lock"]():
            if recovering():
                self.admin("recover")
                observed = self.api["system_inventory"]()
                return ("管理服务恢复事务已结束。\n" + describe(observed, {}) if observed
                        else "恢复事务已结束，管理服务尚不可查。请重新打开工具核对。")
            if os.path.lexists(self.receipt):
                return self.resume()
            layouts = self.layouts()
            candidate = self.candidate(self.identity["manifest"])
            inventory = self.api["system_inventory"]()
            if inventory is None:
                check(candidate, "请核对新版发行文件与管理服务。")
                self.admin("setup")
                with service(self.api) as client:
                    inventory = client.inventory()
            targets = {item["id"]: item["digest"] for item in layouts[0]["components"]}
            proposed = plan(inventory, targets)
            # A protected repair needs neither the archive nor another
            # component's approval, even after a frontend rollback.
            options = {"repair:" + name: "修复" + GROUP[name]
                       for name, action in proposed.items() if action == "repair"}
            changes = {name: action for name, action in proposed.items() if action != "repair" and candidate}
            if changes:
                options["apply"] = "核对发行文件并申请变更"
            if not full:
                for name, item in inventory["components"].items():
                    if item["status"] == "enabled":
                        options["disable:" + name] = "移除" + GROUP[name]
                    if item["rollback"] and item["status"] in ("enabled", "absent"):
                        options["restore:" + name] = "撤销" + GROUP[name] + "上次变更"
                if administrator(self.api, self.identity):
                    if candidate:
                        options["setup"] = "核对管理服务版本"
                    if all(x["status"] == "absent" for x in inventory["components"].values()):
                        options["revoke"] = "移除管理服务"
            description = describe(inventory, proposed, candidate)
            if not options:
                return description + "\n当前没有可执行的变更。"
            choice = self.choose(description + "\n只配置所列服务，不升级系统镜像。请逐项核对。", options)
            check(choice, "已取消本次设置。")
            if choice in ("setup", "revoke"):
                check(self.layouts() == layouts and (choice != "setup" or self.candidate(self.identity["manifest"])))
                self.admin(choice)
                if choice == "revoke":
                    check(self.api["system_inventory"]() is None, "管理服务仍在响应，请重新核对。")
                    return "管理端已报告撤销，请保留原登记和回退材料。"
                with service(self.api) as client:
                    return describe(client.inventory(), {})
            if choice != "apply":
                action, group = choice.split(":")
                changes = {group: action}
            with ExitStack() as stack:
                materials = None
                for group, action in changes.items():
                    current = {name: {"digest": item["digest"], "protocol": item["protocol"]}
                               for name, item in inventory["components"].items() if item["status"] == "enabled"}
                    need = action in ("install", "update")
                    digest = targets[group] if need else None
                    if action == "disable":
                        current.pop(group)
                    elif need:
                        current[group] = {"digest": digest, "protocol": 1}
                    # The protected rollback and repair images are protocol 1.
                    check(all(not layout or layout["protocol"]["min"] <= 1 <= layout["protocol"]["max"]
                              for layout in layouts) and self.api["component_compatibility"](layouts, current)["compatible"],
                          "与已选择、运行或回退版本不兼容。")
                    if need and materials is None:
                        materials = stack.enter_context(self.files(source))
                    inventory = self.change(inventory, group, action, digest, materials if need else [], layouts)
                    self.completed.append(ACTION[action] + GROUP[group])
            return describe(inventory, {}) + "\n已处理所选变更，请完整退出并重新进入 wDeck。"
