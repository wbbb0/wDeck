//! Restrict writes to the current user's private tree and pin each parent
//! directory. Never follow links or replace an unobserved file in place.
use super::{reject, CONFLICT, RECOVERY, STALE, UNSAFE};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CString, OsStr},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Component, Path, PathBuf},
};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_BACKUPS: usize = 32;
pub(super) fn owner() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn permitted(m: &fs::Metadata, uid: u32) -> bool {
    m.uid() == uid && m.mode() & 0o7022 == 0
}

pub(super) struct Folder(File);
impl Folder {
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map_err(path_error)?;
        let st = file.metadata()?;
        if !permitted(&st, owner()) {
            return Err(reject(UNSAFE));
        }
        Ok(Self(file))
    }
    pub(super) fn at(home: &Path, dir: &Path, create: bool) -> io::Result<Option<Self>> {
        let relative = dir.strip_prefix(home).map_err(|_| reject(UNSAFE))?;
        let mut parent = Self::open(home)?;
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return Err(reject(UNSAFE));
            };
            let path = parent.path().join(name);
            parent = match Self::open(&path) {
                Ok(child) => child,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    DirBuilder::new().mode(0o700).create(&path)?;
                    parent.0.sync_all()?;
                    Self::open(&path)?
                }
                Err(err) => return Err(err),
            }
        }
        Ok(Some(parent))
    }
    pub(super) fn path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }
    fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

fn path_error(err: io::Error) -> io::Error {
    if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        reject(UNSAFE)
    } else {
        err
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Snapshot {
    pub(super) bytes: Vec<u8>,
    pub(super) mode: u32,
    identity: (u64, u64),
}
impl Snapshot {
    pub(super) fn take(path: &Path, uid: u32) -> io::Result<Option<Self>> {
        Self::read_file(path, uid, false)
    }
    /// The read-only vendor template may be hard-linked to an OSTree object.
    /// User-owned integration targets still require exactly one link.
    pub(super) fn vendor(path: &Path, uid: u32) -> io::Result<Option<Self>> {
        Self::read_file(path, uid, true)
    }
    fn read_file(path: &Path, uid: u32, vendor: bool) -> io::Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(st) => st,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !meta.is_file()
            || !permitted(&meta, uid)
            || meta.len() > MAX_BYTES
            || (!vendor && meta.nlink() != 1)
        {
            return Err(reject(UNSAFE));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(path_error)?;
        let st = file.metadata()?;
        if st.dev() != meta.dev()
            || st.ino() != meta.ino()
            || !permitted(&st, uid)
            || (!vendor && st.nlink() != 1)
        {
            return Err(reject(STALE));
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES || bytes.len() as u64 != st.len() {
            return Err(reject(STALE));
        }
        Ok(Some(Self {
            bytes,
            mode: st.mode() & 0o777,
            identity: (st.dev(), st.ino()),
        }))
    }
    pub(super) fn text(&self) -> io::Result<&str> {
        std::str::from_utf8(&self.bytes).map_err(|_| reject(CONFLICT))
    }
    pub(super) fn fingerprint(&self, digest: &mut Sha256) {
        digest.update(self.identity.0.to_le_bytes());
        digest.update(self.identity.1.to_le_bytes());
        digest.update(self.mode.to_le_bytes());
        digest.update(Sha256::digest(&self.bytes));
    }
}

pub(super) fn read(home: &Path, path: &Path) -> io::Result<Option<Snapshot>> {
    let Some(dir) = Folder::at(home, path.parent().ok_or_else(|| reject(UNSAFE))?, false)? else {
        return Ok(None);
    };
    Snapshot::take(
        &dir.path()
            .join(path.file_name().ok_or_else(|| reject(UNSAFE))?),
        owner(),
    )
}

pub(super) struct Change {
    pub(super) path: PathBuf,
    pub(super) original: Option<Snapshot>,
    pub(super) contents: Option<Vec<u8>>,
    pub(super) mode: u32,
    pub(super) backup: Option<&'static str>,
}

fn swap(from: &Path, to: &Path, existing: bool) -> io::Result<()> {
    let path = |s: &OsStr| CString::new(s.as_bytes()).map_err(|_| reject(UNSAFE));
    let source = path(from.as_os_str())?;
    let dest = path(to.as_os_str())?;
    let flag = if existing {
        libc::RENAME_EXCHANGE
    } else {
        libc::RENAME_NOREPLACE
    };
    // SAFETY: both absolute paths remain valid for the duration of renameat2.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            flag,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Written {
    dir: Folder,
    path: PathBuf,
    temp: PathBuf,
    before: Option<Snapshot>,
    after: Option<Snapshot>,
}
impl Written {
    fn matches(&self) -> io::Result<bool> {
        Ok(Snapshot::take(&self.path, owner())? == self.after
            && Snapshot::take(&self.temp, owner())? == self.before)
    }
    fn undo(self) -> io::Result<()> {
        if !self.matches()? {
            return Err(reject(RECOVERY));
        }
        if self.before.is_some() {
            swap(&self.temp, &self.path, self.after.is_some())?;
        } else {
            swap(&self.path, &self.temp, false)?;
        }
        if Snapshot::take(&self.temp, owner())? != self.after {
            return Err(reject(RECOVERY));
        }
        if self.after.is_some() {
            fs::remove_file(self.temp)?;
        }
        self.dir.sync()
    }
    fn finish(self) {
        // A successful JSON commit is irreversible here. Never remove a
        // staging file which has been replaced by another actor.
        if self.before.is_some() && self.matches().unwrap_or(false) {
            let _ = fs::remove_file(self.temp);
            let _ = self.dir.sync();
        }
    }
}

fn stage(home: &Path, change: Change, log: &mut Vec<Written>) -> io::Result<()> {
    let parent = change.path.parent().ok_or_else(|| reject(UNSAFE))?;
    let name = change.path.file_name().ok_or_else(|| reject(UNSAFE))?;
    let dir = Folder::at(home, parent, true)?.ok_or_else(|| reject(UNSAFE))?;
    let path = dir.path().join(name);
    if Snapshot::take(&path, owner())? != change.original {
        return Err(reject(STALE));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".wd-proxy-")
        .tempfile_in(dir.path())?;
    let (temp, after) = if let Some(contents) = change.contents {
        temp.write_all(&contents)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(change.mode))?;
        temp.as_file().sync_all()?;
        let after = Snapshot::take(temp.path(), owner())?.ok_or_else(|| reject(STALE))?;
        if after.bytes != contents
            || after.mode != change.mode
            || Snapshot::take(&path, owner())? != change.original
        {
            return Err(reject(STALE));
        }
        let (_, temp) = temp.keep()?;
        if let Err(e) = swap(&temp, &path, change.original.is_some()) {
            if Snapshot::take(&temp, owner())?.as_ref() == Some(&after) {
                let _ = fs::remove_file(temp);
            }
            return Err(e);
        }
        (temp, Some(after))
    } else {
        let name = temp.path().to_path_buf();
        temp.close()?;
        if Snapshot::take(&path, owner())? != change.original {
            return Err(reject(STALE));
        }
        swap(&path, &name, false)?;
        (name, None)
    };
    let entry = Written {
        dir,
        path,
        temp,
        before: change.original,
        after,
    };
    log.push(entry);
    let last = log.last().unwrap();
    if !last.matches()? || read(home, &change.path)? != last.after {
        return Err(reject(STALE));
    }
    last.dir.sync()
}

pub(super) fn transaction(
    home: &Path,
    backup: &Path,
    changes: Vec<Change>,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut log = Vec::new();
    let result = (|| {
        let mut dir = None;
        for change in changes {
            if let Some((name, source)) = change.backup.zip(change.original.as_ref()) {
                if dir.is_none() {
                    let parent = Folder::at(home, backup, true)?.ok_or_else(|| reject(UNSAFE))?;
                    if fs::read_dir(parent.path())?.take(MAX_BACKUPS).count() >= MAX_BACKUPS {
                        return Err(reject("代理启动文件备份已满，请移出旧备份后重试"));
                    }
                    let d = tempfile::Builder::new()
                        .prefix("before-")
                        .permissions(fs::Permissions::from_mode(0o700))
                        .tempdir_in(parent.path())?
                        .keep();
                    let child = Folder::open(&d)?;
                    parent.sync()?;
                    dir = Some(child);
                }
                let folder = dir.as_ref().unwrap();
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(folder.path().join(name))?;
                file.write_all(&source.bytes)?;
                file.sync_all()?;
                folder.sync()?;
            }
            stage(home, change, &mut log)?;
        }
        for record in &log {
            if !record.matches()? {
                return Err(reject(STALE));
            }
        }
        commit()
    })();
    if let Err(err) = result {
        let mut recovered = true;
        for record in log.into_iter().rev() {
            recovered &= record.undo().is_ok();
        }
        return Err(if recovered { err } else { reject(RECOVERY) });
    }
    for record in log {
        record.finish();
    }
    Ok(())
}
