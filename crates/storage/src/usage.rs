//! Bounded, read-only Linux filesystem accounting. Call from an I/O worker.

use crate::fs::{
    classify_filesystem, mount_id, mount_path, mount_records, open_component, Dir, MountClass,
    Stamp,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MOUNTINFO_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES_PER_ROOT: usize = 250_000;
const MAX_ENTRIES: usize = 1_000_000;
const MAX_HARD_LINKS: usize = 65_536;
const MAX_VOLUMES: usize = 32;
const MAX_SCAN_TIME: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct Volume {
    pub key: String,
    pub label: String,
    pub total: u64,
    pub available: u64,
    pub reserved: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Object(u64, u64);

impl Object {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }
}

pub struct Root {
    path: PathBuf,
    mount: u64,
    pub volume: String,
    pub object: Option<Object>,
    pub stamp: Option<Stamp>,
}

struct Mount {
    point: PathBuf,
    whole_filesystem: bool,
    device: (u32, u32),
    filesystem: String,
    block_source: Option<PathBuf>,
}

impl Mount {
    fn local(&self) -> bool {
        classify_filesystem(&self.filesystem) == MountClass::Local
    }
}

struct Opened {
    file: File,
    mount: u64,
    missing: bool,
}

pub struct Catalog {
    root: File,
    root_mount: u64,
    mounts: HashMap<u64, Mount>,
    // A path can contain stacked mounts. Refuse resolution at any ambiguous
    // point that includes a network filesystem or an automounter.
    local_points: HashMap<PathBuf, bool>,
    home: Option<(PathBuf, PathBuf)>,
    mount_epoch: [u8; 32],
    volume_keys: HashMap<u64, String>,
    pub volumes: Vec<Volume>,
}

impl Catalog {
    pub fn discover(home: &Path) -> io::Result<Self> {
        let mut table = Vec::new();
        File::open("/proc/self/mountinfo")?
            .take(MOUNTINFO_BYTES + 1)
            .read_to_end(&mut table)?;
        if table.len() as u64 > MOUNTINFO_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let root = File::open("/")?;
        let root_mount = mount_id(root.as_fd())?;
        let mut catalog = Self {
            root,
            root_mount,
            mounts: HashMap::new(),
            local_points: HashMap::new(),
            home: None,
            mount_epoch: Sha256::digest(&table).into(),
            volume_keys: HashMap::new(),
            volumes: Vec::new(),
        };
        for (id, record) in mount_records(&table) {
            let point = mount_path(record.point)?;
            let mount = Mount {
                point: point.clone(),
                whole_filesystem: record.root == b"/",
                device: record.device,
                filesystem: record.filesystem.to_string(),
                block_source: record
                    .source
                    .starts_with(b"/dev/")
                    .then(|| mount_path(record.source))
                    .transpose()?,
            };
            catalog
                .local_points
                .entry(point)
                .and_modify(|local| *local &= mount.local())
                .or_insert_with(|| mount.local());
            catalog.mounts.insert(id, mount);
        }
        if let Ok((path, opened)) = catalog.open_path(home, true, false) {
            if catalog.register_volume(&opened, "用户数据").is_ok() {
                catalog.home = Some((home.to_owned(), path));
            }
        }
        let user = std::env::var_os("USER");
        let user = user
            .as_deref()
            .filter(|user| matches!(Path::new(user).components().next(), Some(Component::Normal(part)) if part == *user))
            .or_else(|| home.file_name());
        let media = user.map(|user| Path::new("/run/media").join(user));
        let legacy = user.map(|user| Path::new("/media").join(user));
        let mut removable: Vec<_> = catalog
            .mounts
            .values()
            .filter(|mount| mount.local())
            .filter(|mount| {
                // One mount per visible volume. Avoid scanning other users'
                // /run/media trees or following links such as /var/run.
                [
                    media.as_deref(),
                    legacy.as_deref(),
                    Some(Path::new("/media")),
                ]
                .into_iter()
                .flatten()
                .any(|parent| mount.point.parent() == Some(parent))
            })
            .map(|mount| mount.point.clone())
            .collect();
        removable.sort_unstable();
        removable.dedup();
        for point in removable.into_iter().take(MAX_VOLUMES) {
            if let Ok((_, opened)) = catalog.open_path(&point, false, false) {
                let _ = catalog.register_volume(&opened, &volume_label(&point));
            }
        }
        Ok(catalog)
    }

    pub fn mount_epoch(&self) -> [u8; 32] {
        self.mount_epoch
    }

    /// Resource paths are never followed through symlinks. An alias from the
    /// trusted login home is only substituted after resolving it on local mounts.
    pub fn locate(&mut self, path: &Path) -> io::Result<Root> {
        let resolved = self.home.as_ref().and_then(|(provided, resolved)| {
            path.strip_prefix(provided)
                .ok()
                .map(|tail| resolved.join(tail))
        });
        let (path, opened) = self.open_path(resolved.as_deref().unwrap_or(path), false, true)?;
        let metadata = opened.file.metadata()?;
        if !(metadata.is_dir() || metadata.is_file()) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let mount = &self.mounts[&opened.mount];
        // A removable drive itself is a capacity source, never a scan root.
        // A Btrfs subvolume mounted at / can have a mountinfo root such
        // as /@. Inode 256 identifies the top directory of a subvolume.
        if path == Path::new("/")
            || (path == mount.point
                && (mount.whole_filesystem
                    || (mount.filesystem == "btrfs" && metadata.ino() == 256)))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let point = &mount.point;
        let volume = self.register_volume(&opened, &volume_label(point))?;
        Ok(Root {
            path,
            mount: opened.mount,
            volume,
            object: (!opened.missing).then(|| Object::from_metadata(&metadata)),
            stamp: (!opened.missing).then(|| Stamp::of(&metadata)),
        })
    }

    fn open_path(
        &self,
        path: &Path,
        resolve_home_links: bool,
        allow_missing: bool,
    ) -> io::Result<(PathBuf, Opened)> {
        let mut path = clean_path(path, false)?;
        'resolve: for _ in 0..=8 {
            let mut file = self.root.try_clone()?;
            let mut id = self.root_mount;
            let mut prefix = PathBuf::from("/");
            let mut parts = path.components().skip(1);
            while let Some(Component::Normal(name)) = parts.next() {
                prefix.push(name);
                let at_mount = self.local_points.get(&prefix).copied();
                if at_mount == Some(false) {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                let next =
                    match open_component(file.as_fd(), name, libc::O_PATH, 0, at_mount.is_none()) {
                        Ok(next) => next,
                        Err(error)
                            if error.kind() == io::ErrorKind::NotFound
                                && allow_missing
                                && at_mount.is_none() =>
                        {
                            return Ok((
                                path,
                                Opened {
                                    file,
                                    mount: id,
                                    missing: true,
                                },
                            ));
                        }
                        Err(error) => return Err(error),
                    };
                if resolve_home_links && next.metadata()?.file_type().is_symlink() {
                    let target = read_link(&next)?;
                    let base = prefix.parent().ok_or(io::ErrorKind::InvalidInput)?;
                    let rest: PathBuf = parts.collect();
                    path = clean_path(&base.join(target).join(rest), true)?;
                    continue 'resolve;
                }
                if at_mount.is_some() {
                    id = mount_id(next.as_fd())?;
                    if !self
                        .mounts
                        .get(&id)
                        .is_some_and(|mount| mount.local() && mount.point == prefix)
                    {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                }
                file = next;
            }
            if !self.mounts.get(&id).is_some_and(Mount::local) {
                return Err(io::ErrorKind::Unsupported.into());
            }
            return Ok((
                path,
                Opened {
                    file,
                    mount: id,
                    missing: false,
                },
            ));
        }
        Err(io::Error::from_raw_os_error(libc::ELOOP))
    }

    fn register_volume(&mut self, opened: &Opened, label: &str) -> io::Result<String> {
        if let Some(key) = self.volume_keys.get(&opened.mount) {
            return Ok(key.clone());
        }
        let mount = &self.mounts[&opened.mount];
        if mount.filesystem == "tmpfs" {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let key = filesystem_key(&opened.file, mount)?;
        if !self.volumes.iter().any(|volume| volume.key == key) {
            if self.volumes.len() >= MAX_VOLUMES {
                return Err(io::ErrorKind::Unsupported.into());
            }
            self.volumes
                .push(capacity(&opened.file, key.clone(), label)?);
        }
        self.volume_keys.insert(opened.mount, key.clone());
        Ok(key)
    }
}

fn clean_path(path: &Path, allow_parent: bool) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.as_os_str().as_bytes().len() > 4095 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut result = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => result.push(name),
            Component::ParentDir if allow_parent => {
                result.pop();
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    Ok(result)
}

fn read_link(file: &File) -> io::Result<OsString> {
    let mut bytes = [0_u8; 4096];
    // The empty name reads the symlink pinned by the O_PATH descriptor.
    let size = unsafe {
        libc::readlinkat(
            file.as_raw_fd(),
            c"".as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize == bytes.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(OsString::from_vec(bytes[..size as usize].to_vec()))
}

fn volume_label(point: &Path) -> String {
    let label: String = point
        .file_name()
        .unwrap_or(OsStr::new(""))
        .to_string_lossy()
        .chars()
        .filter(|character| !character.is_control())
        .take(48)
        .collect();
    if label.is_empty() || label.starts_with('.') {
        return "本地存储".into();
    }
    label
}

fn filesystem_key(file: &File, mount: &Mount) -> io::Result<String> {
    if mount.filesystem == "btrfs" {
        // Btrfs statfs incorporates the subvolume ID. Use the superblock ID
        // so separately mounted subvolumes share one set of capacity figures.
        if let Ok(id) = btrfs_id(file) {
            let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
            return Ok(format!("btrfs:{hex}"));
        }
        if let Some(source) = &mount.block_source {
            use std::os::unix::fs::FileTypeExt;
            if let Ok(metadata) = std::fs::metadata(source) {
                if metadata.file_type().is_block_device() {
                    return Ok(format!("btrfs:dev:{}", metadata.rdev()));
                }
            }
        }
        return Err(io::ErrorKind::Unsupported.into());
    }
    // Mountinfo reports the same device pair for bind mounts of one superblock.
    Ok(format!(
        "{}:{}:{}",
        mount.filesystem, mount.device.0, mount.device.1
    ))
}

fn btrfs_id(file: &File) -> io::Result<[u8; 16]> {
    // BTRFS_IOC_FS_INFO is _IOR(0x94, 31, struct btrfs_ioctl_fs_info_args)
    // on supported Linux targets. The 1 KiB ABI begins with two u64 fields
    // followed by the filesystem UUID. Use a descriptor to the verified inode.
    const FS_INFO: libc::c_ulong = 0x8400_941f;
    let opened = File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    let mut info = [0_u64; 128];
    if unsafe { libc::ioctl(opened.as_raw_fd(), FS_INFO, info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut id = [0_u8; 16];
    id[..8].copy_from_slice(&info[2].to_ne_bytes());
    id[8..].copy_from_slice(&info[3].to_ne_bytes());
    Ok(id)
}

fn capacity(file: &File, key: String, label: &str) -> io::Result<Volume> {
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    let total = info.f_blocks.saturating_mul(info.f_frsize);
    let free = info.f_bfree.saturating_mul(info.f_frsize).min(total);
    let available = info.f_bavail.saturating_mul(info.f_frsize).min(free);
    Ok(Volume {
        key,
        label: label.into(),
        total,
        available,
        reserved: free - available,
    })
}

pub struct ScanBudget<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
    remaining: usize,
}

impl<'a> ScanBudget<'a> {
    pub fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            cancel,
            deadline: Instant::now() + MAX_SCAN_TIME,
            remaining: MAX_ENTRIES,
        }
    }

    fn available(&self) -> bool {
        self.remaining > 0 && !self.cancel.load(Ordering::Relaxed) && Instant::now() < self.deadline
    }
}

pub struct VolumeScan {
    roots: HashSet<Object>,
    links: HashSet<Object>,
}

pub struct Measurement {
    pub bytes: u64,
    pub complete: bool,
}

impl VolumeScan {
    pub fn new(roots: impl IntoIterator<Item = Object>) -> Self {
        Self {
            roots: roots.into_iter().collect(),
            links: HashSet::new(),
        }
    }

    pub fn measure(
        &mut self,
        catalog: &Catalog,
        root: &Root,
        budget: &mut ScanBudget<'_>,
    ) -> Measurement {
        let mut measurement = Measurement {
            bytes: 0,
            complete: false,
        };
        if !budget.available() {
            return measurement;
        }
        let Ok((_, opened)) = catalog.open_path(&root.path, false, true) else {
            return measurement;
        };
        if opened.mount != root.mount || opened.missing != root.stamp.is_none() {
            return measurement;
        }
        if opened.missing {
            measurement.complete = true;
            return measurement;
        }
        let Ok(metadata) = opened.file.metadata() else {
            return measurement;
        };
        if Some(Stamp::of(&metadata)) != root.stamp {
            return measurement;
        }
        measurement.complete = true;
        let mut walk = Walk {
            volume: self,
            budget,
            remaining: MAX_ENTRIES_PER_ROOT,
            measurement,
        };
        walk.visit(opened.file, &metadata, 0);
        walk.measurement
    }
}

struct Walk<'a, 'b> {
    volume: &'a mut VolumeScan,
    budget: &'a mut ScanBudget<'b>,
    remaining: usize,
    measurement: Measurement,
}

impl Walk<'_, '_> {
    fn visit(&mut self, file: File, metadata: &Metadata, depth: usize) {
        let object = Object::from_metadata(metadata);
        if depth > 0 && self.volume.roots.contains(&object) {
            return;
        }
        if metadata.is_file() && metadata.nlink() > 1 && !self.volume.links.contains(&object) {
            if self.volume.links.len() == MAX_HARD_LINKS {
                self.measurement.complete = false;
                return;
            }
            self.volume.links.insert(object);
        } else if !metadata.is_dir() && (!metadata.is_file() || metadata.nlink() != 1) {
            return;
        }
        self.measurement.bytes = self
            .measurement
            .bytes
            .saturating_add(metadata.blocks().saturating_mul(512));
        if !metadata.is_dir() {
            return;
        }
        if depth == MAX_DEPTH {
            self.measurement.complete = false;
            return;
        }
        let Ok(dir) = Dir::from_file(file) else {
            self.measurement.complete = false;
            return;
        };
        let Ok(entries) = dir.read_dir() else {
            self.measurement.complete = false;
            return;
        };
        for entry in entries {
            if !self.budget.available() || self.remaining == 0 {
                self.measurement.complete = false;
                break;
            }
            self.remaining -= 1;
            self.budget.remaining -= 1;
            let candidate = entry.and_then(|entry| dir.probe_child(&entry.file_name()));
            match candidate.and_then(|file| Ok((file.metadata()?, file))) {
                Ok((metadata, file)) => self.visit(file, &metadata, depth + 1),
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {}
                Err(_) => self.measurement.complete = false,
            }
        }
        if dir
            .metadata()
            .is_ok_and(|updated| Stamp::of(&updated) != Stamp::of(metadata))
        {
            self.measurement.complete = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().blocks() * 512
    }

    #[test]
    fn counts_allocated_blocks_and_separates_nested_resources() -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = temp.path().join("games");
        let nested = parent.join("prefix");
        std::fs::create_dir_all(&nested)?;
        let sparse_path = parent.join("sparse");
        File::create(&sparse_path)?.set_len(64 * 1024 * 1024)?;
        let data = parent.join("data");
        std::fs::write(&data, [3u8; 8192])?;
        std::fs::hard_link(&data, nested.join("data-link"))?;
        std::os::unix::fs::symlink("/proc", parent.join("system"))?;

        let mut catalog = Catalog::discover(temp.path())?;
        let parent_root = catalog.locate(&parent)?;
        let child_root = catalog.locate(&nested)?;
        let cancel = AtomicBool::new(false);
        let mut budget = ScanBudget::new(&cancel);
        let mut scan = VolumeScan::new([parent_root.object.unwrap(), child_root.object.unwrap()]);
        let game = scan.measure(&catalog, &parent_root, &mut budget);
        let prefix = scan.measure(&catalog, &child_root, &mut budget);
        assert!(game.complete && prefix.complete);
        assert_eq!(
            game.bytes,
            blocks(&parent) + blocks(&sparse_path) + blocks(&data)
        );
        assert_eq!(prefix.bytes, blocks(&nested));
        assert!(game.bytes < File::open(&sparse_path)?.metadata()?.len());
        Ok(())
    }

    #[test]
    fn resolves_only_the_trusted_home_alias_and_counts_missing_resources_as_zero(
    ) -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("data");
        let home_alias = temp.path().join("home");
        std::fs::create_dir(&home)?;
        std::os::unix::fs::symlink("data", &home_alias)?;
        std::os::unix::fs::symlink("/proc", home.join("unsafe"))?;
        let mut catalog = Catalog::discover(&home_alias)?;
        assert_eq!(catalog.volumes.len(), 1);
        assert!(catalog.locate(&home_alias.join("unsafe")).is_err());
        assert!(catalog.locate(&home_alias.join("unsafe/version")).is_err());
        assert!(catalog.locate(Path::new("/proc/version")).is_err());
        let root = catalog.locate(&home_alias.join("missing/backup"))?;
        let cancel = AtomicBool::new(false);
        let result = VolumeScan::new([]).measure(&catalog, &root, &mut ScanBudget::new(&cancel));
        assert_eq!(result.bytes, 0);
        assert!(result.complete);
        Ok(())
    }

    #[test]
    fn never_scans_a_whole_disk_or_resolves_below_a_blocked_mount() -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut catalog = Catalog::discover(temp.path())?;
        assert!(catalog.locate(Path::new("/")).is_err());
        catalog
            .mounts
            .get_mut(&catalog.root_mount)
            .unwrap()
            .whole_filesystem = false;
        assert!(catalog.locate(Path::new("/")).is_err());
        for filesystem in ["autofs", "nfs", "cifs", "fuse.sshfs"] {
            let mount = Mount {
                point: temp.path().join(filesystem),
                whole_filesystem: true,
                filesystem: filesystem.into(),
                device: (0, 0),
                block_source: None,
            };
            assert!(!mount.local());
            catalog
                .local_points
                .insert(mount.point.clone(), mount.local());
            // An ordinary missing path returns a zero-sized resource. Denied
            // mount points must be rejected before probing the missing name.
            assert!(
                matches!(catalog.locate(&mount.point.join("game")),Err(err) if err.kind()==io::ErrorKind::Unsupported)
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable bind mount in a private mount namespace"]
    fn bind_alias_uses_one_volume_and_one_root_identity() -> crate::Result<()> {
        let home = PathBuf::from(std::env::var_os("WD_USAGE_FIXTURE").expect("fixture directory"));
        let mut catalog = Catalog::discover(&home)?;
        let volumes = catalog.volumes.len();
        let original = catalog.locate(&home.join("original"))?;
        let alias = catalog.locate(&home.join("alias"))?;
        assert!(original.object.is_some());
        assert_ne!(original.mount, alias.mount);
        assert_eq!(original.object, alias.object);
        assert_eq!(original.volume, alias.volume);
        assert_eq!(catalog.volumes.len(), volumes);
        Ok(())
    }

    #[test]
    fn a_cancelled_or_exhausted_scan_never_reports_complete() -> crate::Result<()> {
        let temp = tempfile::tempdir()?;
        for index in 0..32 {
            std::fs::write(temp.path().join(index.to_string()), [3u8; 4096])?;
        }
        let mut catalog = Catalog::discover(temp.path())?;
        let root = catalog.locate(temp.path())?;
        let cancel = AtomicBool::new(false);
        let mut budget = ScanBudget::new(&cancel);
        budget.remaining = 3;
        let mut scan = VolumeScan::new([]);
        let result = scan.measure(&catalog, &root, &mut budget);
        assert_eq!(budget.remaining, 0);
        assert!(!result.complete);
        assert_eq!(result.bytes, blocks(temp.path()) + 3 * 4096);
        cancel.store(true, Ordering::Release);
        let cancelled = scan.measure(&catalog, &root, &mut ScanBudget::new(&cancel));
        assert!(!cancelled.complete);
        assert_eq!(cancelled.bytes, 0);
        Ok(())
    }
}
