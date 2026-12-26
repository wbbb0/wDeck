use crate::fs::{Dir, Identity, Stamp};
use crate::names::{component_key, path_key};
use crate::{
    problem, Cancellation, EntryCandidate, EntryKind, Issue, Limits, Result, WorkOptions, WorkPhase,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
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
        } else {
            None
        }
    }
}

/// Read-only access to one completed output, never to its unfinished siblings.
/// The stage remains exclusively owned by the copy worker.
pub struct EntryPreview {
    pub candidate: EntryCandidate,
    parent: Dir,
    stamp: Stamp,
}

impl EntryPreview {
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
            notify(EntryPreview {
                candidate: EntryCandidate {
                    path: path.into(),
                    kind,
                },
                parent,
                stamp: Stamp::of(&meta),
            });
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
    pub(crate) fn is_file(&self) -> bool {
        self.mode != 0
    }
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

    /// Compact recovery evidence. A rename changes the root ctime, while the
    /// digest still covers the complete directory contents and entry names.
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
    buffer: Vec<u8>,
    flush: crate::flush::FlushQueue,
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
            buffer: vec![0; 128 * 1024],
            flush: Default::default(),
        }
    }

    pub(crate) fn finish(mut self) -> Result<Tree> {
        self.flush.finish()?;
        self.tree
            .items
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        self.options
            .progress(self.phase, self.tree.bytes, self.tree.items.len());
        Ok(self.tree)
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
        let before = Stamp::of(&source.metadata()?);
        let mut seen = HashSet::new();
        let mut names = source.entries(self.remaining_items())?;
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
            self.tree.items.push(Item {
                path: path.into(),
                bytes: 0,
                digest: None,
                mode: 0,
                native_image: false,
                stamp: Some(Stamp::of(&metadata)),
            });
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
        let mode = 0o644 | (metadata.mode() & 0o111);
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
                native_image: header == *b"\x7fELF" || header.starts_with(b"#!"),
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
                self.options
                    .progress(self.phase, processed, self.tree.items.len());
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
            native_image: header == *b"\x7fELF" || header.starts_with(b"#!"),
            stamp: Some(stamp),
        });
        Ok(())
    }
}

pub(crate) fn scan_dir(dir: &Dir, limits: Limits, cancel: &Cancellation) -> Result<Tree> {
    let options = WorkOptions {
        limits,
        ..WorkOptions::default()
    };
    let mut walk = TreeWalk::new(&options, cancel, WorkPhase::Verify);
    walk.visit_dir(dir, Path::new(""), None)?;
    walk.finish()
}
