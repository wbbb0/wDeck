use crate::fs::{Dir, Identity, Stamp};
use crate::names::{component_key, path_key};
use crate::relocation::{check_payload_activity, Changes};
use crate::{
    problem, Cancellation, EntryCandidate, EntryKind, Issue, Limits, Result, WorkOptions, WorkPhase,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

impl EntryKind {
    pub fn from_name(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?;
        if extension.eq_ignore_ascii_case("exe") {
            Some(Self::WindowsExe)
        } else if extension.eq_ignore_ascii_case("jar") {
            Some(Self::JavaJar)
        } else if extension.eq_ignore_ascii_case("nup") {
            Some(Self::Nup)
        } else {
            None
        }
    }
}

/// Read-only access to one completed output, never to its unfinished siblings.
/// The stage remains exclusively owned by the preparation worker.
pub struct EntryPreview {
    pub candidate: EntryCandidate,
    parent: Dir,
    stamp: Stamp,
}

impl EntryPreview {
    pub(crate) fn new(path: &Path, kind: EntryKind, parent: Dir, meta: &Metadata) -> Self {
        Self {
            candidate: EntryCandidate {
                path: path.into(),
                kind,
            },
            parent,
            stamp: Stamp::of(meta),
        }
    }

    /// Archive manifests are built by scanning the extracted output. A
    /// replacement under the same relative name cannot inherit its evidence.
    pub fn matches_archive(&self, prepared: &crate::Prepared) -> bool {
        let files = &prepared.tree.items;
        prepared.archive.is_some()
            && files
                .binary_search_by(|item| item.path.cmp(&self.candidate.path))
                .is_ok_and(|i| files[i].is_file() && files[i].stamp == Some(self.stamp))
    }

    pub fn open(&self) -> Result<File> {
        let name = self
            .candidate
            .path
            .file_name()
            .ok_or_else(|| problem(Issue::UnsafePath, "missing entry"))?;
        let file = self.parent.read(name)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 || Stamp::of(&meta) != self.stamp {
            return Err(problem(Issue::SourceChanged, "copied entry changed"));
        }
        Ok(file)
    }
}

impl WorkOptions {
    pub(crate) fn copied_entry(&self, path: &Path, parent: &Dir, output: &File) {
        let Some(notify) = &self.on_entry else { return };
        let Some(kind) = EntryKind::from_name(path) else {
            return;
        };
        // A preview is optional. Handle pressure must not fail the copy.
        if let (Ok(parent), Ok(meta)) = (parent.clone_handle(), output.metadata()) {
            notify(EntryPreview::new(path, kind, parent, &meta));
        }
    }
}

pub(crate) fn check_space(destination: &Dir, bytes: u64, reserve: u64) -> Result<()> {
    if destination.available()? < bytes.saturating_add(reserve) {
        return Err(problem(Issue::NoSpace, "insufficient staging space"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) identity: Identity,
    pub(crate) stamp: Stamp,
    pub(crate) directory: bool,
}

impl Binding {
    pub(crate) fn of(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            identity: Identity::of(file)?,
            stamp: Stamp::of(&metadata),
            directory: metadata.is_dir(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Item {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
    pub(crate) digest: Option<[u8; 32]>,
    mode: u32,
    #[serde(default)]
    native_image: bool,
    /// In-place indexes compare these on the second walk. Copy manifests
    /// also retain them to authenticate the original for optional cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stamp: Option<Stamp>,
}

impl Item {
    pub(crate) fn directory(path: &Path, metadata: &Metadata) -> Self {
        Self {
            path: path.into(),
            bytes: 0,
            digest: None,
            mode: 0,
            native_image: false,
            stamp: Some(Stamp::of(metadata)),
        }
    }

    pub(crate) fn downloaded_file(
        path: &Path,
        metadata: &Metadata,
        digest: [u8; 32],
        header: [u8; 4],
    ) -> Self {
        Self {
            path: path.into(),
            bytes: metadata.len(),
            digest: Some(digest),
            mode: 0o644 | (metadata.mode() & 0o111),
            native_image: is_native_image(header),
            stamp: Some(Stamp::of(metadata)),
        }
    }

    pub(crate) fn is_file(&self) -> bool {
        self.mode != 0
    }
}

fn is_native_image(header: [u8; 4]) -> bool {
    header == *b"\x7fELF" || header.starts_with(b"#!")
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Tree {
    pub(crate) items: Vec<Item>,
    pub(crate) bytes: u64,
    #[serde(default)]
    pub(crate) indexed: bool,
}

impl Tree {
    pub(crate) fn empty() -> Self {
        Self {
            items: Vec::new(),
            bytes: 0,
            indexed: false,
        }
    }

    pub(crate) fn candidates(&self) -> Vec<EntryCandidate> {
        let mut entries: Vec<_> = self
            .items
            .iter()
            .filter_map(|item| {
                if !item.is_file() {
                    return None;
                }
                let kind = EntryKind::from_name(&item.path).or_else(|| {
                    (item.mode & 0o111 != 0 && item.native_image)
                        .then_some(EntryKind::NativeExecutable)
                })?;
                Some(EntryCandidate {
                    path: item.path.clone(),
                    kind,
                })
            })
            .collect();
        entries.sort_by_key(|entry| (entry.path.components().count(), entry.path.clone()));
        entries
    }

    pub(crate) fn matches_content(&self, other: &Self) -> bool {
        if self.indexed || other.indexed {
            return self == other;
        }
        self.bytes == other.bytes
            && self.items.len() == other.items.len()
            && self.items.iter().zip(&other.items).all(|(left, right)| {
                left.path == right.path
                    && left.bytes == right.bytes
                    && left.digest == right.digest
                    && left.mode & 0o111 == right.mode & 0o111
            })
    }

    pub(crate) fn verify_download(&mut self, observed: &Self) -> Result<()> {
        self.items
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        let same_inventory = self.bytes == observed.bytes
            && self.items.len() == observed.items.len()
            && self
                .items
                .iter_mut()
                .zip(&observed.items)
                .all(|(written, actual)| {
                    if written.path != actual.path || written.is_file() != actual.is_file() {
                        return false;
                    }
                    if written.is_file() {
                        written.stamp == actual.stamp
                            && written.bytes == actual.bytes
                            && (observed.indexed || written.digest == actual.digest)
                    } else {
                        let same_directory = written
                            .stamp
                            .zip(actual.stamp)
                            .is_some_and(|(written, actual)| written.object() == actual.object());
                        written.stamp = actual.stamp;
                        same_directory
                    }
                });
        if !same_inventory {
            return Err(problem(Issue::SourceChanged, "download contents changed"));
        }
        Ok(())
    }

    /// Compact recovery evidence. A rename changes the root ctime, while the
    /// digest still covers the complete directory contents and entry names.
    pub(crate) fn user_content_digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(self.content_digest());
        for entry in &self.items {
            if let Some((mode, seconds, nanos)) = entry.stamp.map(|stamp| stamp.portable_metadata())
            {
                digest.update(mode.to_le_bytes());
                digest.update(seconds.to_le_bytes());
                digest.update(nanos.to_le_bytes());
            }
        }
        digest.finalize().into()
    }

    pub(crate) fn content_digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        for item in &self.items {
            let path = item.path.as_os_str().as_bytes();
            digest.update((path.len() as u64).to_le_bytes());
            digest.update(path);
            digest.update(item.bytes.to_le_bytes());
            digest.update((item.mode & 0o111).to_le_bytes());
            digest.update([u8::from(item.is_file())]);
            if let Some(content) = item.digest {
                digest.update(content);
            }
        }
        digest.finalize().into()
    }
}

pub(crate) struct TreeWalk<'a> {
    options: &'a WorkOptions,
    cancel: &'a Cancellation,
    phase: WorkPhase,
    tree: Tree,
    reported: u64,
    pub(crate) input_bytes: Option<u64>,
    buffer: Vec<u8>,
    flush: crate::flush::FlushQueue,
    changes: Option<Changes>,
    user_files: bool,
    index_budget: Option<(usize, usize)>,
}

impl<'a> TreeWalk<'a> {
    /// Inventory for an in-place registration. No payload copy or hashing.
    pub(crate) fn index(
        options: &'a WorkOptions,
        cancel: &'a Cancellation,
        phase: WorkPhase,
    ) -> Self {
        let mut walk = Self::new(options, cancel, phase);
        walk.tree.indexed = true;
        walk
    }
    pub(crate) fn new(
        options: &'a WorkOptions,
        cancel: &'a Cancellation,
        phase: WorkPhase,
    ) -> Self {
        Self {
            options,
            cancel,
            phase,
            tree: Tree::empty(),
            reported: 0,
            input_bytes: None,
            buffer: vec![0; 128 * 1024],
            flush: Default::default(),
            changes: None,
            user_files: false,
            index_budget: None,
        }
    }

    pub(crate) fn for_user_files(
        options: &'a WorkOptions,
        cancel: &'a Cancellation,
        phase: WorkPhase,
    ) -> Self {
        let mut walk = Self::new(options, cancel, phase);
        walk.user_files = true;
        walk
    }

    pub(crate) fn finish(self) -> Result<Tree> {
        let mut tree = self.finish_unordered()?;
        tree.items
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(tree)
    }

    /// The patch index groups siblings itself instead of sorting by full path.
    fn finish_unordered(mut self) -> Result<Tree> {
        self.flush.finish()?;
        self.options.progress_with_total(
            self.phase,
            self.tree.bytes,
            self.tree.items.len(),
            self.input_bytes,
        );
        Ok(self.tree)
    }

    /// Watch each directory before reading its entries. A partial watch
    /// is discarded by visit_dir, so callers can fall back to revalidation.
    fn scan_watched(&mut self, dir: &Dir) -> Result<Option<Changes>> {
        if dir.supports_live_stamps() {
            self.changes = Changes::new().ok();
        }
        self.visit_dir(dir, Path::new(""), None)?;
        Ok(self.changes.take())
    }

    /// Account for queued siblings too, before retaining a directory listing.
    pub(crate) fn limit_index_paths(&mut self, bytes: usize) {
        self.index_budget = Some((self.options.limits.entries, bytes));
    }

    fn remaining_items(&self) -> usize {
        self.options.limits.entries - self.tree.items.len()
    }

    pub(crate) fn visit_dir(
        &mut self,
        source: &Dir,
        path: &Path,
        destination: Option<&Dir>,
    ) -> Result<()> {
        self.cancel.check()?;
        if self.changes.as_mut().is_some_and(|changes| {
            changes
                .watch_publication(source, !self.tree.indexed && path.as_os_str().is_empty())
                .is_err()
        }) {
            self.changes = None;
        }
        let before = Stamp::of(&source.metadata()?);
        let mut seen = HashSet::new();
        let mut names = if let Some((entries, bytes)) = self.index_budget.as_mut() {
            let mut names = Vec::new();
            let prefix = path.as_os_str().len() + usize::from(!path.as_os_str().is_empty());
            for entry in source.read_dir()? {
                self.cancel.check()?;
                let name = entry?.file_name();
                *entries = entries
                    .checked_sub(1)
                    .ok_or_else(|| problem(Issue::Limit, "input has too many entries"))?;
                *bytes = bytes
                    .checked_sub(prefix + name.len())
                    .ok_or_else(|| problem(Issue::Limit, "input paths exceed index budget"))?;
                names.push(name);
            }
            names
        } else {
            source.entries(self.remaining_items())?
        };
        if self.options.on_entry.is_some() && destination.is_some() {
            names.sort_by_key(|name| EntryKind::from_name(Path::new(name)).is_none());
        }
        for name in names {
            self.cancel.check()?;
            let key = component_key(
                name.to_str()
                    .ok_or_else(|| problem(Issue::UnsafePath, "path is not UTF-8"))?,
            )?;
            if !seen.insert(key) {
                return Err(problem(Issue::Conflict, "source contains colliding names"));
            }
            let child_path = path.join(&name);
            if self.user_files {
                crate::file_actions::payload::verify_name(&child_path)?;
            }
            self.visit_file(
                source.read(&name)?,
                &child_path,
                destination.map(|dir| (dir, name.as_os_str())),
            )?;
        }
        if before != Stamp::of(&source.metadata()?) {
            return Err(problem(
                Issue::SourceChanged,
                "directory changed during scan",
            ));
        }
        if let Some(destination) = destination {
            if self.user_files {
                user_metadata(&source.duplicate_file()?, &destination.duplicate_file()?)?;
            }
            destination.sync()?;
        }
        Ok(())
    }

    pub(crate) fn visit_file(
        &mut self,
        mut file: File,
        path: &Path,
        destination: Option<(&Dir, &OsStr)>,
    ) -> Result<()> {
        self.cancel.check()?;
        path_key(path, self.options.limits.depth)?;
        if self.remaining_items() == 0 {
            return Err(problem(Issue::Limit, "input has too many entries"));
        }
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            self.tree.items.push(Item::directory(path, &metadata));
            let output = destination
                .map(|(dir, name)| dir.mkdir(name, 0o755))
                .transpose()?;
            self.visit_dir(&Dir::from_file(file)?, path, output.as_ref())?;
            return Ok(());
        }
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(problem(
                Issue::UnsafePath,
                "hard links and special files are unsupported",
            ));
        }
        let bytes = metadata.len();
        let total = self
            .tree
            .bytes
            .checked_add(bytes)
            .filter(|total| *total <= self.options.limits.bytes)
            .ok_or_else(|| problem(Issue::Limit, "input exceeds byte limit"))?;
        let stamp = Stamp::of(&metadata);
        let mode = if self.user_files {
            metadata.mode() & 0o777
        } else {
            0o644 | (metadata.mode() & 0o111)
        };
        if self.tree.indexed {
            if destination.is_some() {
                return Err(problem(Issue::UnsafePath, "index cannot copy data"));
            }
            let mut header = [0u8; 4];
            if mode & 0o111 != 0 {
                file.read_exact(&mut header[..bytes.min(4) as usize])?;
            }
            if stamp != Stamp::of(&file.metadata()?) {
                return Err(problem(
                    Issue::SourceChanged,
                    "file changed during indexing",
                ));
            }
            self.tree.bytes = total;
            self.tree.items.push(Item {
                path: path.into(),
                bytes,
                digest: None,
                mode,
                native_image: is_native_image(header),
                stamp: Some(stamp),
            });
            if self.tree.items.len().is_multiple_of(128) {
                self.options
                    .progress(self.phase, total, self.tree.items.len());
            }
            return Ok(());
        }
        let mut output = if let Some((dir, name)) = destination {
            check_space(dir, bytes, self.options.limits.keep_free_bytes)?;
            Some(dir.create_file(name, mode)?)
        } else {
            None
        };
        let mut hasher = Sha256::new();
        let mut read = 0_u64;
        let mut header = [0u8; 4];
        loop {
            self.cancel.check()?;
            let length = file.read(&mut self.buffer)?;
            if length == 0 {
                break;
            }
            if read < 4 {
                let offset = read as usize;
                let n = (4 - offset).min(length);
                header[offset..offset + n].copy_from_slice(&self.buffer[..n]);
            }
            read += length as u64;
            if read > bytes {
                return Err(problem(Issue::SourceChanged, "file grew during processing"));
            }
            hasher.update(&self.buffer[..length]);
            if let Some(output) = &mut output {
                output.write_all(&self.buffer[..length])?;
            }
            let processed = self.tree.bytes + read;
            if processed - self.reported >= 4 * 1024 * 1024 {
                if let Some((dir, _)) = destination {
                    check_space(dir, 0, self.options.limits.keep_free_bytes)?;
                }
                self.options.progress_with_total(
                    self.phase,
                    processed,
                    self.tree.items.len(),
                    self.input_bytes,
                );
                self.reported = processed;
            }
        }
        if read != bytes || stamp != Stamp::of(&file.metadata()?) {
            return Err(problem(
                Issue::SourceChanged,
                "file changed during processing",
            ));
        }
        if let Some(output) = output {
            // Set the intended execute bits even under a restrictive umask.
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(std::fs::Permissions::from_mode(mode))?;
            if self.user_files {
                user_metadata(&file, &output)?;
            }
            if let Some((parent, _)) = destination {
                self.options.copied_entry(path, parent, &output);
            }
            self.flush.submit(output, None, bytes)?;
        }
        self.tree.bytes = total;
        self.tree.items.push(Item {
            path: path.into(),
            bytes,
            digest: Some(hasher.finalize().into()),
            mode,
            native_image: is_native_image(header),
            stamp: Some(stamp),
        });
        Ok(())
    }
}

fn user_metadata(source: &File, destination: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    let original = source.metadata()?;
    let xattrs = unsafe { libc::flistxattr(source.as_raw_fd(), std::ptr::null_mut(), 0) };
    if original.mode() & 0o7000 != 0 || xattrs > 0 {
        return Err(problem(
            Issue::Unsupported,
            "special permissions or attributes cannot be copied",
        ));
    }
    if xattrs < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EOPNOTSUPP) {
        return Err(std::io::Error::last_os_error().into());
    }
    destination.set_permissions(std::fs::Permissions::from_mode(original.mode() & 0o777))?;
    destination.set_times(std::fs::FileTimes::new().set_modified(original.modified()?))?;
    Ok(())
}

pub(crate) fn scan_dir(dir: &Dir, limits: Limits, cancel: &Cancellation) -> Result<Tree> {
    let options = scan_options(limits, cancel);
    let mut walk = TreeWalk::new(&options, cancel, WorkPhase::Verify);
    walk.visit_dir(dir, Path::new(""), None)?;
    walk.finish()
}

pub(crate) fn scan_inventory(
    dir: &Dir,
    options: &WorkOptions,
    cancel: &Cancellation,
) -> Result<Tree> {
    let mut walk = TreeWalk::index(options, cancel, WorkPhase::Verify);
    walk.visit_dir(dir, Path::new(""), None)?;
    walk.finish()
}

pub(crate) fn scan_for_publication(
    dir: &Dir,
    limits: Limits,
    cancel: &Cancellation,
) -> Result<(Tree, Option<Changes>)> {
    let options = scan_options(limits, cancel);
    let mut walk = TreeWalk::new(&options, cancel, WorkPhase::Verify);
    let changes = walk.scan_watched(dir)?;
    Ok((walk.finish()?, changes))
}

pub(crate) struct PatchWatch {
    pub(crate) changes: Changes,
    pub(crate) mount_epoch: [u8; 32],
}

pub(crate) fn scan_patch_inventory(
    dir: &Dir,
    limits: Limits,
    cancel: &Cancellation,
    path_bytes: usize,
) -> Result<(Tree, Option<PatchWatch>)> {
    let mount_epoch = crate::fs::mount_snapshot()?.1;
    let options = scan_options(limits, cancel);
    let mut walk = TreeWalk::index(&options, cancel, WorkPhase::Scan);
    walk.limit_index_paths(path_bytes);
    let changes = walk.scan_watched(dir)?;
    let tree = walk.finish_unordered()?;
    cancel.check()?;
    if let Some(watch) = &changes {
        watch.check()?;
    }
    Ok((
        tree,
        changes.map(|changes| PatchWatch {
            changes,
            mount_epoch,
        }),
    ))
}

fn scan_options(limits: Limits, cancel: &Cancellation) -> WorkOptions {
    WorkOptions {
        limits,
        progress: cancel.progress.clone(),
        ..WorkOptions::default()
    }
}

/// In-memory evidence from the current full scan of the private payload.
/// Recovery has only the durable manifest and must always reread contents.
pub(crate) struct LivePayload {
    pub(crate) tree: Tree,
    pub(crate) changes: Changes,
}

impl LivePayload {
    pub(crate) fn verify(&self, dir: &Dir, cancel: &Cancellation) -> Result<()> {
        self.changes.check()?;
        if !dir.supports_live_stamps() {
            return Err(problem(
                Issue::Unsupported,
                "filesystem requires content verification",
            ));
        }
        for item in &self.tree.items {
            cancel.check()?;
            let meta = dir.metadata_path(&item.path)?;
            let expected_type = if item.is_file() {
                meta.is_file() && meta.nlink() == 1
            } else {
                meta.is_dir()
            };
            if !expected_type || item.stamp != Some(Stamp::of(&meta)) {
                return Err(problem(Issue::SourceChanged, "verified payload changed"));
            }
        }
        // Inotify does not see writes through an existing memory mapping.
        // Check for other processes using any of the verified entries once.
        check_payload_activity(&self.tree, cancel)?;
        self.changes.check()
    }
}
