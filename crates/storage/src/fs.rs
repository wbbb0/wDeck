use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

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
}

pub struct Dir(File);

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

fn open_component(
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
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected absolute path",
            ));
        }
        let mut parent = Self(File::open("/")?);
        for part in path.components() {
            match part {
                Component::RootDir => {}
                Component::Normal(name) => {
                    // An explicitly selected absolute location can be a
                    // mount point. Descendants within it stay on its mount.
                    parent = Self(open_component(
                        parent.0.as_fd(),
                        name,
                        libc::O_RDONLY | libc::O_DIRECTORY,
                        0,
                        false,
                    )?);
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

    pub fn clone_handle(&self) -> io::Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    pub fn identity(&self) -> io::Result<Identity> {
        Identity::of(&self.0)
    }

    pub fn metadata(&self) -> io::Result<Metadata> {
        self.0.metadata()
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

    pub fn read(&self, name: &OsStr) -> io::Result<File> {
        self.read_at(name, true)
    }

    pub fn read_at(&self, name: &OsStr, stay: bool) -> io::Result<File> {
        // NONBLOCK prevents FIFO opens from blocking. Reject special
        // types using an O_PATH probe before opening for I/O.
        let probe = open_component(self.0.as_fd(), name, libc::O_PATH, 0, stay)?;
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
        std::fs::read_dir(Self::descriptor_path(&self.0))
    }

    fn descriptor_path(file: &File) -> PathBuf {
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
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", self.0.as_raw_fd()))?;
        info.lines()
            .find_map(|line| {
                line.strip_prefix("mnt_id:")
                    .and_then(|value| value.trim().parse().ok())
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mount identity unavailable"))
    }

    pub fn available(&self) -> io::Result<u64> {
        let mut stats = MaybeUninit::<libc::statvfs>::uninit();
        check(unsafe { libc::fstatvfs(self.0.as_raw_fd(), stats.as_mut_ptr()) })?;
        let stats = unsafe { stats.assume_init() };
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
