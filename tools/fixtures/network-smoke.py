#!/usr/bin/env python3
"""Local-only SMB fixture. Run from an isolated test folder next to network_smoke and synthetic RAR volumes."""

import glob
import os
import pathlib
import resource
import secrets
import shutil
import socket
import subprocess as sp
import tempfile
import time


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def mounted_read(temp, port):
    # Only this child sees the disposable, read-only guest mount.
    path = temp / "baseline"
    path.mkdir()
    script = """
set -eu
mount -t cifs //127.0.0.1/public "$1" -o "ro,nosuid,nodev,noexec,guest,username=guest,vers=3.0,port=$2"
trap 'umount "$1"' EXIT
dd if="$1/baseline.bin" of=/dev/null bs=256K
"""
    sp.run(
        [
            "sudo",
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "sh",
            "-ec",
            script,
            "baseline",
            path,
            str(port),
        ],
        check=True,
        timeout=20,
    )


def main():
    os.umask(0o077)
    cwd = pathlib.Path.cwd()
    with (
        tempfile.TemporaryDirectory(prefix="wdeck-smb-", dir="/var/tmp") as name,
        socket.socket() as stall,
    ):
        temp = pathlib.Path(name)
        create_only = bool(os.getenv("WD_CREATE_ONLY"))
        resume_only = bool(os.getenv("WD_RESUME"))
        share = temp / "share"
        game = share / "目录 #1%"
        (game / "nested").mkdir(parents=True)
        (game / "nested/data.bin").write_bytes(b"0123456789abcdef" * (1 if create_only or resume_only else 2 * 1024 * 1024))
        (share / "baseline.bin").hardlink_to(game / "nested/data.bin")
        (game / "game.exe").write_bytes(b"fixture")
        (share / "single.exe").write_bytes(b"synthetic")
        archive = temp / "archive"
        archive.mkdir()
        (archive / "single.exe").write_bytes(b"archive only")
        files = [] if create_only or resume_only else glob.glob("wdeck-synthetic.part*.rar")
        assert create_only or resume_only or len(files) == 4
        if resume_only:
            if os.getenv("WD_TEST_RAR_NETWORK"):
                fixture = pathlib.Path(os.environ["WD_TEST_RAR_NETWORK"])
                for volume in fixture.glob("network.part*.*"):
                    if volume.name != "network.part1.rar":
                        dst = share / volume.name
                        shutil.copyfile(volume, dst)
                        dst.chmod(0o644)
            # Guest access is limited to this read-only fixture. The sparse
            # probe exercises 64-bit offsets without reading the first 5 GiB.
            temp.chmod(0o755)
            share.chmod(0o755)
            probe = share / "probe.bin"
            with probe.open("wb") as output:
                output.write(b"head")
                output.seek(5 * 1024**3)
                output.write(b">>")
            recovery = share / "recovery"
            recovery.mkdir(mode=0o755)
            recovery.chmod(0o755)
            (recovery / "game.exe").write_bytes(b"MZsynthetic fixture")
            for index in range(1, 4):
                (recovery / f"part{index}.bin").write_bytes(bytes([64 + index]) * 1024**2)
            with (recovery / "part4.bin").open("wb") as output:
                output.write(b"fixture-start")
                output.seek(256 * 1024**2 - 3)
                output.write(b"end")
            for path in [probe, *recovery.iterdir()]:
                path.chmod(0o644)
        for f in files:
            shutil.copy(f, share / f)
        for d in ("private", "lock", "state", "cache", "pid", "ncalrpc", "logs"):
            (temp / d).mkdir()
        p = port()
        config = temp / "smb.conf"
        config.write_text(f"""[global]
server role = standalone server
interfaces = 127.0.0.1
bind interfaces only = yes
smb ports = {p}
hosts allow = 127.0.0.1
hosts deny = ALL
server min protocol = SMB2
disable netbios = yes
load printers = no
printing = bsd
printcap name = /dev/null
map to guest = Bad User
private dir = {temp}/private
lock directory = {temp}/lock
state directory = {temp}/state
cache directory = {temp}/cache
pid directory = {temp}/pid
ncalrpc dir = {temp}/ncalrpc
passdb backend = tdbsam:{temp}/private/passdb.tdb
log file = {temp}/logs/smb.log
[fixture]
path = {share}
read only = yes
valid users = armada
[archive]
path = {archive}
read only = yes
valid users = armada
[public]
path = {share}
read only = yes
guest ok = yes
force user = armada
""")
        if resume_only:
            config.write_text(config.read_text().split("[archive]")[0].replace(
                "valid users = armada", "guest ok = yes"
            ))
        if create_only:
            config.write_text(config.read_text().split("[public]")[0].replace(
                "map to guest = Bad User", "map to guest = Never\nrestrict anonymous = 2"
            ))
        stall.bind(("127.0.0.1", 0))
        stall.listen()
        secret = secrets.token_hex(18)
        try:
            if not resume_only:
                sp.run(
                    ["sudo", "-n", "smbpasswd", "-c", config, "-L", "-s", "-a", "armada"],
                    input=(secret + "\n") * 2,
                    text=True,
                    check=True,
                    stdout=sp.DEVNULL,
                )
                assert (temp / "private/passdb.tdb").is_file()
            command = ["sudo", "-n", "smbd", "-F"]
            if resume_only:
                command.append("--no-process-group")
            daemon = sp.Popen(
                [*command, "-s", config],
                stdin=sp.PIPE,
                start_new_session=True,
            )
            try:
                for _ in range(50):
                    if (temp / "pid/smbd.pid").exists():
                        break
                    time.sleep(0.1)
                time.sleep(0.3)
                assert daemon.poll() is None
                if os.getenv("WD_BASELINE"):
                    mounted_read(temp, p)
                env = dict(
                    os.environ,
                    WD_SMB_PORT=str(p),
                    WD_STALL_PORT=str(stall.getsockname()[1]),
                )
                if resume_only:
                    sp.run(
                        [cwd / "network_smoke"],
                        env=dict(env, WD_RESUME_SHARE=str(share)),
                        input="loopback-only\n", text=True, check=True, timeout=90,
                    )
                    return
                if create_only:
                    sp.run(
                        [cwd / "network_smoke"],
                        env=dict(env, WD_VAULT_DIR=str(temp / "vault")),
                        input=secret + "\n", text=True, check=True, timeout=60,
                    )
                    return
                if os.getenv("WD_VAULT"):
                    for phase in ("save", "cold", "stale", "change", "cold", "forget"):
                        if phase == "stale":
                            secret = secrets.token_hex(18)
                            sp.run(
                                ["sudo", "-n", "smbpasswd", "-c", config, "-L", "-s", "armada"],
                                input=(secret + "\n") * 2, text=True, check=True,
                                stdout=sp.DEVNULL,
                            )
                        sp.run(
                            [cwd / "network_smoke"],
                            env=dict(env, WD_VAULT_DIR=str(temp / "vault"), WD_VAULT_PHASE=phase),
                            input=secret + "\n", text=True, check=True, timeout=40,
                        )
                before = resource.getrusage(resource.RUSAGE_CHILDREN)
                started = time.monotonic()
                sp.run(
                    [cwd / "network_smoke"],
                    env=env,
                    input=secret + "\n",
                    text=True,
                    check=True,
                    timeout=145,
                )
                after = resource.getrusage(resource.RUSAGE_CHILDREN)
                print(
                    "duration",
                    round(time.monotonic() - started, 3),
                    "child CPU s",
                    round(
                        after.ru_utime
                        + after.ru_stime
                        - before.ru_utime
                        - before.ru_stime,
                        3,
                    ),
                    "max RSS KiB",
                    after.ru_maxrss,
                )
            finally:
                if daemon.poll() is None:
                    pidfile = temp / "pid/smbd.pid"
                    if pidfile.exists():
                        server = int(pidfile.read_text().strip())
                        assert server > 1 and str(config).encode() in pathlib.Path(
                            f"/proc/{server}/cmdline"
                        ).read_bytes().split(b"\0")
                        sp.run(
                            ["sudo", "-n", "kill", "-TERM", str(server)], check=False
                        )
                    else:
                        daemon.terminate()
                    daemon.wait(timeout=10)
        finally:
            assert temp.resolve().parent == pathlib.Path(
                "/var/tmp"
            ) and temp.name.startswith("wdeck-smb-")
            if os.geteuid() != 0:
                owner = f"{os.getuid()}:{os.getgid()}"
                sp.run(
                    ["sudo", "-n", "chown", "-R", "--no-dereference", owner, temp],
                    check=True,
                )


if __name__ == "__main__":
    main()
