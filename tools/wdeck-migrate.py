#!/usr/bin/python3
"""One-shot Armada desktop entry. All persistent changes go through the release tools."""
import os
from pathlib import Path
import runpy
import subprocess
import tempfile

TOOLS = Path(__file__).resolve().parent
ISSUE = runpy.run_path(str(TOOLS / "issue-release.py"))
API = ISSUE["API"]
SYSTEM = runpy.run_path(str(TOOLS / "migration-system.py"))
PUBLIC = TOOLS / "public.pem"
TITLE = "wDeck 安装与恢复"
ERRORS = {
    "system-state": "无法核实系统组件登记，请保留原文件并检查管理服务。",
    "busy": "请先退出 wDeck，等安装和恢复任务结束后再试。",
    "older": "设备已见过更高版本或同序号的其他内容。请取得更新的迁入工具和发行文件。",
    "expired": "签名已过期或系统时间不正确。请校准时间，取得有效的新版本。",
    "signature": "签名或公钥不符。请核对可信来源，保留设备原有登记。",
    "source": "读取发行文件失败。请检查所选文件夹，重新连接或下载后重试。",
    "size": "发行文件长度不符。请重新下载完整的三个文件。",
    "checksum": "安装包损坏或混版。请重新下载完整的三个文件。",
    "space": "存储空间不足。请释放空间后重试。",
    "changed": "版本或登记记录已变化。请重新打开工具，核对启动版本或选择离线恢复。",
    "conflict": "同名目录不属于本次安装。请保留目录并检查安装记录。",
    "incompatible": "设备、正式库、安装树或依赖不兼容。请先核对版本，勿手动改库或启动链接。",
    "no-fallback": "没有可供恢复的已登记版本。",
    "enrolled": "设备已有其他登记记录。请保留记录并核对原版工具和公钥。",
    "state": "无法核实更新记录。请检查原登记和文件权限，不要删除记录。",
    "unmanaged": "请在 Armada 掌机的普通用户桌面中启动，勿使用管理员或试用会话。",
    "malformed": "清单格式无法识别。请核对工具和发行文件版本。",
    "target": "发行标签或版本树不符。请选择与迁入工具同一版本的文件夹。",
    "install": "安装未完成。请核对文件、磁盘空间和依赖，再用同一工具重试。",
    "enroll": "无法确认新版会话、正式库和心跳。请进入新版本并从应用列表重试登记。",
    "enter": "未能进入 wDeck。请退出游戏、Steam 和嵌套桌面后从独立桌面再试。",
}
require = API["require"]


def dialog(*args):
    title = "选择三个发行文件所在的文件夹" if args[0] == "--getexistingdirectory" else TITLE
    result = subprocess.run(["/usr/bin/kdialog", "--title", title, *args],
                            capture_output=True, text=True)
    if result.returncode == 1:
        return None
    result.check_returncode()
    return result.stdout.removesuffix("\n")


def choose(prompt, options, *, prefer_full=False):
    choices = {**options, "cancel": "取消"} if prefer_full else {"cancel": "取消", **options}
    result = dialog("--menu", prompt, *(part for pair in choices.items() for part in pair))
    if result in (None, "cancel"):
        return None
    require(result in options, "changed")
    return result


def relay(*args):
    # The relay owns the operation deadline, locks, verification, commit and recovery.
    result = subprocess.run(["/usr/bin/python3", "-IB", TOOLS / "wdeck-update.py", *args],
                            stdin=subprocess.DEVNULL, capture_output=True)
    require(result.stdout, "changed")
    event = API["decode"](result.stdout.splitlines()[-1])
    require(result.returncode == 0, event.get("code", "changed"))
    return event


def recover():
    plan = relay("recover")
    require(plan.get("event") == "recovery")
    options = {plan[k]: "选回 " + plan[k] for k in ("target", "withdraw", "alternative") if k in plan}
    target = choose(f"下次启动 {plan['selected']}\n离线恢复只更改启动选择，保留登记与更新序号。", options)
    if not target:
        return None
    result = relay("recover", target)
    require(result == {"event": "recovered", "selected": target}, "changed")
    return f"已选回 {target}。请完整退出并重新进入 wDeck。"


def checked_selection(target, registered):
    with API["installation"](recovery=True) as base:
        journal = API["Journal"](base)
        if registered:
            journal.read_trusted()
            API["database_ready"](base, API["database_identity"](base))
            # A lost final write can leave the selected link ahead of current.
            # Journal.load owns this reconciliation, including tree verification.
            require(target in (journal.data["pending"], journal.data["current"]), "changed")
            journal.running = journal.data["active"]["tag"]
            require(journal.selected() == target["tag"], "changed")
            journal.load()
            require(journal.data["current"] == target, "changed")
        else:
            require(not os.path.lexists(journal.config), "changed")
            if os.path.lexists(API["library_path"](base)):
                API["database_ready"](base, API["database_identity"](base))
        release = journal.releases / target["tag"]
        API["validated"](release, target)
        require(journal.selected() == target["tag"], "changed")
        return release, registered and journal.data["active"] == target


def configure(setup, source=None, previous=""):
    try:
        message = setup.run(source, full=source is not None)
        return "\n\n".join(filter(None, (previous, message)))
    except SYSTEM["Deferred"] as error:
        message = str(error) + "\n" + SYSTEM["LATER"]
    except (OSError, ValueError, TypeError, ImportError, SystemExit, subprocess.SubprocessError, API["Failure"]):
        message = "请检查原始材料、登记、会话及管理服务。\n" + SYSTEM["LATER"]
    completed = "已完成以下变更\n" + "\n".join(setup.completed) if setup.completed else ""
    return "\n\n".join(filter(None, (previous, completed, message)))


def update(action, target, key, journal, setup=None):
    tag = target["tag"]
    folder = dialog("--getexistingdirectory", str(Path.home()))
    if not folder:
        return None
    source = Path(folder)
    folder = str(source)  # Some desktop choosers include a trailing slash.
    require(source.is_absolute() and API["valid_location"](folder) and source.resolve() == source, "source")
    with tempfile.TemporaryDirectory() as tmp:
        document, _ = API["manifest"]({"channel": "stable", "key": key}, Path(tmp), folder)
    require(document["kind"] == "wdeck-release-2" and API["release"](document) == target, "target")

    def done(message):
        return configure(setup, source, message) if setup else message

    if action == "direct":
        require(journal.state() == journal.data and journal.selected() == journal.data["active"]["tag"]
                and SYSTEM["available_target"](API, journal, target),
                "changed")
        result = relay("direct", folder, tag)
        require(result.get("event") == "status", "changed")
        if result.get("prepared") == tag:
            return done("新版已准备，尚未切换。完成设置后请回到更新中心继续安装。")
        if result["selected"] != tag:
            require(journal.data["active"]["tree"] == target["tree"]
                    and result["selected"] == journal.data["active"]["tag"], "changed")
            return "当前生效版内容相同，已更新签名记录。系统组件未变更。"
        checked_selection(target, True)
        return done(f"已选择 {tag}。请完整退出并重新进入 wDeck。首次启动失败可在此离线恢复。")
    try:
        if action == "install":
            with ISSUE["INSTALL"]["session_lock"]():
                library = API["library_path"](journal.base)
                if os.path.lexists(library):
                    API["database_ready"](journal.base, API["database_identity"](journal.base))
                ISSUE["onboard"]("install", source, PUBLIC, tag)
            return done("前端安装完成。请重新打开工具进入 wDeck，再从应用列表打开本工具，完成首次登记。")
        ISSUE["onboard"]("enroll", source, PUBLIC, tag)
        journal.read_trusted()
        require(journal.data["active"] == target and journal.trust["key"] == key, "changed")
        return "首次登记完成。请在系统更新中检查 wDeck 更新。"
    except (SystemExit, subprocess.CalledProcessError):
        raise API["Failure"](action) from None


def migrate():
    require(os.getuid() and os.getuid() == os.geteuid() and API["TARGET"] == ISSUE["ARM"]
            and os.getenv("WDECK_TRIAL") != "1", "unmanaged")
    target = API["decode"](API["read_regular"](TOOLS / "target.json", 1024))
    API["validate_release"](target)
    key = API["key_bytes"](API["read_regular"](PUBLIC, 1024))
    journal = API["Journal"](Path.home().resolve() / ".local/share/wdeck")
    registered = os.path.lexists(journal.config)
    tag = target["tag"]
    options = {}
    prompt = f"目标 {tag}\n请确认已独立核验工具包并备份游戏库和存档。"
    if registered:
        journal.read_trusted()
        selected = journal.selection_link()[0]
        prompt += f"\n最近生效 {journal.data['active']['tag']}　下次启动 {selected}"
        if not SYSTEM["available_target"](API, journal, target):
            prompt += "\n请先在更新中心核对并完成上次清理。"
        elif selected == tag:
            options["check"] = "核对已选择的版本"
        elif selected != journal.data["active"]["tag"]:
            prompt += "\n已有待生效版本，请先完整重登或撤回。"
        elif target["serial"] < journal.data["high"]:
            prompt += "\n" + ERRORS["older"]
        elif journal.trust["key"] == key and journal.trust["channel"] == "stable":
            options["direct"] = "迁入此版本，保留现有登记和更新来源"
        else:
            prompt += "\n公钥或通道不符，无法迁入。"
        options["recover"] = "离线恢复或撤回"
    else:
        link = journal.base / "current"
        selected = journal.selection_link()[0] if os.path.lexists(link) else None
        fingerprint = API["digest"](bytes.fromhex(key))
        prompt += f"\n请核对发行公钥指纹（SHA-256）\n{fingerprint[:32]}\n{fingerprint[32:]}"
        if os.path.lexists(journal.file):
            require(journal.state()["active"] == target and selected == tag, "enrolled")
        if selected == tag:
            options["enroll"] = "在新版运行时首次登记，使用官方稳定更新"
        else:
            prompt += "\n尚未登记。全新安装会尝试开启开机进入 wDeck，登记前的版本不纳入签名回退。"
            options["install"] = "安装并选择此版本"
    if selected == tag and not os.getenv("WDECK_APP_RUN_ID"):
        options["enter"] = "从独立桌面进入 wDeck"
    action = "direct" if registered else "install"
    setup = None
    if SYSTEM["desktop"]():
        setup = SYSTEM["Setup"](API, TOOLS, journal, target, key, choose, dialog)
        if action in options:
            options[action] = "仅安装前端" if not registered else "仅迁入前端，保留原登记"
            try:
                available = SYSTEM["administrator"](API, setup.identity) or API["system_inventory"]() is not None
            except API["Failure"]:
                available = False
            if available:
                options = {"full": "完整安装（推荐）" if not registered else "迁入并完成设置（推荐）", **options}
                prompt += "\n完整安装会核对电源与散热服务和 Armada 系统更新服务，再逐项确认。"
            else:
                prompt += "\n" + SYSTEM["NO_ADMIN"]
        if setup.applies(selected, registered):
            options["components"] = "完成设置、修复或移除系统组件"
    elif action in options:
        prompt += "\n仅安装前端。系统组件需在独立 Plasma 桌面完成设置。"
    action = choose(prompt, options, prefer_full="full" in options)
    if not action:
        return None
    if action == "full":
        return update("direct" if registered else "install", target, key, journal, setup)
    if action == "components":
        return configure(setup)
    if action == "recover":
        return recover()
    if action in ("check", "enter"):
        release, active = checked_selection(target, registered)
        if action == "check":
            return f"{tag} 已确认生效。" if active else f"{tag} 已选择，尚未生效。请完整重登。"
        result = subprocess.run([release / "platform/armada/enter", "--desktop"])
        require(result.returncode == 0, "enter")
        return None
    return update(action, target, key, journal)


def main():
    os.umask(0o077)
    os.environ["PATH"] = "/usr/bin:/bin"
    try:
        message = migrate()
    except SYSTEM["Deferred"] as failure:
        message = str(failure)
    except BlockingIOError:
        message = ERRORS["busy"]
    except API["Failure"] as failure:
        message = ERRORS.get(str(failure), ERRORS["install"])
    except (OSError, TypeError, ValueError, SystemExit, subprocess.SubprocessError):
        message = "无法核实工具、文件或更新记录。请保留原文件，核对权限和工具包完整性后重试。"
    else:
        if message:
            dialog("--msgbox", message)
        return
    dialog("--error", message)


if __name__ == "__main__":
    main()
