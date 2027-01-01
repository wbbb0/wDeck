#!/usr/bin/python3
"""Install or remove user-local Plasma shortcuts. Never edit an existing foreign file."""
import argparse
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import tempfile


def check(result, reason):
    if not result:
        raise SystemExit(reason)


def xdg_location(home, key, default):
    value = os.environ.get(key) if home == Path.home().resolve() else None
    path = Path(value) if value and Path(value).is_absolute() else home / default
    check(path.is_relative_to(home) and path.resolve() == path, "unsafe XDG path")
    return path


def folders(home):
    result = [xdg_location(home, "XDG_DATA_HOME", ".local/share") / "applications"]
    desktop = home / "Desktop"
    dirs = xdg_location(home, "XDG_CONFIG_HOME", ".config") / "user-dirs.dirs"
    if dirs.is_file() and not dirs.is_symlink() and dirs.stat().st_size <= 65536:
        for line in dirs.read_text().splitlines():
            if not line.strip().startswith("XDG_DESKTOP_DIR="):
                continue
            # Directory settings are data. Never source shell fragments.
            words = shlex.split(line.split("=", 1)[1], comments=True)
            if len(words) != 1:
                break
            value = words[0]
            desktop = home / value[6:] if value.startswith("$HOME/") else Path(value)
            break
    if (desktop != home and desktop.is_relative_to(home) and desktop.is_dir()
            and desktop.resolve() == desktop and desktop not in result):
        result.append(desktop)
    return result


LAUNCHER = b"""#!/usr/bin/bash
set -eu
export PATH=/usr/bin:/bin
root=$(dirname -- "$(realpath -e -- "${BASH_SOURCE[0]}")")
current=$(realpath -e -- "$root/current" 2>/dev/null) || current=
if [[ -n "$current" && ${current%/*} == "$root/releases" ]] &&
    cd -- "$current" && [[ -x platform/armada/enter && ! -L platform/armada/enter ]] &&
    grep -qF -- '--from-plasma' platform/armada/enter &&
    grep -qF -- '--desktop' platform/armada/enter &&
    sha256sum --status --check SHA256SUMS; then
    exec "$current/platform/armada/enter" --desktop
fi
kdialog --title wDeck --sorry 'Desktop entry unavailable. Select a compatible wDeck release.'
exit 1
"""


def shortcut(home):
    # Do not interpolate values into a shell, desktop field codes or URLs.
    check(re.fullmatch(r"/[A-Za-z0-9_./-]+", str(home)), "unsupported home path")
    command = home / ".local/share/wdeck/start-desktop"
    data = f"""[Desktop Entry]
Type=Application
Name=wDeck
Name[zh_CN]=进入 wDeck
Comment=Log out of Plasma and start wDeck once
Comment[zh_CN]=退出桌面并进入本次 wDeck 会话
Icon=applications-games
Exec={command}
TryExec={command}
Terminal=false
OnlyShowIn=KDE;
Categories=System;
StartupNotify=false
X-wDeck-Shortcut=1
"""
    return data.encode()


def plan(home, remove=False, *, inspect=False):
    home = home.resolve(strict=True)
    root = home / ".local/share/wdeck"
    if not remove:
        current = (root / "current").resolve(strict=True)
        check(current.parent == root / "releases", "unexpected release path")
        wrapper = current / "platform/armada/enter"
        check(wrapper.is_file() and not wrapper.is_symlink() and os.access(wrapper, os.X_OK) and
              b"--from-plasma" in wrapper.read_bytes() and b"--desktop" in wrapper.read_bytes(),
              "install a desktop-capable version first")
    targets = []
    items = [(root / "start-desktop", LAUNCHER)]
    items += [(directory / "wdeck-session.desktop", shortcut(home)) for directory in folders(home)]
    for path, data in items:
        directory = path.parent
        check(directory.resolve() == directory, "unexpected desktop directory")
        if not directory.exists():
            if remove:
                continue
            if inspect:
                targets.append((path, data))
                continue
            directory.mkdir(parents=True, mode=0o700)
        st = directory.lstat()
        check(stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid() and not st.st_mode & 0o022,
              "unsafe desktop directory")
        if path.is_symlink() or path.exists():
            st = path.lstat()
            check(stat.S_ISREG(st.st_mode) and st.st_nlink == 1 and st.st_uid == os.getuid() and
                  not st.st_mode & 0o022 and st.st_size == len(data) and path.read_bytes() == data,
                  "an unrelated file already uses the wDeck shortcut name")
            if remove:
                targets.append((path, data))
            else:
                check(st.st_mode & 0o100, "existing shortcut is not executable")
        elif not remove:
            targets.append((path, data))
    return targets, len(items)


def status(home):
    try:
        missing, total = plan(home, inspect=True)
    except (OSError, ValueError, SystemExit):
        return "conflict"
    if not missing:
        return "installed"
    return "absent" if len(missing) == total else "incomplete"


def apply(home, remove):
    os.umask(0o077)
    targets, _ = plan(home, remove)
    for path, data in (reversed(targets) if remove else targets):
        if remove:
            path.unlink()
        else:
            with tempfile.TemporaryDirectory(dir=path.parent, prefix=".wdeck-entry-") as temp:
                staged = Path(temp) / path.name
                staged.write_bytes(data)
                staged.chmod(0o700)
                if path.suffix == ".desktop" and Path("/usr/bin/desktop-file-validate").is_file():
                    subprocess.run(["/usr/bin/desktop-file-validate", staged], check=True, timeout=5)
                os.link(staged, path, follow_symlinks=False)
    print("Removed" if remove else "Installed", len(targets), "wDeck desktop files")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument("--remove", action="store_true")
    mode.add_argument("--status", action="store_true")
    options = cli.parse_args()
    if options.status:
        print(status(Path.home()))
    else:
        apply(Path.home(), options.remove)
