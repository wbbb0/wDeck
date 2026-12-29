//! The decoder only sees a fresh child of a private tmpfs directory. There
//! is no fallback to the library cache if tmpfs is unavailable. The editor
//! owns the lease; a late sandbox result cannot re-open a discarded draft.
use super::*;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Once, Weak,
};

mod stage;
pub(crate) use stage::{promote, reap, stage_id};

const MAX_PAIRS: usize = 64;
const DRAFT_BYTES: u64 = 96 * 1024 * 1024;
const POOL_BYTES: u64 = 256 * 1024 * 1024;
const LEASE: &str = ".draft-v1";
const SHM: &str = "/dev/shm";

static LIVE: Mutex<BTreeMap<PathBuf, Weak<Folder>>> = Mutex::new(BTreeMap::new());
static USAGE: AtomicU64 = AtomicU64::new(0);
static REAP: Once = Once::new();
static PUBLISH: Mutex<()> = Mutex::new(());

/// Unlink before the first byte arrives. Only the read-only descriptor
/// survives a successful read, with its reservation in the shared tmpfs pool.
pub(crate) struct PreviewFile {
    pub file: File,
    reserved: u64,
}

impl PreviewFile {
    pub fn receive(limit: u64, mut write: impl FnMut(&mut File) -> Result<()>) -> Result<Self> {
        let (_, dir) = open_root()?;
        ensure!(
            dir.available()? >= limit + 32 * 1024 * 1024,
            "image preview storage full"
        );
        let name = OsString::from(format!(".exe-{}", Uuid::new_v4()));
        let mut output = dir.create_file(&name, 0o600)?;
        let file = dir.read(&name);
        dir.unlink(&name, false)?;
        let file = file?;
        ensure!(
            file.metadata()?.nlink() == 0 && file.metadata()?.ino() == output.metadata()?.ino()
        );
        USAGE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n + limit <= POOL_BYTES).then_some(n + limit)
            })
            .map_err(|_| MetadataError::TooLarge)?;
        let mut preview = Self {
            file,
            reserved: limit,
        };
        write(&mut output)?;
        let size = output.metadata()?.len();
        ensure!(size <= limit);
        USAGE.fetch_sub(limit - size, Ordering::Relaxed);
        preview.reserved = size;
        Ok(preview)
    }
}

impl Drop for PreviewFile {
    fn drop(&mut self) {
        USAGE.fetch_sub(self.reserved, Ordering::Relaxed);
    }
}

pub(crate) struct DraftCache {
    path: PathBuf,
    folder: Arc<Folder>,
}

pub(super) struct Folder {
    parent: Dir,
    name: OsString,
    pub(super) directory: Dir,
    _lease: File,
    pairs: Mutex<BTreeMap<String, [Asset; 2]>>,
}

#[derive(Clone, Eq, PartialEq)]
struct Asset {
    name: OsString,
    digest: [u8; 32],
    bytes: u64,
}

fn usage(pairs: &BTreeMap<String, [Asset; 2]>) -> u64 {
    pairs.values().flatten().map(|f| f.bytes).sum()
}

fn open_root() -> Result<(PathBuf, Dir)> {
    let mount = File::open(SHM)?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    ensure!(
        unsafe { libc::fstatfs(mount.as_raw_fd(), stat.as_mut_ptr()) } == 0
            && unsafe { stat.assume_init() }.f_type == libc::TMPFS_MAGIC,
        "a tmpfs mount is required for artwork previews"
    );
    let meta = mount.metadata()?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o1000 != 0,
        "unprotected shared memory root"
    );
    let shm = Dir::from_file(mount)?;
    let user = format!("wdeck-artwork-{}", unsafe { libc::geteuid() });
    let root = shm.ensure_child(OsStr::new(&user), 0o700)?;
    root.check_private()?;
    REAP.call_once(|| {
        // Recover only folders with our exact tag, a UUID and an unlocked
        // lease; another running session owns its own open lease.
        if let Ok(entries) = root.read_dir() {
            for entry in entries.take(1024).flatten() {
                let name = entry.file_name();
                if !name
                    .to_str()
                    .is_some_and(|s| Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s))
                {
                    continue;
                }
                let Ok(dir) = root.child(&name) else { continue };
                if dir.check_private().is_err() {
                    continue;
                }
                let Ok(lock) = dir.read(OsStr::new(LEASE)) else {
                    continue;
                };
                if lock.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1)
                    && lock.try_lock().is_ok()
                {
                    remove_owned(&root, &name, &dir);
                }
            }
        }
    });
    Ok((Path::new(SHM).join(&user), root))
}

fn remove_owned(parent: &Dir, name: &OsStr, dir: &Dir) {
    if let Ok(id) = dir.identity() {
        if parent
            .child(name)
            .and_then(|current| current.identity())
            .ok()
            == Some(id)
        {
            let _ = remove_child(parent, name, 8);
        }
    }
}

impl DraftCache {
    pub(crate) fn new() -> Result<Self> {
        let (base, parent) = open_root()?;
        let name = OsString::from(Uuid::new_v4().to_string());
        let path = base.join(&name);
        let directory = parent.mkdir(&name, 0o700)?;
        let lease = directory.create_file(OsStr::new(LEASE), 0o600)?;
        lease
            .try_lock()
            .map_err(|_| anyhow!("artwork draft is busy"))?;
        let folder = Arc::new(Folder {
            directory,
            parent,
            name,
            _lease: lease,
            pairs: Mutex::new(BTreeMap::new()),
        });
        LIVE.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.clone(), Arc::downgrade(&folder));
        Ok(Self { path, folder })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Materialize only the exact pairs requested by an approved edit. Files
    /// are copied from pinned directory handles, verified, and never replaced.
    pub(crate) fn publish(&self, cache: &Path, selected: &[String]) -> Result<Vec<String>> {
        self.publish_into(cache, selected, None)
    }

    fn publish_into(
        &self,
        cache: &Path,
        selected: &[String],
        mut batch: Option<(&Dir, &mut stage::Receipt)>,
    ) -> Result<Vec<String>> {
        let authorized = self
            .folder
            .pairs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut output = Vec::with_capacity(selected.len());
        let mut pairs = BTreeMap::new();
        for value in selected {
            let path = Path::new(value);
            if path.parent() != Some(self.path()) {
                ensure!(
                    !path.starts_with(self.path.parent().expect("private draft base")),
                    "unowned memory image"
                );
                output.push(value.clone());
                continue;
            }
            let name = path
                .file_name()
                .ok_or_else(|| anyhow!("missing approved image name"))?;
            let (key, pair) = authorized
                .iter()
                .find(|(_, pair)| pair.iter().any(|asset| asset.name == name))
                .ok_or_else(|| anyhow!("unapproved image"))?;
            pairs.insert(key, pair);
            output.push(
                cache
                    .join(name)
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow!("invalid cache path"))?,
            );
        }
        if !pairs.is_empty() {
            let target = match &batch {
                Some((dir, _)) => dir.clone_handle()?,
                None => Dir::open(cache)?,
            };
            target.check_private()?;
            // Serialize publishers, never the UI or decoders. A failed batch
            // may retract its own new files without racing a second draft
            // that just adopted the same digest.
            let _guard = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
            let mut created = Vec::new();
            let result = (|| -> Result<()> {
                for asset in pairs.values().flat_map(|pair| pair.iter()) {
                    if let Some(file) = asset.publish(&self.folder.directory, &target)? {
                        created.push((&asset.name, file));
                        if let Some((_, receipt)) = &mut batch {
                            receipt.add(asset, &created.last().unwrap().1)?;
                        }
                    } else {
                        ensure!(batch.is_none(), "unexpected existing staged image");
                    }
                }
                if let Some((_, receipt)) = batch {
                    receipt.save(&target)?;
                }
                target.sync()?;
                Ok(())
            })();
            if result.is_err() {
                for (name, file) in created {
                    let Ok(info) = file.metadata() else { continue };
                    if target
                        .read(name)
                        .and_then(|f| f.metadata())
                        .is_ok_and(|m| m.ino() == info.ino() && m.dev() == info.dev())
                    {
                        let _ = target.unlink(name, false);
                    }
                }
                let _ = target.sync();
            }
            result?;
        }
        Ok(output)
    }
}

impl Drop for DraftCache {
    fn drop(&mut self) {
        LIVE.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.path);
    }
}

pub(super) fn acquire(path: &Path) -> Result<Arc<Folder>> {
    let active = LIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .and_then(Weak::upgrade)
        .ok_or_else(|| anyhow!("artwork draft has expired"))?;
    ensure!(
        active.directory.identity()? == Dir::open(path)?.identity()?,
        "artwork draft directory changed"
    );
    Ok(active)
}

impl Folder {
    pub(super) fn accept(
        &self,
        source: &Dir,
        key: &str,
        files: [(&OsStr, [u8; 32]); 2],
    ) -> Result<()> {
        let asset = |(name, digest): (&OsStr, [u8; 32])| -> Result<Asset> {
            let meta = source.read(name)?.metadata()?;
            ensure!(meta.is_file() && meta.nlink() == 1, "invalid sandbox image");
            Ok(Asset {
                name: name.into(),
                digest,
                bytes: meta.len(),
            })
        };
        let pair = [asset(files[0])?, asset(files[1])?];
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = pairs.get(key) {
            ensure!(*old == pair, "different image for a known digest");
            return Ok(());
        }
        let bytes = pair[0].bytes + pair[1].bytes;
        if pairs.len() >= MAX_PAIRS
            || usage(&pairs) + bytes > DRAFT_BYTES
            || USAGE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n + bytes <= POOL_BYTES).then_some(n + bytes)
                })
                .is_err()
        {
            return Err(MetadataError::TooLarge.into());
        }
        for (i, file) in pair.iter().enumerate() {
            if let Err(e) = source.rename_noreplace(&file.name, &self.directory, &file.name) {
                for previous in &pair[..i] {
                    let _ = self.directory.unlink(&previous.name, false);
                }
                USAGE.fetch_sub(bytes, Ordering::Relaxed);
                return Err(e.into());
            }
        }
        pairs.insert(key.to_owned(), pair);
        Ok(())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        remove_owned(&self.parent, &self.name, &self.directory);
        let pairs = self.pairs.get_mut().unwrap_or_else(|e| e.into_inner());
        USAGE.fetch_sub(usage(pairs), Ordering::Relaxed);
    }
}

impl Asset {
    fn publish(&self, source: &Dir, target: &Dir) -> Result<Option<File>> {
        let verify = || -> Result<Option<File>> {
            let file = target.read(&self.name)?;
            ensure!(
                file.metadata()?.len() == self.bytes
                    && <[u8; 32]>::from(file_digest(file, self.bytes)?) == self.digest,
                "artwork cache conflict"
            );
            Ok(None)
        };
        if target.has_name(&self.name)? {
            return verify();
        }
        let tmp = OsString::from(format!(".publish-{}", Uuid::new_v4()));
        let mut output = target.create_file(&tmp, 0o600)?;
        let result = (|| -> Result<Option<File>> {
            let mut input = source.read(&self.name)?.take(self.bytes + 1);
            let mut data = [0; 64 * 1024];
            let mut hash = Sha256::new();
            let mut bytes = 0;
            loop {
                let len = input.read(&mut data)?;
                if len == 0 {
                    break;
                }
                output.write_all(&data[..len])?;
                hash.update(&data[..len]);
                bytes += len as u64;
            }
            ensure!(
                bytes == self.bytes && <[u8; 32]>::from(hash.finalize()) == self.digest,
                "selected image changed"
            );
            output.sync_all()?;
            match target.rename_noreplace(&tmp, target, &self.name) {
                Ok(()) => Ok(Some(output)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => verify(),
                Err(e) => Err(e.into()),
            }
        })();
        let _ = target.unlink(&tmp, false);
        result
    }
}
