use crate::{
    check_cancel, fail, Cancellation, ClearReview, InstallGuard, Result, SaveBase, SaveCandidate,
    SaveIssue, SaveLimits, SaveRoots, SaveSelection, SaveStore, Snapshot, SnapshotId, SnapshotKind,
    SnapshotListing,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use wdeck_storage::fs::{Dir, Identity, Stamp};
use wdeck_storage::RootIdentity;

const MAX_RECORD: u64 = 64 * 1024 * 1024;
const SNAPSHOTS: &str = "snapshots";
const MANIFEST: &str = "manifest.json";
const MAX_CATALOG: usize = 10_000;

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
    // Monotone within one installation lock. Legacy manifests sort by wall clock.
    #[serde(default)]
    automatic_order: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum DirectoryIdentity {
    Durable(RootIdentity),
    Legacy(Identity),
}

impl DirectoryIdentity {
    pub fn capture(dir: &Dir) -> Result<Self> {
        Ok(Self::Durable(RootIdentity::from_dir(dir)?))
    }

    pub fn matches(&self, dir: &Dir) -> Result<bool> {
        Ok(match self {
            Self::Durable(expected) => RootIdentity::from_dir(dir)? == *expected,
            // The old format cannot prove a match across a new device number.
            Self::Legacy(expected) => dir.identity()? == *expected,
        })
    }
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RootsIdentity {
    game: Option<DirectoryIdentity>,
    prefix: Option<DirectoryIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    emulator: Option<DirectoryIdentity>,
}

impl RootsIdentity {
    pub fn matches(&self, roots: &Roots, legacy: bool, uses_game: bool) -> Result<bool> {
        let matches = |expected: Option<&DirectoryIdentity>, observed: Option<&Dir>| match (
            expected, observed,
        ) {
            (None, None) => Ok(true),
            (Some(expected), Some(dir))
                if matches!(expected, DirectoryIdentity::Legacy(_)) == legacy =>
            {
                expected.matches(dir)
            }
            _ => Ok(false),
        };
        // Older prefix-only restores may have started without a game guard.
        Ok(((!uses_game && self.game.is_none())
            || matches(self.game.as_ref(), roots.game.as_ref())?)
            && matches(self.prefix.as_ref(), roots.prefix.as_ref())?
            && matches(self.emulator.as_ref(), roots.emulator.as_ref())?)
    }
}

pub(crate) struct Roots {
    game: Option<Dir>,
    prefix: Option<Dir>,
    emulator: Option<Dir>,
}

impl Roots {
    pub fn open<'a>(
        paths: &SaveRoots,
        targets: impl IntoIterator<Item = &'a SaveSelection>,
        lock: &InstallGuard,
    ) -> Result<Self> {
        let mut bases = BTreeSet::new();
        for target in targets {
            validate_target(target)?;
            if (target.base == SaveBase::Emulator) != paths.emulator.is_some() {
                return Err(fail(
                    SaveIssue::UnsafePath,
                    "save root does not match this installation",
                ));
            }
            bases.insert(target.base);
        }
        let game = if bases.contains(&SaveBase::Game) || lock.game.is_some() {
            let game = Dir::open(&paths.game)?;
            lock.check_game(&game)?;
            Some(game)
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
        let emulator = lock.check_emulator(paths)?;
        Ok(Self {
            game,
            prefix,
            emulator,
        })
    }

    pub fn identity(&self) -> Result<[Option<Identity>; 3]> {
        Ok([
            self.game.as_ref().map(Dir::identity).transpose()?,
            self.prefix.as_ref().map(Dir::identity).transpose()?,
            self.emulator.as_ref().map(Dir::identity).transpose()?,
        ])
    }

    pub fn durable_identity(&self) -> Result<RootsIdentity> {
        Ok(RootsIdentity {
            emulator: self
                .emulator
                .as_ref()
                .map(DirectoryIdentity::capture)
                .transpose()?,
            game: self
                .game
                .as_ref()
                .map(DirectoryIdentity::capture)
                .transpose()?,
            prefix: self
                .prefix
                .as_ref()
                .map(DirectoryIdentity::capture)
                .transpose()?,
        })
    }

    pub fn dir(&self, base: SaveBase) -> Result<&Dir> {
        match base {
            SaveBase::Game => &self.game,
            SaveBase::Prefix => &self.prefix,
            SaveBase::Emulator => &self.emulator,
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
    if target.base == SaveBase::Emulator && !crate::emulator::valid(&parts) {
        return Err(fail(
            SaveIssue::UnsafePath,
            "outside committed emulator save data",
        ));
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
        "fex-emu",
        "downloads",
        "pictures",
        "templates",
        "videos",
        "music",
    ]
    .iter()
    .any(|excluded| excluded.eq_ignore_ascii_case(name))
}

fn portable(game: &Dir, base: &Path, candidates: &mut Vec<SaveCandidate>) -> Result<()> {
    for entry in game.entries(8192)? {
        let Some(name) = entry.to_str() else { continue };
        let known = ["save", "saves", "savedata", "savegames"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name));
        let save_extension = Path::new(name).extension().is_some_and(|extension| {
            ["sav", "save", "rpgsave", "rmmzsave", "rvdata2"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
        if known || save_extension {
            candidates.push(SaveCandidate {
                selection: SaveSelection {
                    base: SaveBase::Game,
                    relative: base.join(&entry),
                },
                recommended: known && game.child(&entry).is_ok(),
            });
        }
    }
    Ok(())
}

/// Check only the install root, the selected executable's directory, and
/// immediate children of real Proton buckets. Never follow a user link.
pub(crate) fn discover(paths: &SaveRoots, game: &Dir) -> Result<Vec<SaveCandidate>> {
    if let Some(root) = &paths.emulator {
        return crate::emulator::discover(root);
    }
    let mut candidates = Vec::new();
    portable(game, Path::new(""), &mut candidates)?;
    if let Some(entry) = &paths.entry_dir {
        validate_target(&SaveSelection {
            base: SaveBase::Game,
            relative: entry.clone(),
        })?;
        if !candidates
            .iter()
            .any(|c| entry.starts_with(&c.selection.relative))
        {
            if let Ok(dir) = game.read_path(entry).and_then(Dir::from_file) {
                portable(&dir, entry, &mut candidates)?;
            }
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

#[derive(Default, Eq, PartialEq)]
pub(crate) struct Inventory {
    pub(crate) files: BTreeMap<SaveSelection, Stamp>,
    directories: BTreeMap<SaveSelection, Stamp>,
    skipped: usize,
}

impl Inventory {
    pub(crate) fn require_complete(&self) -> Result<()> {
        if self.skipped != 0 {
            return Err(fail(
                SaveIssue::UnsafePath,
                "selected save paths cannot be backed up completely",
            ));
        }
        Ok(())
    }
}

struct Scanner<'a> {
    limits: SaveLimits,
    cancel: &'a Cancellation,
    inventory: Inventory,
    record_directories: bool,
    visited: usize,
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
            self.inventory
                .files
                .insert(selection.clone(), Stamp::of(&metadata));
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
        if self.record_directories {
            self.inventory.directories.insert(selection.clone(), before);
        }
        for name in dir.entries(self.limits.max_files)? {
            check_cancel(self.cancel)?;
            let Some(text) = name.to_str() else {
                self.inventory.skipped += 1;
                continue;
            };
            if text.starts_with(".wdeck-save-")
                || (selection.base == SaveBase::Prefix && system_directory(text))
            {
                self.inventory.skipped += 1;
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
                    self.inventory.skipped += 1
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

pub(crate) fn scan(
    roots: &Roots,
    selected: &[SaveSelection],
    limits: SaveLimits,
    cancel: &Cancellation,
    record_directories: bool,
) -> Result<Inventory> {
    let mut scanner = Scanner {
        limits,
        cancel,
        inventory: Inventory::default(),
        record_directories,
        visited: 0,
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
    Ok(scanner.inventory)
}

pub(crate) fn candidate_proofs(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    selected: &[SaveSelection],
    cancel: &Cancellation,
) -> Result<BTreeMap<SaveSelection, [u8; 32]>> {
    if selected.is_empty() {
        return Ok(BTreeMap::new());
    }
    let roots = Roots::open(paths, selected, lock)?;
    let inventory = scan(&roots, selected, store.limits, cancel, true)?;
    inventory.require_complete()?;
    let mut contents = BTreeMap::new();
    let mut remaining = store.limits.max_bytes;
    for (target, stamp) in &inventory.files {
        let file = open_file(&roots, target)?.ok_or_else(|| {
            fail(
                SaveIssue::Changed,
                "candidate disappeared while being reviewed",
            )
        })?;
        if Stamp::of(&file.metadata()?) != *stamp {
            return Err(fail(
                SaveIssue::Changed,
                "candidate changed while being reviewed",
            ));
        }
        let content = transfer(file, None, remaining, cancel)?;
        remaining -= content.bytes;
        contents.insert(target.clone(), content);
    }
    if Roots::open(paths, selected, lock)?.identity()? != roots.identity()?
        || scan(&roots, selected, store.limits, cancel, true)? != inventory
    {
        return Err(fail(
            SaveIssue::Changed,
            "candidate set changed while being reviewed",
        ));
    }
    let mut proofs = BTreeMap::new();
    for selection in selected {
        check_cancel(cancel)?;
        let belongs = |target: &SaveSelection| {
            target.base == selection.base && target.relative.starts_with(&selection.relative)
        };
        let mut digest = Sha256::new();
        for (target, stamp) in inventory
            .directories
            .range(selection.clone()..)
            .take_while(|(target, _)| belongs(target))
        {
            digest.update(serde_json::to_vec(&(target, stamp))?);
        }
        for (target, content) in contents
            .range(selection.clone()..)
            .take_while(|(target, _)| belongs(target))
        {
            digest.update(serde_json::to_vec(&(
                target,
                inventory.files[target],
                content,
            ))?);
        }
        proofs.insert(selection.clone(), digest.finalize().into());
    }
    Ok(proofs)
}

pub(crate) fn write_record<T: Serialize>(directory: &Dir, name: &str, value: &T) -> Result<()> {
    write_record_file(directory, name, value).map(drop)
}

fn write_record_file<T: Serialize>(directory: &Dir, name: &str, value: &T) -> Result<File> {
    publish_file(directory, name, |file| {
        let mut writer = RecordWriter {
            inner: io::BufWriter::new(file),
            remaining: MAX_RECORD,
        };
        if let Err(error) = serde_json::to_writer(&mut writer, value) {
            if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                return Err(fail(SaveIssue::Limit, "save record exceeds size limit"));
            }
            return Err(io::Error::from(error).into());
        }
        writer.flush()?;
        Ok(())
    })
}

struct RecordWriter<W> {
    inner: W,
    remaining: u64,
}

impl<W: Write> Write for RecordWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "save record exceeds size limit",
            ));
        }
        let count = self.inner.write(bytes)?;
        self.remaining -= count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Put a completed, synced file at a new name without replacing an existing record.
pub(crate) fn publish_file(
    directory: &Dir,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<File> {
    let temporary = format!(".{name}.tmp-{}", Uuid::new_v4());
    let temp = OsStr::new(&temporary);
    let mut file = directory.create_file(temp, 0o600)?;
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        directory.rename_noreplace(temp, directory, OsStr::new(name))?;
        directory.sync()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = directory.unlink(temp, false);
    }
    result.map(|()| file)
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(
    directory: &Dir,
    name: &str,
) -> Result<T> {
    read_record_file(&directory.read(OsStr::new(name))?)
}

fn read_record_file<T: serde::de::DeserializeOwned>(file: &File) -> Result<T> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_RECORD {
        return Err(fail(SaveIssue::InvalidSnapshot, "invalid snapshot record"));
    }
    let mut input = io::BufReader::new(file.take(MAX_RECORD + 1));
    let value = serde_json::from_reader(&mut input).map_err(|error| {
        if error.is_io() {
            fail(SaveIssue::Io, "cannot read snapshot record")
        } else {
            fail(SaveIssue::InvalidSnapshot, "snapshot record is unreadable")
        }
    })?;
    if input.get_ref().limit() == 0 {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "snapshot record exceeds size limit",
        ));
    }
    Ok(value)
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
    open_snapshot_at(store, lock.install, &store_dir(lock)?, id)
}

fn open_snapshot_at(
    store: &SaveStore,
    install: Uuid,
    root: &Dir,
    id: SnapshotId,
) -> Result<(Dir, Manifest)> {
    let directory = root.child(OsStr::new(&id.to_string()))?;
    directory.check_private()?;
    let manifest: Manifest = read_record(&directory, MANIFEST)?;
    if manifest.version != 1
        || id != manifest.summary.id
        || install != manifest.summary.install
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotOwner {
    installation: Uuid,
    snapshot: SnapshotId,
    directory: RootIdentity,
}

fn creation_names(id: SnapshotId) -> (String, String) {
    (format!(".creating-{id}"), format!(".creating-{id}.json"))
}

fn retirement_names(id: SnapshotId) -> (String, String) {
    (format!(".retired-{id}"), format!(".retirement-{id}.json"))
}

fn canonical_uuid(name: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(name).ok()?;
    (name == id.to_string()).then_some(id)
}

fn temporary_record(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix('.'))
        .and_then(|name| name.split_once(".tmp-"))
        .is_some_and(|(record, id)| {
            matches!(record, MANIFEST | crate::exchange::PROVENANCE_RECORD)
                && canonical_uuid(id).is_some()
        })
}

fn snapshot_payload(dir: &Dir, unpublished: bool) -> Result<Vec<OsString>> {
    // A received snapshot can have a provenance record while its manifest is still temporary.
    let entries = dir.entries(if unpublished { 100_002 } else { 100_001 })?;
    for name in &entries {
        let blob = name
            .to_str()
            .and_then(|name| name.strip_prefix("blob-"))
            .is_some_and(|index| index.len() == 6 && index.bytes().all(|c| c.is_ascii_digit()));
        let metadata = dir.read(name)?.metadata()?;
        let known = name == MANIFEST
            || name == crate::exchange::PROVENANCE_RECORD
            || blob
            || (unpublished && temporary_record(name));
        if !known || !metadata.is_file() || metadata.nlink() != 1 {
            return Err(fail(
                SaveIssue::InvalidSnapshot,
                "unrecognized snapshot payload retained",
            ));
        }
    }
    Ok(entries)
}

fn check_directory_name(root: &Dir, name: &OsStr, dir: &Dir) -> Result<()> {
    if root.child(name)?.identity()? != dir.identity()? {
        return Err(fail(SaveIssue::Changed, "snapshot directory changed"));
    }
    Ok(())
}

fn remove_snapshot_dir(root: &Dir, name: &OsStr, dir: &Dir, unpublished: bool) -> Result<()> {
    dir.check_private()?;
    let entries = snapshot_payload(dir, unpublished)?;
    check_directory_name(root, name, dir)?;
    for entry in entries {
        dir.unlink(&entry, false)?;
    }
    dir.sync()?;
    check_directory_name(root, name, dir)?;
    root.unlink(name, true)?;
    root.sync()?;
    Ok(())
}

fn receipt_stamp(file: &File) -> Result<Stamp> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(fail(SaveIssue::InvalidSnapshot, "snapshot receipt changed"));
    }
    Ok(Stamp::of(&metadata))
}

fn remove_receipt(root: &Dir, name: &str, expected: Stamp) -> Result<()> {
    let name = OsStr::new(name);
    let current = root.read(name)?;
    if receipt_stamp(&current)? != expected {
        return Err(fail(SaveIssue::Changed, "snapshot receipt changed"));
    }
    root.unlink(name, false)?;
    root.sync()?;
    Ok(())
}

fn reclaim_snapshot(
    root: &Dir,
    lock: &InstallGuard,
    id: SnapshotId,
    (name, receipt): (String, String),
    unpublished: bool,
) -> Result<()> {
    let record = root.read(OsStr::new(&receipt))?;
    let stamp = receipt_stamp(&record)?;
    let proof: SnapshotOwner = read_record_file(&record)?;
    if receipt_stamp(&record)? != stamp
        || proof.installation != lock.install
        || proof.snapshot != id
    {
        return Err(fail(
            SaveIssue::InvalidSnapshot,
            "snapshot receipt identity mismatch",
        ));
    }
    let name = OsStr::new(&name);
    if let Some(dir) = private_child(root, name)? {
        if RootIdentity::from_dir(&dir)? != proof.directory {
            return Err(fail(
                SaveIssue::InvalidSnapshot,
                "snapshot directory changed",
            ));
        }
        // Retain a potentially complete ordinary snapshot for manual review.
        if unpublished && dir.has_name(OsStr::new(MANIFEST))? {
            return Ok(());
        }
        remove_snapshot_dir(root, name, &dir, unpublished)?;
    }
    // An orphan receipt alone conveys no authority over the published UUID directory.
    remove_receipt(root, &receipt, stamp)
}

fn reclaim_retired(root: &Dir, lock: &InstallGuard, id: SnapshotId) -> Result<()> {
    reclaim_snapshot(root, lock, id, retirement_names(id), false)
}

fn publish_retirement(lock: &InstallGuard, root: &Dir, id: SnapshotId, dir: &Dir) -> Result<()> {
    let (retired, receipt) = retirement_names(id);
    write_record(
        root,
        &receipt,
        &SnapshotOwner {
            installation: lock.install,
            snapshot: id,
            directory: RootIdentity::from_dir(dir)?,
        },
    )?;
    let name = id.to_string();
    let name = OsStr::new(&name);
    if root.child(name)?.identity()? != dir.identity()? {
        return Err(fail(
            SaveIssue::Changed,
            "snapshot changed before retirement",
        ));
    }
    root.rename_noreplace(name, root, OsStr::new(&retired))?;
    Ok(())
}

fn finish_retirement(root: &Dir, lock: &InstallGuard, id: SnapshotId) -> Result<()> {
    root.sync()?;
    reclaim_retired(root, lock, id)
}

fn retire(store: &SaveStore, lock: &InstallGuard, root: &Dir, snapshot: &Snapshot) -> Result<()> {
    let (dir, manifest) = open_snapshot_at(store, lock.install, root, snapshot.id)?;
    if manifest.summary != *snapshot {
        return Err(fail(
            SaveIssue::Changed,
            "snapshot changed before retirement",
        ));
    }
    publish_retirement(lock, root, snapshot.id, &dir)?;
    finish_retirement(root, lock, snapshot.id)
}

fn retry_retirements(root: &Dir, lock: &InstallGuard) {
    let Ok(names) = root.entries(MAX_CATALOG) else {
        return;
    };
    for name in names {
        let id = name
            .to_str()
            .and_then(|text| text.strip_prefix(".retirement-"))
            .and_then(|text| text.strip_suffix(".json"))
            .and_then(|text| Uuid::parse_str(text).ok());
        if let Some(id) = id {
            if name == retirement_names(id).1.as_str() {
                let _ = reclaim_retired(root, lock, id);
            }
        }
    }
}

fn creating_parent(lock: &InstallGuard) -> Result<Dir> {
    let parent = store_dir(lock)?;
    lock.recover_creating.call_once(|| {
        let Ok(entries) = parent.read_dir() else {
            return;
        };
        // Best effort with room for receipts beyond a full catalog. Collect
        // before deleting entries so changes do not alter this traversal.
        let ids: Vec<_> = entries
            .take(MAX_CATALOG + 256)
            .filter_map(|entry| {
                let name = entry.ok()?.file_name();
                canonical_uuid(
                    name.to_str()?
                        .strip_prefix(".creating-")?
                        .strip_suffix(".json")?,
                )
            })
            .collect();
        for id in ids {
            let _ = reclaim_snapshot(&parent, lock, id, creation_names(id), true);
        }
    });
    Ok(parent)
}

fn rotate_automatic(store: &SaveStore, lock: &InstallGuard, committed: &Snapshot, retain: usize) {
    // A cleanup failure cannot undo an already committed snapshot.
    let Ok(root) = store_dir(lock) else {
        return;
    };
    let Ok((listing, _)) = catalog(store, lock, &root, true) else {
        return;
    };
    // Never retire an older usable copy unless the new publication can be
    // opened under the same lock with its original identity and summary.
    if !listing.snapshots.contains(committed) {
        return;
    }
    let latest_trusted = if committed.kind == SnapshotKind::Automatic {
        Some(committed.id)
    } else {
        listing
            .snapshots
            .iter()
            .find(|entry| entry.kind == SnapshotKind::Automatic)
            .map(|entry| entry.id)
    };
    let older = listing.snapshots.into_iter().filter(|entry| {
        entry.id != committed.id
            && matches!(
                entry.kind,
                SnapshotKind::Automatic | SnapshotKind::UncertainExit
            )
    });
    // The published ID uses one slot even when its timestamp sorts behind earlier backups.
    for old in older.skip(retain - 1) {
        if Some(old.id) != latest_trusted {
            let _ = retire(store, lock, &root, &old);
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct RetirementTarget {
    identity: RootIdentity,
    record: [u8; 32],
    summary: Snapshot,
}

impl RetirementTarget {
    fn capture(directory: &Dir, manifest: Manifest) -> Result<Self> {
        struct HashWriter(Sha256);
        impl Write for HashWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut writer = HashWriter(Sha256::new());
        serde_json::to_writer(&mut writer, &manifest)?;
        Ok(Self {
            identity: RootIdentity::from_dir(directory)?,
            record: writer.0.finalize().into(),
            summary: manifest.summary,
        })
    }

    fn open(&self, store: &SaveStore, lock: &InstallGuard, root: &Dir) -> Result<Dir> {
        let (dir, manifest) = open_snapshot_at(store, lock.install, root, self.summary.id)?;
        if Self::capture(&dir, manifest)? != *self {
            return Err(fail(
                SaveIssue::Changed,
                "snapshot changed before retirement",
            ));
        }
        Ok(dir)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct RetirementPlan {
    requested: Option<SnapshotId>,
    candidates: Vec<RetirementTarget>,
}

impl RetirementPlan {
    pub(crate) fn snapshots(&self) -> impl ExactSizeIterator<Item = &Snapshot> {
        self.candidates.iter().map(|target| &target.summary)
    }
}

pub(crate) fn plan_retirement(
    store: &SaveStore,
    lock: &InstallGuard,
    requested: Option<SnapshotId>,
) -> Result<RetirementPlan> {
    let root = store_dir(lock)?;
    let (listing, _) = catalog(store, lock, &root, true)?;
    let newest_normal = listing
        .snapshots
        .iter()
        .find(|entry| entry.kind == SnapshotKind::Automatic)
        .map(|entry| entry.id);
    let selected = match requested {
        Some(id) => {
            let snapshot = listing
                .snapshots
                .iter()
                .find(|entry| entry.id == id)
                .ok_or_else(|| {
                    fail(
                        SaveIssue::Changed,
                        "the selected snapshot is no longer available",
                    )
                })?;
            if Some(id) == newest_normal
                || (snapshot.files > 0
                    && listing
                        .snapshots
                        .iter()
                        .all(|other| other.id == id || other.files == 0))
            {
                return Err(fail(
                    SaveIssue::ProtectedSnapshot,
                    "snapshot must be retained",
                ));
            }
            vec![snapshot]
        }
        None => listing
            .snapshots
            .iter()
            .filter(|entry| {
                matches!(
                    entry.kind,
                    SnapshotKind::Automatic | SnapshotKind::UncertainExit
                )
            })
            .skip(1)
            .filter(|entry| Some(entry.id) != newest_normal)
            .collect(),
    };
    let candidates = selected
        .into_iter()
        .map(|snapshot| {
            let (dir, manifest) = open_snapshot_at(store, lock.install, &root, snapshot.id)?;
            if manifest.summary != *snapshot {
                return Err(fail(
                    SaveIssue::Changed,
                    "snapshot changed before retirement",
                ));
            }
            RetirementTarget::capture(&dir, manifest)
        })
        .collect::<Result<_>>()?;
    Ok(RetirementPlan {
        requested,
        candidates,
    })
}

pub(crate) fn retire_reviewed(
    store: &SaveStore,
    lock: &InstallGuard,
    review: &RetirementPlan,
    retired: &mut Vec<SnapshotId>,
    cancel: &Cancellation,
) -> Result<()> {
    let root = store_dir(lock)?;
    retry_retirements(&root, lock);
    let current = plan_retirement(store, lock, review.requested)?;
    if current != *review {
        return Err(fail(SaveIssue::Changed, "snapshot retirement set changed"));
    }
    let removes_data = review.snapshots().any(|snapshot| snapshot.files > 0);
    let ids: BTreeSet<_> = review.snapshots().map(|snapshot| snapshot.id).collect();
    if removes_data {
        let (listing, _) = catalog(store, lock, &root, true)?;
        let mut usable = false;
        for keeper in listing
            .snapshots
            .iter()
            .filter(|snapshot| snapshot.files > 0 && !ids.contains(&snapshot.id))
        {
            check_cancel(cancel)?;
            let (dir, manifest) = open_snapshot_at(store, lock.install, &root, keeper.id)?;
            if verify_payload(&dir, &manifest, cancel).is_ok() {
                usable = true;
                break;
            }
        }
        if !usable {
            check_cancel(cancel)?;
            return Err(fail(
                SaveIssue::ProtectedSnapshot,
                "no verified backup would remain",
            ));
        }
    }
    for candidate in &review.candidates {
        check_cancel(cancel)?;
        // Reject unrecognized payload before any rename.
        snapshot_payload(&candidate.open(store, lock, &root)?, false)?;
    }
    for candidate in &review.candidates {
        check_cancel(cancel)?;
        let dir = candidate.open(store, lock, &root)?;
        publish_retirement(lock, &root, candidate.summary.id, &dir)?;
        retired.push(candidate.summary.id);
        finish_retirement(&root, lock, candidate.summary.id)?;
    }
    Ok(())
}

pub(crate) struct Builder {
    pub parent: Dir,
    pub dir: Dir,
    pub id: SnapshotId,
    scratch: String,
    receipt: Option<(String, Stamp)>,
    committed: bool,
    automatic_order: u64,
}

impl Builder {
    pub fn open(lock: &InstallGuard) -> Result<Self> {
        let mut builder = Self::create(creating_parent(lock)?, Uuid::new_v4())?;
        // Filesystems without a durable directory identity still support
        // ordinary snapshots. No cleanup after process loss is authorized there.
        let directory = match RootIdentity::from_dir(&builder.dir) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return Ok(builder),
            Err(error) => return Err(error.into()),
        };
        let (_, receipt) = creation_names(builder.id);
        let record = write_record_file(
            &builder.parent,
            &receipt,
            &SnapshotOwner {
                installation: lock.install,
                snapshot: builder.id,
                directory,
            },
        )?;
        builder.receipt = Some((receipt, receipt_stamp(&record)?));
        Ok(builder)
    }

    pub fn open_as(lock: &InstallGuard, id: SnapshotId) -> Result<Self> {
        // Exchange already persisted its own receipt before opening the builder.
        Self::create(store_dir(lock)?, id)
    }

    fn create(parent: Dir, id: SnapshotId) -> Result<Self> {
        let (scratch, _) = creation_names(id);
        let dir = parent.mkdir(OsStr::new(&scratch), 0o700)?;
        Ok(Self {
            parent,
            dir,
            id,
            scratch,
            receipt: None,
            committed: false,
            automatic_order: 0,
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
                automatic_order: self.automatic_order,
                entries,
            },
        )?;
        check_directory_name(&self.parent, OsStr::new(&self.scratch), &self.dir)?;
        self.parent.rename_noreplace(
            OsStr::new(&self.scratch),
            &self.parent,
            OsStr::new(&self.id.to_string()),
        )?;
        self.committed = true;
        self.parent.sync()?;
        if let Some((receipt, stamp)) = &self.receipt {
            let _ = remove_receipt(&self.parent, receipt, *stamp);
        }
        Ok(summary)
    }
}

pub(crate) fn discard_unpublished(lock: &InstallGuard, id: SnapshotId) -> Result<()> {
    let parent = store_dir(lock)?;
    let (name, _) = creation_names(id);
    let name = OsStr::new(&name);
    if let Some(dir) = private_child(&parent, name)? {
        remove_snapshot_dir(&parent, name, &dir, true)?;
    }
    Ok(())
}

impl Drop for Builder {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let name = OsStr::new(&self.scratch);
        if remove_snapshot_dir(&self.parent, name, &self.dir, true).is_err() {
            return;
        }
        if let Some((receipt, stamp)) = &self.receipt {
            let _ = remove_receipt(&self.parent, receipt, *stamp);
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
    capture_optional(store, lock, paths, selected, (kind, retain), None, cancel)?.ok_or_else(|| {
        fail(
            SaveIssue::Unavailable,
            "no files found in the selected save locations",
        )
    })
}

pub(crate) fn capture_complete(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    selected: &[SaveSelection],
    kind: SnapshotKind,
    cancel: &Cancellation,
) -> Result<Option<Snapshot>> {
    check_cancel(cancel)?;
    if selected.is_empty() {
        return Ok(None);
    }
    capture_optional(store, lock, paths, selected, (kind, 1), None, cancel)
}

pub(crate) fn capture_clear(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    review: &ClearReview,
    cancel: &Cancellation,
) -> Result<Snapshot> {
    capture_optional(
        store,
        lock,
        paths,
        &review.selected,
        (SnapshotKind::BeforeClear, 1),
        Some(&review.inventory),
        cancel,
    )?
    .ok_or_else(|| fail(SaveIssue::Unavailable, "no selected save files to clear"))
}

fn capture_optional(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    selected: &[SaveSelection],
    (kind, retain): (SnapshotKind, usize),
    reviewed: Option<&Inventory>,
    cancel: &Cancellation,
) -> Result<Option<Snapshot>> {
    if selected.is_empty() || selected.len() > 128 || retain == 0 || retain > 1000 {
        return Err(fail(
            SaveIssue::Limit,
            "invalid save selection or retention count",
        ));
    }
    let roots = Roots::open(paths, selected, lock)?;
    let selected: Vec<_> = selected
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect();
    let inventory = scan(&roots, &selected, store.limits, cancel, reviewed.is_some())?;
    check_cancel(cancel)?;
    if reviewed.is_some_and(|expected| expected != &inventory) {
        return Err(fail(
            SaveIssue::Changed,
            "save inventory changed since review",
        ));
    }
    if matches!(
        kind,
        SnapshotKind::BeforeClear | SnapshotKind::BeforeUninstall
    ) {
        inventory.require_complete()?;
    }
    if inventory.files.is_empty() {
        return Ok(None);
    }
    let automatic = matches!(kind, SnapshotKind::Automatic | SnapshotKind::UncertainExit);
    let order = if automatic {
        // Reclaim only previously retired directories before allocating new blobs.
        let root = creating_parent(lock)?;
        retry_retirements(&root, lock);
        let (_, last) = catalog(store, lock, &root, true)?;
        last.checked_add(1)
            .ok_or_else(|| fail(SaveIssue::Limit, "automatic backup sequence exhausted"))?
    } else {
        0
    };
    let mut builder = Builder::open(lock)?;
    builder.automatic_order = order;
    let mut entries = Vec::with_capacity(inventory.files.len());
    let mut remaining = store.limits.max_bytes;
    for (index, (target, stamp)) in inventory.files.iter().enumerate() {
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
    if Roots::open(paths, &selected, lock)?.identity()? != roots.identity()?
        || scan(&roots, &selected, store.limits, cancel, reviewed.is_some())? != inventory
    {
        return Err(fail(SaveIssue::Changed, "save set changed during snapshot"));
    }
    check_cancel(cancel)?;
    let snapshot = builder.commit(lock, kind, entries, inventory.skipped)?;
    if automatic {
        rotate_automatic(store, lock, &snapshot, retain);
    }
    Ok(Some(snapshot))
}

pub(crate) fn verify_payload(dir: &Dir, manifest: &Manifest, cancel: &Cancellation) -> Result<()> {
    for (index, entry) in manifest.entries.iter().enumerate() {
        check_cancel(cancel)?;
        if let Some(content) = entry.content {
            ensure_content(dir, index, content, cancel)?;
        }
    }
    Ok(())
}

pub(crate) fn verify_complete(
    store: &SaveStore,
    lock: &InstallGuard,
    paths: &SaveRoots,
    (selected, reviewed): (&[SaveSelection], Option<&Inventory>),
    id: SnapshotId,
    cancel: &Cancellation,
) -> Result<(Dir, Manifest, Roots)> {
    let (dir, manifest) = open_snapshot(store, lock, id)?;
    verify_payload(&dir, &manifest, cancel)?;
    let roots = Roots::open(paths, selected, lock)?;
    let inventory = scan(&roots, selected, store.limits, cancel, reviewed.is_some())?;
    if inventory.skipped != 0
        || inventory.files.len() != manifest.entries.len()
        || reviewed.is_some_and(|expected| expected != &inventory)
    {
        return Err(fail(
            SaveIssue::Changed,
            "selected saves changed before verification",
        ));
    }
    for entry in &manifest.entries {
        if !inventory.files.contains_key(&entry.target)
            || current_content(&roots, &entry.target, store.limits.max_bytes, cancel)?
                != entry.content
        {
            return Err(fail(
                SaveIssue::Changed,
                "selected saves no longer match their backup",
            ));
        }
    }
    if Roots::open(paths, selected, lock)?.identity()? != roots.identity()?
        || scan(&roots, selected, store.limits, cancel, reviewed.is_some())? != inventory
    {
        return Err(fail(
            SaveIssue::Changed,
            "selected save set changed during verification",
        ));
    }
    Ok((dir, manifest, roots))
}

pub(crate) fn list(store: &SaveStore, lock: &InstallGuard, root: &Dir) -> Result<SnapshotListing> {
    Ok(catalog(store, lock, root, false)?.0)
}

fn catalog(
    store: &SaveStore,
    lock: &InstallGuard,
    root: &Dir,
    by_order: bool,
) -> Result<(SnapshotListing, u64)> {
    let mut entries = SnapshotListing::default();
    let mut ordered = Vec::new();
    let mut last = 0;
    for id in published_ids(root)? {
        match open_snapshot_at(store, lock.install, root, id) {
            Ok((_, manifest)) => {
                let order = if by_order {
                    manifest.automatic_order
                } else {
                    0
                };
                last = last.max(order);
                ordered.push((order, manifest.summary));
            }
            Err(_) => entries.unavailable.push(id),
        }
    }
    ordered.sort_unstable_by_key(|(order, s)| {
        std::cmp::Reverse((*order, s.created_unix_millis, s.id))
    });
    entries.snapshots = ordered.into_iter().map(|(_, s)| s).collect();
    Ok((entries, last))
}

fn published_ids(root: &Dir) -> Result<impl Iterator<Item = SnapshotId>> {
    Ok(root.entries(MAX_CATALOG)?.into_iter().filter_map(|name| {
        let id = Uuid::parse_str(name.to_str()?).ok()?;
        (name == id.to_string().as_str()).then_some(id)
    }))
}

fn private_child(parent: &Dir, name: &OsStr) -> Result<Option<Dir>> {
    let directory = match parent.child(name) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    directory.check_private()?;
    Ok(Some(directory))
}

pub(crate) fn latest_backup(store: &SaveStore, install: Uuid) -> Result<Option<Manifest>> {
    let Some(room) = private_child(&store.root, OsStr::new(&install.to_string()))? else {
        return Ok(None);
    };
    let Some(root) = private_child(&room, OsStr::new(SNAPSHOTS))? else {
        return Ok(None);
    };
    let mut latest: Option<Manifest> = None;
    for id in published_ids(&root)? {
        let manifest = match open_snapshot_at(store, install, &root, id) {
            Ok((_, manifest)) => manifest,
            // Retention can remove a published entry during this unlocked read.
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(error)
                if matches!(
                    crate::issue(&error),
                    SaveIssue::InvalidSnapshot | SaveIssue::UnsafePath | SaveIssue::Limit
                ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        if !matches!(
            manifest.summary.kind,
            SnapshotKind::BeforeRestore | SnapshotKind::Received
        ) && latest.as_ref().is_none_or(|previous| {
            (previous.summary.created_unix_millis, previous.summary.id)
                < (manifest.summary.created_unix_millis, manifest.summary.id)
        }) {
            latest = Some(manifest);
        }
    }
    Ok(latest)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue;
    use serde::ser::SerializeSeq;
    use std::fs;

    #[test]
    fn creation_recovery_removes_owned_interruption_and_leaves_published_snapshots() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = SaveStore::open(&temp.path().join("store"))?;
        let install = Uuid::new_v4();
        let (interrupted_names, published, published_receipt) = {
            let lock = store.lock(install)?;
            let mut interrupted = Builder::open(&lock)?;
            interrupted
                .dir
                .create_file(OsStr::new(&blob_name(0)), 0o600)?;
            let temp = format!(".{MANIFEST}.tmp-{}", Uuid::new_v4());
            interrupted.dir.create_file(OsStr::new(&temp), 0o600)?;
            let names = creation_names(interrupted.id);
            assert!(interrupted.parent.has_name(OsStr::new(&names.1))?);
            interrupted.committed = true; // Simulate losing the worker before Drop can run.

            let current = Builder::open(&lock)?;
            let root = current.parent.clone_handle()?;
            let owner = SnapshotOwner {
                installation: install,
                snapshot: current.id,
                directory: RootIdentity::from_dir(&current.dir)?,
            };
            let (_, receipt) = creation_names(current.id);
            let published = current.commit(&lock, SnapshotKind::Manual, vec![], 0)?;
            assert!(!root.has_name(OsStr::new(&receipt))?);
            // Crash after the final rename and its sync, but before deleting the receipt.
            write_record(&root, &receipt, &owner)?;
            (names, published, receipt)
        };

        let lock = store.lock(install)?;
        let builder = Builder::open(&lock)?;
        let root = &builder.parent;
        assert!(!root.has_name(OsStr::new(&interrupted_names.0))?);
        assert!(!root.has_name(OsStr::new(&interrupted_names.1))?);
        assert!(!root.has_name(OsStr::new(&published_receipt))?);
        assert_eq!(store.list(&lock)?, [published]);
        Ok(())
    }

    #[test]
    fn creation_recovery_runs_once_even_with_another_builder_under_the_same_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock(Uuid::new_v4())?;
        let first = Builder::open(&lock)?;
        first.dir.create_file(OsStr::new(&blob_name(0)), 0o600)?;
        std::thread::scope(|tasks| -> Result<()> {
            tasks
                .spawn(|| -> Result<()> {
                    let second = Builder::open(&lock)?;
                    assert!(second.parent.has_name(OsStr::new(&first.scratch))?);
                    Ok(())
                })
                .join()
                .unwrap()
        })?;
        assert!(first.dir.has_name(OsStr::new(&blob_name(0)))?);
        Ok(())
    }

    #[test]
    fn creation_recovery_keeps_unknown_unproven_and_potentially_complete_payloads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = SaveStore::open(&temp.path().join("store"))?;
        let install = Uuid::new_v4();
        let lock = store.lock(install)?;
        let unknown = Builder::open(&lock)?;
        unknown.dir.create_file(OsStr::new(&blob_name(0)), 0o600)?;
        unknown.dir.mkdir(OsStr::new("unexpected"), 0o700)?;
        let unknown_names = creation_names(unknown.id);
        drop(unknown); // Normal Drop must not remove even the known sibling.

        let root = store_dir(&lock)?;
        let foreign = Uuid::new_v4();
        let foreign_names = creation_names(foreign);
        root.mkdir(OsStr::new(&foreign_names.0), 0o700)?;
        write_record(
            &root,
            &foreign_names.1,
            &SnapshotOwner {
                installation: install,
                snapshot: foreign,
                directory: RootIdentity::from_dir(&root)?,
            },
        )?;

        let mut complete = Builder::open(&lock)?;
        complete.dir.create_file(OsStr::new(MANIFEST), 0o600)?;
        let complete_names = creation_names(complete.id);
        complete.committed = true;

        let mut exchange = Builder::open_as(&lock, Uuid::new_v4())?;
        let exchange_names = creation_names(exchange.id);
        let tmp = format!(
            ".{}.tmp-{}",
            crate::exchange::PROVENANCE_RECORD,
            Uuid::new_v4()
        );
        exchange.dir.create_file(OsStr::new(&tmp), 0o600)?;
        let exchange_id = exchange.id;
        exchange.committed = true;
        drop((complete, exchange, lock));

        let lock = store.lock(install)?;
        let builder = Builder::open(&lock)?;
        for (directory, receipt) in [unknown_names.clone(), foreign_names, complete_names] {
            assert!(builder.parent.has_name(OsStr::new(&directory))?);
            assert!(builder.parent.has_name(OsStr::new(&receipt))?);
        }
        assert!(builder
            .parent
            .child(OsStr::new(&unknown_names.0))?
            .has_name(OsStr::new(&blob_name(0)))?);
        assert!(builder.parent.has_name(OsStr::new(&exchange_names.0))?);
        assert!(!builder.parent.has_name(OsStr::new(&exchange_names.1))?);
        discard_unpublished(&lock, exchange_id)?; // Exchange recovery has its own receipt.
        assert!(!builder.parent.has_name(OsStr::new(&exchange_names.0))?);
        Ok(())
    }

    #[test]
    fn only_unpublished_payloads_allow_canonical_temporary_record_names() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = Dir::open(temp.path())?;
        let name = format!(".{MANIFEST}.tmp-{}", Uuid::new_v4());
        dir.create_file(OsStr::new(&name), 0o600)?;
        assert_eq!(snapshot_payload(&dir, true)?, [OsString::from(&name)]);
        assert!(snapshot_payload(&dir, false).is_err());
        let alias = temp.path().join("blob-000000");
        fs::hard_link(temp.path().join(&name), &alias)?;
        assert!(snapshot_payload(&dir, true).is_err());
        fs::remove_file(alias)?;
        dir.create_file(OsStr::new(".manifest.json.tmp-invalid"), 0o600)?;
        assert!(snapshot_payload(&dir, true).is_err());
        Ok(())
    }

    #[test]
    fn builder_cannot_publish_a_replaced_scratch_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock(Uuid::new_v4())?;
        let builder = Builder::open(&lock)?;
        let parent = builder.parent.clone_handle()?;
        let id = builder.id.to_string();
        let scratch = OsStr::new(&builder.scratch);
        let saved = OsStr::new("renamed-scratch");
        parent.rename_noreplace(scratch, &parent, saved)?;
        parent.mkdir(scratch, 0o700)?;
        let error = builder
            .commit(&lock, SnapshotKind::Manual, vec![], 0)
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Changed);
        assert!(!parent.has_name(OsStr::new(&id))?);
        assert!(parent.child(saved)?.has_name(OsStr::new(MANIFEST))?);
        Ok(())
    }

    #[test]
    fn builder_commit_and_drop_preserve_a_replaced_creation_receipt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock(Uuid::new_v4())?;
        for publish in [true, false] {
            let builder = Builder::open(&lock)?;
            let id = builder.id;
            let parent = builder.parent.clone_handle()?;
            let (scratch, receipt) = creation_names(id);
            let receipt_name = OsStr::new(&receipt);
            let proof: SnapshotOwner = read_record(&parent, &receipt)?;
            let previous = format!(".previous-{id}");
            parent.rename_noreplace(receipt_name, &parent, OsStr::new(&previous))?;
            // Use identical contents so only the file identity distinguishes the replacement.
            write_record(&parent, &receipt, &proof)?;
            let replacement = receipt_stamp(&parent.read(receipt_name)?)?;

            if publish {
                assert_eq!(
                    builder.commit(&lock, SnapshotKind::Manual, vec![], 0)?.id,
                    id
                );
            } else {
                drop(builder);
            }
            assert_eq!(parent.has_name(OsStr::new(&id.to_string()))?, publish);
            assert!(!parent.has_name(OsStr::new(&scratch))?);
            assert_eq!(receipt_stamp(&parent.read(receipt_name)?)?, replacement);
        }
        Ok(())
    }

    fn set_snapshot_time(root: &Dir, id: SnapshotId, millis: u64) -> Result<()> {
        let directory = root.child(OsStr::new(&id.to_string()))?;
        let mut manifest: Manifest = read_record(&directory, MANIFEST)?;
        manifest.summary.created_unix_millis = millis;
        directory.unlink(OsStr::new(MANIFEST), false)?;
        write_record(&directory, MANIFEST, &manifest)
    }

    #[test]
    fn retirement_preserves_the_only_usable_copy_and_rejects_changed_reviews() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = temp.path().join("game");
        fs::create_dir(&game)?;
        fs::write(game.join("save.dat"), b"save")?;
        let paths = SaveRoots {
            emulator: None,
            game,
            entry_dir: None,
            prefix: None,
        };
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock_for(Uuid::new_v4(), &paths, None)?;
        let selected = [SaveSelection {
            base: SaveBase::Game,
            relative: "save.dat".into(),
        }];
        let cancel = Cancellation::default();
        let capture = || store.snapshot(&lock, &paths, &selected, SnapshotKind::Manual, 5, &cancel);
        let good = capture()?;
        let broken = capture()?;
        let root = store_dir(&lock)?;
        let directory = root.child(OsStr::new(&broken.id.to_string()))?;
        directory.unlink(OsStr::new(&blob_name(0)), false)?;
        let mut retired = Vec::new();
        let preview = store.review_retirement(&lock, Some(good.id))?;
        let error = store
            .retire_reviewed(&lock, &preview, &mut retired, &cancel)
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::ProtectedSnapshot);
        assert!(retired.is_empty());

        let preview = store.review_retirement(&lock, Some(broken.id))?;
        let mut changed: Manifest = read_record(&directory, MANIFEST)?;
        changed.entries[0].content.as_mut().unwrap().digest[0] ^= 1;
        directory.unlink(OsStr::new(MANIFEST), false)?;
        write_record(&directory, MANIFEST, &changed)?;
        let error = store
            .retire_reviewed(&lock, &preview, &mut retired, &cancel)
            .unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Changed);
        assert_eq!(store.list(&lock)?.len(), 2);
        assert!(retired.is_empty());

        let preview = store.review_retirement(&lock, Some(broken.id))?;
        store.retire_reviewed(&lock, &preview, &mut retired, &cancel)?;
        assert_eq!(retired, [broken.id]);
        assert_eq!(store.list(&lock)?.as_slice(), std::slice::from_ref(&good));
        let error = store.review_retirement(&lock, Some(good.id)).unwrap_err();
        assert_eq!(issue(&error), SaveIssue::ProtectedSnapshot);
        Ok(())
    }

    #[test]
    fn rotation_shares_slots_and_keeps_the_committed_id_across_clock_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = temp.path().join("game");
        fs::create_dir(&game)?;
        fs::write(game.join("save.dat"), b"first")?;
        let paths = SaveRoots {
            emulator: None,
            game,
            entry_dir: None,
            prefix: None,
        };
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock(Uuid::new_v4())?;
        let selection = [SaveSelection {
            base: SaveBase::Game,
            relative: "save.dat".into(),
        }];
        let capture = |kind, retain, cancel: &Cancellation| {
            store.snapshot(&lock, &paths, &selection, kind, retain, cancel)
        };
        let cancel = Cancellation::default();
        let old_trusted = capture(SnapshotKind::Automatic, 20, &cancel)?;
        let latest_trusted = capture(SnapshotKind::Automatic, 20, &cancel)?;
        let old_uncertain = capture(SnapshotKind::UncertainExit, 20, &cancel)?;
        let newest_uncertain = capture(SnapshotKind::UncertainExit, 20, &cancel)?;
        let unreadable = capture(SnapshotKind::Automatic, 20, &cancel)?;
        let root = store_dir(&lock)?;
        for (snapshot, millis) in [
            (&old_trusted, u64::MAX - 1),
            (&latest_trusted, u64::MAX - 2),
            (&old_uncertain, u64::MAX - 3),
            (&newest_uncertain, u64::MAX),
        ] {
            set_snapshot_time(&root, snapshot.id, millis)?;
        }
        root.child(OsStr::new(&unreadable.id.to_string()))?
            .unlink(OsStr::new(MANIFEST), false)?;
        let before = store.list_with_issues(&lock)?;
        assert_eq!(before.snapshots.len(), 4);
        assert_eq!(before.unavailable, [unreadable.id]);
        rotate_automatic(&store, &lock, &unreadable, 1);
        assert_eq!(store.list_with_issues(&lock)?, before);
        let cancelled = Cancellation::default();
        cancelled.cancel();
        let error = capture(SnapshotKind::UncertainExit, 1, &cancelled).unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Cancelled);
        assert_eq!(store.list_with_issues(&lock)?, before);

        let committed = capture(SnapshotKind::UncertainExit, 2, &cancel)?;
        let listing = store.list_with_issues(&lock)?;
        let ids: Vec<_> = listing
            .snapshots
            .iter()
            .map(|snapshot| snapshot.id)
            .collect();
        assert_eq!(ids, [newest_uncertain.id, latest_trusted.id, committed.id]);
        assert_eq!(listing.unavailable, [unreadable.id]);

        // When timestamps tie, a smaller committed ID would otherwise sort second.
        set_snapshot_time(&root, committed.id, u64::MAX)?;
        let keep = if committed.id < newest_uncertain.id {
            &committed
        } else {
            &newest_uncertain
        };
        let mut tied = keep.clone();
        tied.created_unix_millis = u64::MAX;
        rotate_automatic(&store, &lock, &tied, 1);
        let listing = store.list_with_issues(&lock)?;
        let ids: Vec<_> = listing
            .snapshots
            .iter()
            .map(|snapshot| snapshot.id)
            .collect();
        assert_eq!(ids, [keep.id, latest_trusted.id]);
        assert_eq!(listing.unavailable, [unreadable.id]);

        let trusted = capture(SnapshotKind::Automatic, 1, &cancel)?;
        let listing = store.list_with_issues(&lock)?;
        assert_eq!(listing.snapshots, [trusted]);
        assert_eq!(listing.unavailable, [unreadable.id]);
        Ok(())
    }

    #[test]
    fn rotation_recovers_retired_directory_after_manifest_removal_and_preserves_replacements(
    ) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let game = temp.path().join("game");
        fs::create_dir(&game)?;
        fs::write(game.join("save.dat"), b"first")?;
        let paths = SaveRoots {
            emulator: None,
            game,
            entry_dir: None,
            prefix: None,
        };
        let store = SaveStore::open(&temp.path().join("store"))?;
        let lock = store.lock(Uuid::new_v4())?;
        let selection = [SaveSelection {
            base: SaveBase::Game,
            relative: "save.dat".into(),
        }];
        let capture =
            |kind| store.snapshot(&lock, &paths, &selection, kind, 1, &Cancellation::default());
        let manual = capture(SnapshotKind::Manual)?;
        let old = capture(SnapshotKind::Automatic)?;
        let root = store_dir(&lock)?;
        let (retired, receipt) = retirement_names(old.id);
        let old_name = old.id.to_string();
        let dir = root.child(OsStr::new(&old_name))?;
        write_record(
            &root,
            &receipt,
            &SnapshotOwner {
                installation: lock.install,
                snapshot: old.id,
                directory: RootIdentity::from_dir(&dir)?,
            },
        )?;
        root.rename_noreplace(OsStr::new(&old_name), &root, OsStr::new(&retired))?;
        root.sync()?;
        dir.unlink(OsStr::new(MANIFEST), false)?;
        dir.sync()?;

        let unrelated = Uuid::new_v4();
        let (foreign, foreign_receipt) = retirement_names(unrelated);
        let foreign_dir = root.mkdir(OsStr::new(&foreign), 0o700)?;
        write_record(
            &foreign_dir,
            "blob-000000",
            &"leave unrelated payload intact",
        )?;
        write_record(
            &root,
            &foreign_receipt,
            &SnapshotOwner {
                installation: lock.install,
                snapshot: unrelated,
                directory: RootIdentity::from_dir(&dir)?,
            },
        )?;
        let (_, abandoned) = retirement_names(manual.id);
        let manual_dir = root.child(OsStr::new(&manual.id.to_string()))?;
        write_record(
            &root,
            &abandoned,
            &SnapshotOwner {
                installation: lock.install,
                snapshot: manual.id,
                directory: RootIdentity::from_dir(&manual_dir)?,
            },
        )?;
        let visible = store.list_with_issues(&lock)?;
        assert_eq!(visible.snapshots.as_slice(), std::slice::from_ref(&manual));
        assert!(visible.unavailable.is_empty());
        fs::write(paths.game.join("save.dat"), b"next")?;
        // Fail after recovery but before publication by limiting the payload.
        let mut small = SaveStore::open(&temp.path().join("store"))?;
        small.limits.max_bytes = 1;
        assert!(small
            .snapshot(
                &lock,
                &paths,
                &selection,
                SnapshotKind::Automatic,
                1,
                &Cancellation::default()
            )
            .is_err());
        assert!(!root.has_name(OsStr::new(&retired))?);
        let good = capture(SnapshotKind::Automatic)?;
        assert!(!root.has_name(OsStr::new(&retired))?);
        assert!(!root.has_name(OsStr::new(&receipt))?);
        assert!(!root.has_name(OsStr::new(&abandoned))?);
        assert_eq!(
            read_record::<String>(&foreign_dir, "blob-000000")?,
            "leave unrelated payload intact"
        );
        let snapshots = store.list(&lock)?;
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots.contains(&good));
        assert!(snapshots.contains(&manual));
        Ok(())
    }

    #[test]
    fn record_write_and_read_have_the_same_size_limit() -> Result<()> {
        struct Oversized;
        impl Serialize for Oversized {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let block = "x".repeat(1024 * 1024);
                let mut sequence = serializer.serialize_seq(Some(64))?;
                for _ in 0..64 {
                    sequence.serialize_element(&block)?;
                }
                sequence.end()
            }
        }

        let temp = tempfile::tempdir()?;
        let root = Dir::open(temp.path())?;
        let error = write_record(&root, "oversized.json", &Oversized).unwrap_err();
        assert_eq!(issue(&error), SaveIssue::Limit);
        assert!(root.entries(2)?.is_empty());
        let oversized = root.create_file(OsStr::new("oversized.json"), 0o600)?;
        oversized.set_len(MAX_RECORD + 1)?;
        let error = read_record::<serde_json::Value>(&root, "oversized.json").unwrap_err();
        assert_eq!(issue(&error), SaveIssue::InvalidSnapshot);
        Ok(())
    }
}
