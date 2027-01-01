use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

mod btrfs;
pub(crate) use btrfs::filesystem_uuid;
pub use btrfs::BtrfsVolume;

const MUST_STAY_ON_MOUNT: u64 = 0x01;
const NO_SYMLINKS: u64 = 0x04;
const BENEATH: u64 = 0x08;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    device: u64,
    inode: u64,
    filesystem: [u8; 8],
}

impl Identity {
    pub fn of(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        let mut stats = MaybeUninit::<libc::statfs>::uninit();
        // fstatfs initializes the structure when it succeeds.
        check(unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) })?;
        let stats = unsafe { stats.assume_init() };
        // Linux fsid_t contains two 32-bit integers. Treat this only as an
        // opaque filesystem identity, independent of host byte order.
        let filesystem = unsafe { (&raw const stats.f_fsid).cast::<[u8; 8]>().read_unaligned() };
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            filesystem,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            mode: metadata.mode(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    pub(crate) fn same_after_remount(&self, previous: Self) -> bool {
        *self
            == Self {
                device: self.device,
                ..previous
            }
    }

    pub(crate) fn same_after_rename(&self, previous: Self) -> bool {
        *self
            == Self {
                device: self.device,
                changed: self.changed,
                ..previous
            }
    }

    pub(crate) fn portable_metadata(&self) -> (u32, i64, i64) {
        (self.mode & 0o777, self.modified.0, self.modified.1)
    }

    pub(crate) fn object(&self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

pub struct Dir(File);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MountClass {
    Local,
    Network,
    Unsupported,
}

pub(crate) fn classify_filesystem(name: &str) -> MountClass {
    match name {
        "ext2" | "ext3" | "ext4" | "btrfs" | "f2fs" | "xfs" | "zfs" | "bcachefs" | "vfat"
        | "msdos" | "exfat" | "ntfs3" | "ntfs" | "tmpfs" | "overlay" => MountClass::Local,
        "cifs" | "smb3" | "smbfs" | "nfs" | "nfs4" | "9p" | "afs" | "ceph" | "coda"
        | "glusterfs" | "lustre" | "autofs" => MountClass::Network,
        value if value == "fuse" || value.starts_with("fuse.") => MountClass::Network,
        _ => MountClass::Unsupported,
    }
}

pub(crate) struct MountRecord<'a> {
    pub device: (u32, u32),
    pub root: &'a [u8],
    pub point: &'a [u8],
    pub filesystem: &'a str,
    pub source: &'a [u8],
}

pub(crate) fn mount_records(table: &[u8]) -> impl Iterator<Item = (u64, MountRecord<'_>)> {
    table.split(|byte| *byte == b'\n').filter_map(|line| {
        let mut fields = line.split(|byte| *byte == b' ');
        let id = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        let _parent = fields.next()?;
        let device = std::str::from_utf8(fields.next()?).ok()?.split_once(':')?;
        let root = fields.next()?;
        let point = fields.next()?;
        fields.find(|field| *field == b"-")?;
        Some((
            id,
            MountRecord {
                device: (device.0.parse().ok()?, device.1.parse().ok()?),
                root,
                point,
                filesystem: std::str::from_utf8(fields.next()?).ok()?,
                source: fields.next()?,
            },
        ))
    })
}

fn mount_record(table: &[u8], id: u64) -> Option<MountRecord<'_>> {
    mount_records(table).find_map(|(key, record)| (key == id).then_some(record))
}

pub(crate) fn mount_id(fd: BorrowedFd<'_>) -> io::Result<u64> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    info.lines()
        .find_map(|line| {
            line.strip_prefix("mnt_id:")
                .and_then(|value| value.trim().parse().ok())
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mount identity unavailable"))
}

/// Bounded snapshot of the current mount namespace. Includes bind mounts
/// that do not produce inotify events in the directory they cover.
pub(crate) fn mount_snapshot() -> io::Result<(Vec<u8>, [u8; 32])> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    const MOUNTINFO_BYTES: u64 = 2 * 1024 * 1024;
    let mut table = Vec::new();
    File::open("/proc/self/mountinfo")?
        .take(MOUNTINFO_BYTES + 1)
        .read_to_end(&mut table)?;
    if table.is_empty() || table.len() as u64 > MOUNTINFO_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let epoch = Sha256::digest(&table).into();
    Ok((table, epoch))
}

fn with_mount<T>(file: &File, f: impl FnOnce(MountRecord<'_>) -> io::Result<T>) -> io::Result<T> {
    use std::io::Read;
    let id = mount_id(file.as_fd())?;
    let mut table = Vec::new();
    const LIMIT: u64 = 16 * 1024 * 1024;
    File::open("/proc/self/mountinfo")?
        .take(LIMIT)
        .read_to_end(&mut table)?;
    let record = mount_record(&table, id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "opened mount is unavailable in mountinfo",
        )
    })?;
    f(record)
}

pub(crate) fn file_mount_class(file: &File) -> io::Result<MountClass> {
    with_mount(file, |record| Ok(classify_filesystem(record.filesystem)))
}

pub(crate) fn mount_path(value: &[u8]) -> io::Result<PathBuf> {
    let mut output = Vec::with_capacity(value.len());
    let mut chars = value.iter().copied();
    while let Some(value) = chars.next() {
        if value != b'\\' {
            output.push(value);
            continue;
        }
        let parse_escape = |next: Option<u8>| {
            next.filter(|byte| (b'0'..=b'7').contains(byte))
                .map(|byte| byte - b'0')
        };
        let value = parse_escape(chars.next())
            .zip(parse_escape(chars.next()))
            .zip(parse_escape(chars.next()))
            .and_then(|((first, second), third)| {
                u8::try_from(u16::from(first) * 64 + u16::from(second) * 8 + u16::from(third)).ok()
            })
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid mount path escape")
            })?;
        output.push(value);
    }
    Ok(PathBuf::from(OsStr::from_bytes(&output)))
}

fn volume_uuid(device: (u32, u32)) -> io::Result<String> {
    // Consult udev's block filesystem IDs using the device of the open mount.
    // A recycled /dev node, or a mount's textual source, is not a stable ID.
    let entries = std::fs::read_dir("/dev/disk/by-uuid")?;
    let mut found = None;
    for entry in entries {
        let entry = entry?;
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_block_device()
            || (libc::major(meta.rdev()), libc::minor(meta.rdev())) != device
        {
            continue;
        }
        if found.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "local volume UUID is ambiguous",
            ));
        }
        found = entry
            .file_name()
            .into_string()
            .ok()
            .map(|uuid| uuid.to_ascii_lowercase());
    }
    found.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "local volume UUID is unavailable",
        )
    })
}

/// Persistent identity of one directory on a supported local volume.
///
/// Never persist a transient device number or mount ID.
/// Directory birth time supplements the inode when the filesystem exposes it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RootIdentity {
    filesystem_type: u32,
    filesystem_id: [u8; 8],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume_uuid: Option<String>,
    inode: u64,
    birth_time: Option<(i64, i64)>,
}

impl RootIdentity {
    pub fn capture(path: &Path) -> io::Result<Self> {
        // O_PATH avoids opening a terminal untriggered autofs map.
        Self::from_dir(&Dir::open_flags(path, libc::O_PATH, true)?)
    }

    /// Birth time distinguishes an inode from a replacement that reused it.
    pub fn supports_relocation(&self) -> bool {
        self.birth_time.is_some()
    }

    /// Whether two historical registrations recorded the same volume.
    pub fn same_volume(&self, other: &Self) -> bool {
        self.filesystem_type == other.filesystem_type
            && self.filesystem_id == other.filesystem_id
            && self.volume_uuid == other.volume_uuid
    }

    pub fn open_verified(&self, path: &Path) -> io::Result<Dir> {
        let directory = Self::open_local_dir(path)?;
        if Self::from_dir(&directory)? != *self {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "installation directory or volume changed",
            ));
        }
        Ok(directory)
    }

    pub(crate) fn open_local_dir(path: &Path) -> io::Result<Dir> {
        let handle = Dir::open_flags(path, libc::O_PATH, true)?;
        Dir::from_file(File::open(Dir::descriptor_path(&handle.0))?)
    }

    pub fn from_dir(dir: &Dir) -> io::Result<Self> {
        Self::from_file(&dir.0)
    }

    /// Durable publication evidence for a pinned local file or directory.
    pub fn from_file(file: &File) -> io::Result<Self> {
        let volume_uuid = with_mount(file, |mount| {
            match classify_filesystem(mount.filesystem) {
                MountClass::Local => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "library requires a supported local filesystem",
                    ))
                }
            }
            match mount.filesystem {
                // Btrfs is normalized below. Others supply a kernel identity
                // for the volume, or for the lifetime of a temporary mount.
                "ext2" | "ext3" | "ext4" | "btrfs" | "zfs" | "tmpfs" | "overlay" => Ok(None),
                _ => volume_uuid(mount.device).map(Some).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "local volume UUID is unavailable",
                    )
                }),
            }
        })?;
        let metadata = file.metadata()?;
        let mut stats = MaybeUninit::<libc::statfs>::uninit();
        check(unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) })?;
        let stats = unsafe { stats.assume_init() };
        let filesystem_id = if stats.f_type as u32 == libc::BTRFS_SUPER_MAGIC as u32 {
            btrfs::stable_id(file)?
        } else if volume_uuid.is_some() {
            [0; 8]
        } else {
            unsafe { (&raw const stats.f_fsid).cast::<[u8; 8]>().read_unaligned() }
        };
        if (volume_uuid.is_none() && filesystem_id == [0; 8]) || metadata.ino() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "local volume has no usable filesystem identity",
            ));
        }
        let birth_time = metadata.created().ok().and_then(|time| {
            let since_epoch = time.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some((
                i64::try_from(since_epoch.as_secs()).ok()?,
                i64::from(since_epoch.subsec_nanos()),
            ))
        });
        Ok(Self {
            filesystem_type: stats.f_type as u32,
            filesystem_id,
            volume_uuid,
            inode: metadata.ino(),
            birth_time,
        })
    }
}

fn file_from_fd(fd: libc::c_long) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // Each caller transfers a newly opened descriptor.
        Ok(unsafe { File::from_raw_fd(fd as libc::c_int) })
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn component(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid path component",
        ));
    }
    CString::new(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

pub(crate) fn open_component(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    flags: i32,
    mode: u32,
    stay: bool,
) -> io::Result<File> {
    let name = component(name)?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
        mode: u64::from(mode),
        resolve: BENEATH | NO_SYMLINKS | if stay { MUST_STAY_ON_MOUNT } else { 0 },
    };
    // name and how remain valid for this call. Resolution stays relative
    // to the already opened parent directory.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &how,
            mem::size_of::<OpenHow>(),
        )
    };
    file_from_fd(fd)
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_flags(path, libc::O_RDONLY, false)
    }

    fn open_flags(path: &Path, flags: i32, local_only: bool) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute path",
            ));
        }
        let mut parent = Self(File::open("/")?);
        let mut last_mount = None;
        for part in path.components() {
            match part {
                Component::RootDir => {}
                Component::Normal(name) => {
                    // An explicitly selected absolute location can be a
                    // mount point. Descendants within it stay on its mount.
                    parent = Self(open_component(
                        parent.0.as_fd(),
                        name,
                        flags | libc::O_DIRECTORY,
                        0,
                        false,
                    )?);
                    if local_only {
                        let id = parent.mount_id()?;
                        if last_mount != Some(id)
                            && file_mount_class(&parent.0)? != MountClass::Local
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "library requires a supported local filesystem",
                            ));
                        }
                        last_mount = Some(id);
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unsafe absolute path",
                    ))
                }
            }
        }
        Ok(parent)
    }

    pub fn from_file(file: File) -> io::Result<Self> {
        if !file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "expected directory",
            ));
        }
        Ok(Self(file))
    }

    pub(crate) fn duplicate_file(&self) -> io::Result<File> {
        self.0.try_clone()
    }

    pub fn clone_handle(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    pub fn identity(&self) -> io::Result<Identity> {
        Identity::of(&self.0)
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        self.0.metadata()
    }

    /// Only filesystems with locally maintained inode times and identities
    /// qualify for a live stamp proof. This is narrower than MountClass::Local.
    pub(crate) fn supports_live_stamps(&self) -> bool {
        with_mount(&self.0, |record| {
            Ok(matches!(
                record.filesystem,
                "ext4" | "btrfs" | "f2fs" | "xfs" | "tmpfs"
            ))
        })
        .unwrap_or(false)
    }

    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        Ok(Self(open_component(
            self.0.as_fd(),
            name,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
            true,
        )?))
    }

    pub(crate) fn probe_child(&self, name: &OsStr) -> io::Result<File> {
        open_component(self.0.as_fd(), name, libc::O_PATH, 0, true)
    }

    pub fn read(&self, name: &OsStr) -> io::Result<File> {
        self.read_at(name, true)
    }

    pub fn read_at(&self, name: &OsStr, stay: bool) -> io::Result<File> {
        self.read_at_checked(name, stay, false)
    }

    pub(crate) fn read_local_at(&self, name: &OsStr) -> io::Result<File> {
        self.read_at_checked(name, false, true)
    }

    fn read_at_checked(&self, name: &OsStr, stay: bool, local_only: bool) -> io::Result<File> {
        // Reject special types and untrusted mounts before opening for I/O.
        let probe = open_component(self.0.as_fd(), name, libc::O_PATH, 0, stay)?;
        if local_only && file_mount_class(&probe)? != MountClass::Local {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "expected a local source",
            ));
        }
        let metadata = probe.metadata()?;
        if !(metadata.is_file() || metadata.is_dir()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported file type",
            ));
        }
        let file = File::open(Self::descriptor_path(&probe))?;
        if Stamp::of(&file.metadata()?) != Stamp::of(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file changed while opening",
            ));
        }
        Ok(file)
    }

    pub fn create_file(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        open_component(
            self.0.as_fd(),
            name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            mode,
            true,
        )
    }

    pub fn create_unnamed_file(&self, mode: u32) -> io::Result<File> {
        file_from_fd(
            unsafe {
                libc::openat(
                    self.raw_fd(),
                    c".".as_ptr(),
                    libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
                    mode,
                )
            }
            .into(),
        )
    }

    pub fn link_unnamed_file(&self, file: &File, name: &OsStr) -> io::Result<()> {
        let name = component(name)?;
        let descriptor = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        check(unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                descriptor.as_ptr(),
                self.raw_fd(),
                name.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        })
    }

    pub fn mkdir(&self, name: &OsStr, mode: u32) -> io::Result<Self> {
        let path = component(name)?;
        check(unsafe { libc::mkdirat(self.0.as_raw_fd(), path.as_ptr(), mode) })?;
        self.child(name)
    }

    pub fn ensure_child(&self, name: &OsStr, mode: u32) -> io::Result<Self> {
        match self.mkdir(name, mode) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => self.child(name),
            result => result,
        }
    }

    pub fn follow_parent(path: &Path) -> io::Result<(Self, OsString)> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path has no leaf component")
        })?;
        Ok((Self::open(parent)?, name.to_os_string()))
    }

    pub fn path_parent(&self, path: &Path, create: bool) -> io::Result<(Self, OsString)> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path has no leaf component")
        })?;
        let mut dir = self.clone_handle()?;
        for part in path.parent().into_iter().flat_map(Path::components) {
            let Component::Normal(part) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected relative path",
                ));
            };
            dir = if create {
                match dir.mkdir(part, 0o755) {
                    Ok(child) => {
                        dir.sync()?;
                        child
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        dir.child(part)?
                    }
                    Err(error) => return Err(error),
                }
            } else {
                dir.child(part)?
            };
        }
        Ok((dir, name.to_os_string()))
    }

    pub fn read_path(&self, path: &Path) -> io::Result<File> {
        let (parent, name) = self.path_parent(path, false)?;
        parent.read(&name)
    }

    pub(crate) fn metadata_path(&self, path: &Path) -> io::Result<Metadata> {
        let (parent, name) = self.path_parent(path, false)?;
        open_component(parent.0.as_fd(), &name, libc::O_PATH, 0, true)?.metadata()
    }

    pub fn entries(&self, max: usize) -> io::Result<Vec<OsString>> {
        let mut names = Vec::new();
        for item in self.read_dir()? {
            if names.len() >= max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many directory entries",
                ));
            }
            names.push(item?.file_name());
        }
        names.sort_unstable();
        Ok(names)
    }

    pub fn read_dir(&self) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(self.descriptor_location())
    }

    /// Process-local path to this open directory. Keep the handle alive until
    /// the call consuming the path (e.g. inotify_add_watch) returns.
    pub fn descriptor_location(&self) -> PathBuf {
        Self::descriptor_path(&self.0)
    }

    pub(crate) fn descriptor_path(file: &File) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    pub fn has_name(&self, name: &OsStr) -> io::Result<bool> {
        let name = component(name)?;
        let mut stats = MaybeUninit::<libc::stat>::uninit();
        let result = unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                stats.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        match check(result) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn rename_noreplace(&self, from: &OsStr, destination: &Self, to: &OsStr) -> io::Result<()> {
        let from = component(from)?;
        let to = component(to)?;
        check(unsafe {
            libc::renameat2(
                self.0.as_raw_fd(),
                from.as_ptr(),
                destination.0.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        })
    }

    pub fn rename_exchange(&self, from: &OsStr, destination: &Self, to: &OsStr) -> io::Result<()> {
        let from = component(from)?;
        let to = component(to)?;
        check(unsafe {
            libc::renameat2(
                self.0.as_raw_fd(),
                from.as_ptr(),
                destination.0.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        })
    }

    pub fn unlink(&self, name: &OsStr, directory: bool) -> io::Result<()> {
        let name = component(name)?;
        check(unsafe {
            libc::unlinkat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                if directory { libc::AT_REMOVEDIR } else { 0 },
            )
        })
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    pub fn mount_id(&self) -> io::Result<u64> {
        mount_id(self.0.as_fd())
    }

    pub(crate) fn local_mount_point(&self) -> io::Result<PathBuf> {
        with_mount(&self.0, |record| {
            if classify_filesystem(record.filesystem) != MountClass::Local {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "expected local volume",
                ));
            }
            mount_path(record.point)
        })
    }

    pub(crate) fn local_mount_path(&self) -> io::Result<((u32, u32), PathBuf)> {
        with_mount(&self.0, |record| {
            if classify_filesystem(record.filesystem) != MountClass::Local {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "directory is not on a local mount",
                ));
            }
            let path = std::fs::read_link(Self::descriptor_path(&self.0))?;
            if path.as_os_str().as_bytes().ends_with(b" (deleted)") {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "directory is no longer linked",
                ));
            }
            let point = mount_path(record.point)?;
            let relative = path.strip_prefix(point).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory is outside its mount point",
                )
            })?;
            Ok((record.device, mount_path(record.root)?.join(relative)))
        })
    }

    pub(crate) fn raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    pub(crate) fn filesystem_stats(&self) -> io::Result<libc::statvfs> {
        let mut stats = MaybeUninit::<libc::statvfs>::uninit();
        check(unsafe { libc::fstatvfs(self.0.as_raw_fd(), stats.as_mut_ptr()) })?;
        Ok(unsafe { stats.assume_init() })
    }

    pub fn available(&self) -> io::Result<u64> {
        let stats = self.filesystem_stats()?;
        Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
    }

    pub fn check_private(&self) -> io::Result<()> {
        let meta = self.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "staging directory is not private",
            ));
        }
        Ok(())
    }
}

/// Delete only within a verified, task-owned directory. Symlinks and special
/// files can be unlinked, and mount points are refused by the kernel.
pub fn remove_child(dir: &Dir, name: &OsStr, depth: usize) -> io::Result<()> {
    match dir.child(name) {
        Ok(child) => {
            if depth == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staging is too deep",
                ));
            }
            for entry in child.entries(250_000)? {
                remove_child(&child, &entry, depth - 1)?;
            }
            let current = dir.child(name)?;
            if current.identity()? != child.identity()? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "directory changed during cleanup",
                ));
            }
            dir.unlink(name, true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => {
            dir.unlink(name, false)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_chooses_the_descriptor_mount_instead_of_a_stacked_path() {
        let table = b"18 5 11:5 /dir\\040with\\040spaces /example rw - ext4 /dev/device rw\n\
                      22 5 0:55 / /example rw shared:9 - cifs //fixture/share rw\n";
        let local = mount_record(table, 18).unwrap();
        let network = mount_record(table, 22).unwrap();
        assert_eq!(local.device, (11, 5));
        assert_eq!(
            mount_path(local.root).unwrap(),
            Path::new("/dir with spaces")
        );
        assert_eq!(local.point, network.point);
        assert_eq!(classify_filesystem(local.filesystem), MountClass::Local);
        assert_eq!(classify_filesystem(network.filesystem), MountClass::Network);
        assert_eq!(classify_filesystem("autofs"), MountClass::Network);
        assert_eq!(classify_filesystem("nfs4"), MountClass::Network);
        assert_eq!(classify_filesystem("fuse.sshfs"), MountClass::Network);
        assert!(mount_record(table, 33).is_none());
    }
}
