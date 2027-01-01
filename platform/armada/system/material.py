"""Bounded transfer into the system service's private update workspace."""
import base64
import fcntl
import hashlib
import os
import shutil
import stat

LIMIT = 128 * 1024
GROUPS = ("armada-update", "power")


def check(ok, reason="invalid"):
    if not ok:
        raise RuntimeError(reason)


def private_directory(path):
    for parent in (*reversed(path.parents), path):
        info = parent.lstat()
        check(stat.S_ISDIR(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022,
              "unsafe directory")


def read_file(path, mode, limit=LIMIT):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        check(stat.S_ISREG(info.st_mode) and info.st_nlink == 1
              and info.st_uid == os.geteuid() and info.st_gid == os.getegid()
              and stat.S_IMODE(info.st_mode) == mode and 0 < info.st_size <= limit, "conflict")
        data = stream.read(limit + 1)
        check(len(data) == info.st_size, "changed")
        return data


def copy_fd(fd, path, maximum):
    check(fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY)
    before = os.fstat(fd)
    check(stat.S_ISREG(before.st_mode) and 0 < before.st_size <= maximum, "size")
    checksum = hashlib.sha256()
    with path.open("xb") as output:
        offset = 0
        while offset < before.st_size:
            chunk = os.pread(fd, min(before.st_size - offset, 256 * 1024), offset)
            check(chunk, "changed")
            output.write(chunk)
            checksum.update(chunk)
            offset += len(chunk)
        after = os.fstat(fd)
        check((after.st_size, after.st_mtime_ns, after.st_ctime_ns)
              == (before.st_size, before.st_mtime_ns, before.st_ctime_ns), "changed")
    return offset, checksum.hexdigest()


def pack(files):
    return {name: base64.b64encode(data).decode("ascii") for name, data in files.items()}


def unpack(files):
    return {name: base64.b64decode(data, validate=True) for name, data in files.items()}


class Material:
    """The private root and trusted code are fixed at installation, never supplied over IPC."""

    def __init__(self, api, trust, root, adapters):
        self.api = api
        self.install = api["INSTALL"]
        self.root = root
        self.trust = trust
        self.adapters = adapters
        check(set(trust) == api["TRUST"] | {"legacy"}
              and trust["source"] == api["GITHUB_RELEASES"] and trust["channel"] == "stable"
              and trust["target"] == api["TARGETS"]["aarch64"]
              and trust["legacy"].keys() <= set(GROUPS)
              and all(api["HEX"].fullmatch(value) for value in trust["legacy"].values()))
        key = bytes.fromhex(trust["key"])
        check(key.startswith(api["ED25519"]) and len(key) == len(api["ED25519"]) + 32)
        for name, adapter in adapters.items():
            expected = self.install["SYSTEM_COMPONENTS"][name]
            check(adapter.targets.keys() == expected and len({path for path, _ in adapter.targets.values()}) == len(expected))
            check(all(path.is_absolute() and mode in (0o644, 0o755)
                      for path, mode in adapter.targets.values()))
        self.identity = api["digest"](api["encode"](trust))

    def image(self, name, files):
        if not files:
            return None
        check(files.keys() == self.adapters[name].targets.keys(), "incomplete group")
        self.adapters[name].validate(files)
        records = []
        for key, data in sorted(files.items()):
            check(0 < len(data) <= LIMIT)
            records.append(dict(path=key, size=len(data), mode=self.install["file_mode"](key),
                                sha256=self.api["digest"](data)))
        modes = {key: mode for key, (_, mode) in self.adapters[name].targets.items()}
        return dict(digest=self.install["component_digest"](records), files=pack(files),
                    uid=os.geteuid(), gid=os.getegid(), modes=modes)

    def verified(self, name, image):
        if image is None:
            return {}
        files = unpack(image["files"])
        check(self.image(name, files) == image, "unverified rollback")
        return files

    def receive(self, name, fds, state):
        check(len(fds) == 3)
        scratch = self.root / "incoming"
        self.clear()
        scratch.mkdir(mode=0o700)
        try:
            source = scratch / "source"
            source.mkdir(mode=0o700)
            copy_fd(fds[0], source / "release.json", self.api["MAX_MANIFEST"])
            copy_fd(fds[1], source / "release.sig", 64)
            doc, stamp = self.api["manifest"](self.trust, scratch, str(source),
                                              expected_target=self.trust["target"])
            check(doc["kind"] == "wdeck-release-2" and (doc["serial"] > state["high"] or
                  doc["serial"] == state["high"] and stamp == state["seen"]), "older")
            self.api["check_space"](self.root, doc["size"])
            archive = scratch / "package"
            check(copy_fd(fds[2], archive, doc["size"]) == (doc["size"], doc["sha256"]), "changed")
            tree = scratch / "tree"
            tree.mkdir(mode=0o700)
            with archive.open("rb") as stream:
                _, records, layout = self.install["inspect_archive"](stream, tree)
            check(layout and layout["target"] == doc["target"]
                  and records["SHA256SUMS"]["sha256"] == doc["tree"])
            group = next((item for item in layout["components"] if item["id"] == name), None)
            check(group and group["activation"] == "relogin", "unavailable")
            files = {key: read_file(tree / key, self.install["file_mode"](key) & 0o700)
                     for key in self.adapters[name].targets}
            if name == "power":
                check(self.adapters[name].managed(files), "requires managed power lease")
            image = self.image(name, files)
            check(image["digest"] == group["digest"])
            return image, doc, stamp
        finally:
            self.clear()

    def clear(self):
        # Reserved exclusively by this service under its process lock. A
        # terminated receipt can leave a partial archive or tree here.
        scratch = self.root / "incoming"
        if os.path.lexists(scratch):
            info = scratch.lstat()
            check(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid()
                  and stat.S_IMODE(info.st_mode) == 0o700 and shutil.rmtree.avoids_symlink_attacks)
            shutil.rmtree(scratch)
