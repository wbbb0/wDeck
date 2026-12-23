use crate::{
    check_cancel, fail, Cancellation, InstallGuard, Result, SaveBase, SaveCandidate, SaveIssue,
    SaveLimits, SaveRoots, SaveSelection, SaveStore, Snapshot, SnapshotId, SnapshotKind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use wdeck_storage::fs::{remove_child, Dir, Identity, Stamp};

const MAX_RECORD: u64 = 64 * 1024 * 1024;
const SNAPSHOTS: &str = "snapshots";
const MANIFEST: &str = "manifest.json";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Content {
    pub bytes: u64,
    pub digest: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub target: SaveSelection,
    /// Before-restore snapshots can record that a file was absent.
    pub content: Option<Content>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub version: u32,
    pub summary: Snapshot,
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RootsIdentity {
    game: Option<Identity>,
    prefix: Option<Identity>,
}

pub(crate) struct Roots {
    game: Option<Dir>,
    prefix: Option<Dir>,
}

impl Roots {
    pub fn open<'a>(
        paths: &SaveRoots,
        targets: impl IntoIterator<Item = &'a SaveSelection>,
    ) -> Result<Self> {
        let mut bases = BTreeSet::new();
        for target in targets {
            validate_target(target)?;
            bases.insert(target.base);
        }
        let game = if bases.contains(&SaveBase::Game) {
            Some(Dir::open(&paths.game)?)
        } else {
            None
        };
        let prefix = if bases.contains(&SaveBase::Prefix) {
            let root = paths
                .prefix
                .as_ref()
                .ok_or_else(|| fail(SaveIssue::Unavailable, "Proton prefix is unavailable"))?;
            Some(Dir::open(root)?)
        } else {
            None
        };
        Ok(Self { game, prefix })
    }

    pub fn identity(&self) -> Result<RootsIdentity> {
        Ok(RootsIdentity {
            game: self.game.as_ref().map(Dir::identity).transpose()?,
            prefix: self.prefix.as_ref().map(Dir::identity).transpose()?,
        })
    }

    pub fn dir(&self, base: SaveBase) -> Result<&Dir> {
        match base {
            SaveBase::Game => &self.game,
            SaveBase::Prefix => &self.prefix,
        }
        .as_ref()
        .ok_or_else(|| fail(SaveIssue::Unavailable, "save root is unavailable"))
    }
}

pub(crate) fn validate_target(target: &SaveSelection) -> Result<()> {
    let path = target
        .relative
        .to_str()
        .ok_or_else(|| fail(SaveIssue::UnsafePath, "save path is not UTF-8"))?;
    let parts: Vec<_> = path.split('/').collect();
    if path.len() > 4095
        || parts.len() > 64
        || path.contains(['\0', '\\'])
        || parts.iter().any(|part| {
            matches!(*part, "" | "." | "..") || part.len() > 255 || part.starts_with(".wdeck-save-")
        })
    {
        return Err(fail(SaveIssue::UnsafePath, "unsafe save path"));
    }
    if target.base == SaveBase::Prefix {
        let safe = match parts.as_slice() {
            ["drive_c", "users", user, "Documents" | "Saved Games", ..] => safe_proton_user(user),
            ["drive_c", "users", user, "AppData", "Local" | "LocalLow" | "Roaming", ..] => {
                safe_proton_user(user)
            }
            ["drive_c", "ProgramData", app, ..] => !system_directory(app),
            _ => false,
        };
        if !safe {
            return Err(fail(
                SaveIssue::UnsafePath,
                "path is outside supported Proton save folders",
            ));
        }
    }
    Ok(())
}

fn safe_proton_user(user: &str) -> bool {
    !["public", "default", "all users", "default user"]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(user))
}

fn system_directory(name: &str) -> bool {
    [
        "microsoft",
        "wine",
        "windows",
        "temp",
        "tmp",
        "cache",
        "logs",
        "shadercache",
        "packages",
    ]
    .iter()
    .any(|excluded| excluded.eq_ignore_ascii_case(name))
}

/// Discover common game-local folders and at most the immediate children of
/// real Proton save buckets. Linked Documents folders are intentionally skipped.
pub(crate) fn discover(paths: &SaveRoots) -> Result<Vec<SaveCandidate>> {
    let game = Dir::open(&paths.game)?;
    let mut candidates = Vec::new();
    for entry in game.entries(8192)? {
        let Some(name) = entry.to_str() else { continue };
        if ["save", "saves", "savedata", "savegames"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name))
            && game.child(&entry).is_ok()
        {
            candidates.push(SaveCandidate {
                selection: SaveSelection {
                    base: SaveBase::Game,
                    relative: PathBuf::from(entry),
                },
                recommended: true,
            });
        }
    }
    let Some(prefix) = &paths.prefix else {
        return Ok(candidates);
    };
    let prefix = match Dir::open(prefix) {
        Ok(prefix) => prefix,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidates),
        Err(error) => return Err(error.into()),
    };
    let buckets = [
        "drive_c/users/steamuser/Documents",
        "drive_c/users/steamuser/Saved Games",
        "drive_c/users/steamuser/AppData/Local",
        "drive_c/users/steamuser/AppData/LocalLow",
        "drive_c/users/steamuser/AppData/Roaming",
        "drive_c/ProgramData",
    ];
    for bucket in buckets {
        let Ok(file) = prefix.read_path(Path::new(bucket)) else {
            continue;
        };
        let Ok(dir) = Dir::from_file(file) else {
            continue;
        };
        for entry in dir.entries(4096)? {
            let Some(name) = entry.to_str() else { continue };
            if system_directory(name) || dir.child(&entry).is_err() {
                continue;
            }
            let selection = SaveSelection {
                base: SaveBase::Prefix,
                relative: Path::new(bucket).join(entry),
            };
            if validate_target(&selection).is_ok() {
                candidates.push(SaveCandidate {
                    selection,
                    recommended: false,
                });
            }
        }
    }
    Ok(candidates)
}

pub(crate) fn open_file(roots: &Roots, location: &SaveSelection) -> Result<Option<File>> {
    validate_target(location)?;
    let root = roots.dir(location.base)?;
    let file = match root.read_path(&location.relative) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(fail(
            SaveIssue::UnsafePath,
            "save target must be an ordinary file",
        ));
    }
    Ok(Some(file))
}

pub(crate) fn transfer(
    mut input: File,
    mut output: Option<&mut File>,
    limit: u64,
    cancel: &Cancellation,
) -> Result<Content> {
    let before = input.metadata()?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(fail(
            SaveIssue::UnsafePath,
            "save source must be an ordinary file",
        ));
    }
    if before.len() > limit {
        return Err(fail(SaveIssue::Limit, "save data exceeds byte limit"));
    }
    let before_stamp = Stamp::of(&before);
    let mut digest = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        if bytes > before.len() {
            return Err(fail(SaveIssue::Changed, "save grew while being read"));
        }
        digest.update(&buffer[..read]);
        if let Some(output) = &mut output {
            output.write_all(&buffer[..read])?;
        }
    }
    if before_stamp != Stamp::of(&input.metadata()?) || bytes != before.len() {
        return Err(fail(SaveIssue::Changed, "save changed while being read"));
    }
    if let Some(output) = output {
        output.sync_all()?;
    }
    Ok(Content {
        bytes,
        digest: digest.finalize().into(),
    })
}

pub(crate) fn current_content(
    roots: &Roots,
    target: &SaveSelection,
    limit: u64,
    cancel: &Cancellation,
) -> Result<Option<Content>> {
    open_file(roots, target)?
        .map(|file| transfer(file, None, limit, cancel))
        .transpose()
}

struct Scanner<'a> {
    limits: SaveLimits,
    cancel: &'a Cancellation,
    files: BTreeMap<SaveSelection, Stamp>,
    visited: usize,
    skipped: usize,
}

impl Scanner<'_> {
    fn visit(&mut self, selection: &SaveSelection, file: File) -> Result<()> {
        check_cancel(self.cancel)?;
        self.visited += 1;
        if self.visited > self.limits.max_files
            || selection.relative.components().count() > self.limits.max_depth
        {
            return Err(fail(
                SaveIssue::Limit,
                "save selection exceeds entry or path depth limits",
            ));
        }
        let metadata = file.metadata()?;
        if metadata.is_file() && metadata.nlink() == 1 {
            self.files.insert(selection.clone(), Stamp::of(&metadata));
            return Ok(());
        }
        if !metadata.is_dir() {
            return Err(fail(
                SaveIssue::UnsafePath,
                "save selection contains a hard link or special file",
            ));
        }
        let dir = Dir::from_file(file)?;
        let before = Stamp::of(&metadata);
        for name in dir.entries(self.limits.max_files)? {
            check_cancel(self.cancel)?;
            let Some(text) = name.to_str() else {
                self.skipped += 1;
                continue;
            };
            if text.starts_with(".wdeck-save-")
                || (selection.base == SaveBase::Prefix && system_directory(text))
            {
                self.skipped += 1;
                continue;
            }
            let child = SaveSelection {
                base: selection.base,
                relative: selection.relative.join(&name),
            };
            validate_target(&child)?;
            match dir.read(&name) {
                Ok(file) => self.visit(&child, file)?,
                Err(error)
                    if error.kind() == io::ErrorKind::InvalidData
                        || matches!(error.raw_os_error(), Some(libc::ELOOP | libc::EXDEV)) =>
                {
                    self.skipped += 1
                }
                Err(error) => return Err(error.into()),
            }
        }
        if before != Stamp::of(&dir.metadata()?) {
            return Err(fail(
                SaveIssue::Changed,
                "save directory changed during scan",
            ));
        }
        Ok(())
    }
}

fn scan(
    roots: &Roots,
    selected: &[SaveSelection],
    limits: SaveLimits,
    cancel: &Cancellation,
) -> Result<(BTreeMap<SaveSelection, Stamp>, usize)> {
    let mut scanner = Scanner {
        limits,
        cancel,
        files: BTreeMap::new(),
        visited: 0,
        skipped: 0,
    };
    for selection in selected {
        let duplicate = selected.iter().any(|other| {
            other != selection
                && other.base == selection.base
                && selection.relative.starts_with(&other.relative)
        });
        if !duplicate {
            let file = roots.dir(selection.base)?.read_path(&selection.relative)?;
            scanner.visit(selection, file)?;
        }
    }
    Ok((scanner.files, scanner.skipped))
}

pub(crate) fn write_record<T: Serialize>(directory: &Dir, name: &str, value: &T) -> Result<()> {
    let mut file = directory.create_file(OsStr::new(name), 0o600)?;
    serde_json::to_writer(&mut file, value)?;
    file.sync_all()?;
    directory.sync()?;
    Ok(())
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(
    directory: &Dir,
    name: &str,
) -> Result<T> {
    let file = directory.read(OsStr::new(name))?;
    if !file.metadata()?.is_file() || file.metadata()?.len() > MAX_RECORD {
        return Err(fail(SaveIssue::InvalidSnapshot, "invalid snapshot record"));
    }
    serde_json::from_reader(io::BufReader::new(file.take(MAX_RECORD)))
        .map_err(|_| fail(SaveIssue::InvalidSnapshot, "snapshot record is unreadable"))
}

pub(crate) fn store_dir(lock: &InstallGuard) -> Result<Dir> {
    let root = lock.room.ensure_child(OsStr::new(SNAPSHOTS), 0o700)?;
    root.check_private()?;
    lock.room.sync()?;
    Ok(root)
}

pub(crate) fn blob_name(index: usize) -> String {
    format!("blob-{index:06}")
}

pub(crate) fn open_snapshot(
    store: &SaveStore,
    lock: &InstallGuard,
    id: SnapshotId,
) -> Result<(Dir, Manifest)> {
    let directory = store_dir(lock)?.child(OsStr::new(&id.to_string()))?;
    directory.check_private()?;
    let manifest: Manifest = read_record(&directory, MANIFEST)?;
    if manifest.version != 1
        || id != manifest.summary.id
        || lock.install != manifest.summary.install
        || manifest.entries.len() > store.limits.max_files
    {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "snapshot identity or version mismatch",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut bytes = 0_u64;
    let mut files = 0;
    for entry in &manifest.entries {
        validate_target(&entry.target)?;
        if entry.target.relative.components().count() > store.limits.max_depth
            || !seen.insert(&entry.target)
        {
            return Err(fail(
                SaveIssue::InvalidSnapshot,
                "snapshot target is duplicated or too deep",
            ));
        }
        if let Some(content) = entry.content {
            bytes = bytes
                .checked_add(content.bytes)
                .filter(|bytes| *bytes <= store.limits.max_bytes)
                .ok_or_else(|| fail(SaveIssue::Limit, "snapshot exceeds byte limit"))?;
            files += 1;
        } else if manifest.summary.kind != SnapshotKind::BeforeRestore {
            return Err(fail(
                SaveIssue::InvalidSnapshot,
                "unexpected absent file record",
            ));
        }
    }
    for target in &seen {
        if target.relative.ancestors().skip(1).any(|ancestor| {
            seen.contains(&SaveSelection {
                base: target.base,
                relative: ancestor.into(),
            })
        }) {
            return Err(fail(SaveIssue::InvalidSnapshot, "snapshot paths overlap"));
        }
    }
    if bytes != manifest.summary.bytes || files != manifest.summary.files {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "snapshot totals do not match",
        ));
    }
    Ok((directory, manifest))
}

pub(crate) struct Builder {
    pub parent: Dir,
    pub dir: Dir,
    pub id: SnapshotId,
    scratch: String,
    committed: bool,
}

impl Builder {
    pub fn open(lock: &InstallGuard) -> Result<Self> {
        let parent = store_dir(lock)?;
        let id = Uuid::new_v4();
        let scratch = format!(".creating-{id}");
        let dir = parent.mkdir(OsStr::new(&scratch), 0o700)?;
        Ok(Self {
            parent,
            dir,
            id,
            scratch,
            committed: false,
        })
    }

    pub fn add(
        &self,
        index: usize,
        file: File,
        remaining: u64,
        cancel: &Cancellation,
    ) -> Result<Content> {
        if self.dir.available()? < file.metadata()?.len() {
            return Err(fail(
                SaveIssue::NoSpace,
                "insufficient space for save snapshot",
            ));
        }
        let mut blob = self.dir.create_file(OsStr::new(&blob_name(index)), 0o600)?;
        transfer(file, Some(&mut blob), remaining, cancel)
    }

    pub fn commit(
        mut self,
        lock: &InstallGuard,
        kind: SnapshotKind,
        entries: Vec<Entry>,
        skipped: usize,
    ) -> Result<Snapshot> {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let summary = Snapshot {
            id: self.id,
            install: lock.install,
            created_unix_millis: u64::try_from(timestamp)?,
            kind,
            files: entries
                .iter()
                .filter(|entry| entry.content.is_some())
                .count(),
            bytes: entries
                .iter()
                .filter_map(|entry| entry.content)
                .map(|content| content.bytes)
                .sum(),
            skipped_entries: skipped,
        };
        write_record(
            &self.dir,
            MANIFEST,
            &Manifest {
                version: 1,
                summary: summary.clone(),
                entries,
            },
        )?;
        self.parent.rename_noreplace(
            OsStr::new(&self.scratch),
            &self.parent,
            OsStr::new(&self.id.to_string()),
        )?;
        self.committed = true;
        self.parent.sync()?;
        Ok(summary)
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Ok((current, expected)) = self
            .parent
            .child(OsStr::new(&self.scratch))
            .and_then(|current| Ok((current.identity()?, self.dir.identity()?)))
        {
            if current == expected {
                let _ = remove_child(&self.parent, OsStr::new(&self.scratch), 3);
                let _ = self.parent.sync();
            }
        }
    }
}

pub(crate) fn capture(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    selected: &[SaveSelection],
    kind: SnapshotKind,
    retain: usize,
    cancel: &Cancellation,
) -> Result<Snapshot> {
    if selected.is_empty() || selected.len() > 128 || retain == 0 || retain > 1000 {
        return Err(fail(
            SaveIssue::Limit,
            "invalid save selection or retention count",
        ));
    }
    let roots = Roots::open(paths, selected)?;
    let selected: Vec<_> = selected
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect();
    let (files, skipped) = scan(&roots, &selected, store.limits, cancel)?;
    if files.is_empty() {
        return Err(fail(
            SaveIssue::Unavailable,
            "no files found in the selected save locations",
        ));
    }
    let builder = Builder::open(lock)?;
    let mut entries = Vec::with_capacity(files.len());
    let mut remaining = store.limits.max_bytes;
    for (index, (target, stamp)) in files.iter().enumerate() {
        let file = open_file(&roots, target)?
            .ok_or_else(|| fail(SaveIssue::Changed, "save disappeared during snapshot"))?;
        if Stamp::of(&file.metadata()?) != *stamp {
            return Err(fail(SaveIssue::Changed, "save changed before copying"));
        }
        let content = builder.add(index, file, remaining, cancel)?;
        remaining -= content.bytes;
        entries.push(Entry {
            target: target.clone(),
            content: Some(content),
        });
    }
    if Roots::open(paths, &selected)?.identity()? != roots.identity()?
        || scan(&roots, &selected, store.limits, cancel)? != (files, skipped)
    {
        return Err(fail(SaveIssue::Changed, "save set changed during snapshot"));
    }
    check_cancel(cancel)?;
    let snapshot = builder.commit(lock, kind, entries, skipped)?;
    if kind == SnapshotKind::Automatic {
        let snapshots = store_dir(lock)?;
        let automatic = list(store, lock)?
            .into_iter()
            .filter(|entry| entry.kind == kind && entry.id != snapshot.id);
        for old in automatic.skip(retain - 1) {
            remove_child(&snapshots, OsStr::new(&old.id.to_string()), 3)?;
            snapshots.sync()?;
        }
    }
    Ok(snapshot)
}

pub(crate) fn list(store: &SaveStore, lock: &InstallGuard) -> Result<Vec<Snapshot>> {
    let mut entries = Vec::new();
    for name in store_dir(lock)?.entries(10_000)? {
        let Some(id) = name.to_str().and_then(|name| Uuid::parse_str(name).ok()) else {
            continue;
        };
        entries.push(open_snapshot(store, lock, id)?.1.summary);
    }
    entries.sort_by(|left, right| {
        (right.created_unix_millis, right.id).cmp(&(left.created_unix_millis, left.id))
    });
    Ok(entries)
}

pub(crate) fn ensure_content(
    directory: &Dir,
    index: usize,
    content: Content,
    cancel: &Cancellation,
) -> Result<()> {
    let blob = directory.read(OsStr::new(&blob_name(index)))?;
    if transfer(blob, None, content.bytes, cancel)? != content {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "save snapshot failed checksum validation",
        ));
    }
    Ok(())
}
