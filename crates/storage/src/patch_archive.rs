//! Restricted patch archives. Run on an I/O worker, including dropping a
//! Selection. The caller owns application authorization and protects *all*
//! original volumes in addition to the extracted folder.
pub(crate) mod catalog;
pub(crate) mod decoder;
#[cfg(test)]
mod tests;
mod zip;

use crate::{
    fs::{remove_child, Dir, Stamp},
    names::absolute_path,
    patch::{Folder, Index, MemberId},
    problem, rar,
    tree::{check_space, Tree, TreeWalk},
    Cancellation, Issue, Limits, RarBackend, Result, RootIdentity, SessionPassword, WorkOptions,
    WorkPhase,
};
use catalog::Plan;
use std::{
    ffi::{OsStr, OsString},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasswordError {
    Required,
    Incorrect,
    Unsupported,
}

impl std::fmt::Display for PasswordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("archive password unavailable or incompatible")
    }
}

impl std::error::Error for PasswordError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Format {
    Zip,
    SevenZip,
    Rar,
}

fn format(path: &Path) -> Option<Format> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "zip" => Some(Format::Zip),
        "7z" => Some(Format::SevenZip),
        _ if rar::source_volume_group(path).is_some() => Some(Format::Rar),
        _ => None,
    }
}

/// Pure filename filter for UI lists. A candidate still needs a backend
/// check and a successful scan, including verification of its actual format.
pub fn available(path: &Path) -> bool {
    format(path).is_some()
}

/// Runtime dependency check. Use on an I/O worker, not for each UI row.
pub fn supported(path: &Path) -> bool {
    format(path).is_some_and(|f| RarBackend::discover_decoder(f != Format::Rar).is_some())
}

fn changed() -> anyhow::Error {
    problem(Issue::SourceChanged, "patch archive source changed")
}

fn invalid() -> anyhow::Error {
    problem(Issue::InvalidArchive, "incomplete or invalid patch archive")
}

struct Room {
    parent: Dir,
    name: OsString,
    dir: Dir,
}

impl Room {
    fn new(scratch: &Path, identity: &RootIdentity) -> Result<Self> {
        let parent = identity.open_verified(scratch)?;
        parent.check_private()?;
        let name = OsString::from(format!("patch-{}", Uuid::new_v4()));
        let dir = parent.mkdir(&name, 0o700)?;
        Ok(Self { parent, name, dir })
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        if let (Ok(expected), Ok(found)) = (
            self.dir.identity(),
            self.parent.child(&self.name).and_then(|d| d.identity()),
        ) {
            if found == expected {
                let _ = remove_child(&self.parent, &self.name, 70);
            }
        }
    }
}

struct Source {
    directory: PathBuf,
    origin: RootIdentity,
    mount: u64,
    selected: OsString,
    format: Format,
    limits: Limits,
}

impl Source {
    fn open(path: &Path, limits: Limits) -> Result<Self> {
        absolute_path(path)?;
        let directory = path.parent().ok_or_else(invalid)?.to_owned();
        let parent = RootIdentity::open_local_dir(&directory)?;
        Ok(Self {
            directory,
            origin: RootIdentity::from_dir(&parent)?,
            mount: parent.mount_id()?,
            selected: path.file_name().ok_or_else(invalid)?.to_owned(),
            format: format(path)
                .ok_or_else(|| problem(Issue::Unsupported, "unsupported patch archive type"))?,
            limits,
        })
    }

    fn group(&self) -> Result<(Dir, Vec<(OsString, String)>)> {
        let parent = self.origin.open_verified(&self.directory)?;
        if parent.mount_id()? != self.mount {
            return Err(changed());
        }
        let volumes = match self.format {
            Format::Rar => {
                let group =
                    rar::archive_volumes(parent.entries(self.limits.entries)?, &self.selected)?;
                if group.missing || !group.data.iter().any(|(name, _)| *name == self.selected) {
                    return Err(problem(
                        Issue::MissingVolume,
                        "incomplete patch archive volume group",
                    ));
                }
                group.data
            }
            Format::Zip => vec![(self.selected.clone(), "archive.zip".into())],
            Format::SevenZip => vec![(self.selected.clone(), "archive.7z".into())],
        };
        Ok((parent, volumes))
    }

    fn read(&self, input: Option<&Dir>, cancel: &Cancellation) -> Result<Tree> {
        cancel.check()?;
        let (parent, volumes) = self.group()?;
        let options = WorkOptions {
            limits: self.limits,
            progress: cancel.progress.clone(),
            ..Default::default()
        };
        let mut walk = TreeWalk::new(&options, cancel, WorkPhase::ReadVolumes);
        for (name, staged) in volumes {
            cancel.check()?;
            let mut file = parent.read_at(&name, true)?;
            let valid = match self.format {
                Format::Rar => rar::valid_signature(&mut file)?,
                Format::Zip | Format::SevenZip => {
                    let mut signature = [0u8; 6];
                    file.read_at(&mut signature, 0)? == 6
                        && match self.format {
                            Format::Zip => signature.starts_with(b"PK\x03\x04"),
                            _ => signature == *b"7z\xbc\xaf\x27\x1c",
                        }
                }
            };
            if !valid {
                return Err(invalid());
            }
            walk.visit_file(
                file,
                Path::new(&name),
                input.map(|d| (d, OsStr::new(&staged))),
            )?;
        }
        walk.finish()
    }

    fn recheck(&self, tree: &Tree, cancel: &Cancellation) -> Result<Vec<String>> {
        cancel.check()?;
        let (parent, volumes) = self.group()?;
        if volumes.len() != tree.items.len() {
            return Err(changed());
        }
        let mut staged = Vec::with_capacity(volumes.len());
        for (name, slot) in volumes {
            cancel.check()?;
            let pos = tree
                .items
                .binary_search_by(|v| v.path.as_os_str().cmp(&name))
                .map_err(|_| changed())?;
            if tree.items[pos].stamp != Some(Stamp::of(&parent.read_at(&name, true)?.metadata()?)) {
                return Err(changed());
            }
            staged.push(slot);
        }
        Ok(staged)
    }
}

pub struct Archive {
    source: Source,
    scratch: PathBuf,
    scratch_origin: RootIdentity,
    tree: Tree,
    index: Index,
    backend: RarBackend,
}

pub struct Selection {
    folder: Folder,
    ids: Vec<MemberId>,
    _room: Room,
}

impl Selection {
    /// Pass this folder, None and ids() to the same preview/publication
    /// path as directory sources. Keep the Selection alive through use.
    pub fn folder(&self) -> &Folder {
        &self.folder
    }

    pub fn ids(&self) -> &[MemberId] {
        &self.ids
    }
}

impl Archive {
    pub fn scan(
        path: &Path,
        scratch: &Path,
        limits: Limits,
        password: Option<&SessionPassword>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        cancel.check()?;
        let format = format(path)
            .ok_or_else(|| problem(Issue::Unsupported, "unsupported patch archive type"))?;
        let backend = RarBackend::discover_decoder(format != Format::Rar)
            .ok_or_else(|| problem(Issue::BackendUnavailable, "archive sandbox is unavailable"))?;
        Self::scan_with(backend, path, scratch, limits, password, cancel)
    }

    fn scan_with(
        backend: RarBackend,
        path: &Path,
        scratch: &Path,
        limits: Limits,
        password: Option<&SessionPassword>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        limits.validate()?;
        cancel.check()?;
        absolute_path(scratch)?;
        let scratch_origin = RootIdentity::capture(scratch)?;
        let source = Source::open(path, limits)?;
        let room = Room::new(scratch, &scratch_origin)?;
        let (tree, output) = source.decode(&backend, &room.dir, None, password, cancel)?;
        let index = catalog::read(&output, limits, cancel)?;
        source.recheck(&tree, cancel)?;
        Ok(Self {
            source,
            scratch: scratch.into(),
            scratch_origin,
            tree,
            index,
            backend,
        })
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn input_bytes(&self) -> u64 {
        self.tree.bytes
    }

    /// Estimate for all drafts, including source volume stamps and digests.
    pub fn retained_bytes(&self) -> usize {
        self.index.retained_bytes()
            + self.tree.items.capacity() * std::mem::size_of::<crate::tree::Item>()
            + self
                .tree
                .items
                .iter()
                .map(|v| v.path.capacity())
                .sum::<usize>()
            + self.source.directory.capacity()
            + self.source.selected.capacity()
            + self.scratch.capacity()
    }

    pub fn matches(&self, directory: &RootIdentity, file: &Stamp) -> bool {
        self.source.origin == *directory
            && self.tree.items.iter().any(|item| {
                item.path.as_os_str() == self.source.selected && item.stamp == Some(*file)
            })
    }

    pub fn sources(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.tree
            .items
            .iter()
            .map(|item| self.source.directory.join(&item.path))
    }

    /// Cheap per-file check after a complete verification. Reopen the same
    /// volume group and compare stamps without re-reading the payload.
    pub fn recheck(&self, cancel: &Cancellation) -> Result<()> {
        self.source.recheck(&self.tree, cancel).map(|_| ())
    }

    pub fn verify(&self, cancel: &Cancellation) -> Result<()> {
        self.recheck(cancel)?;
        if self.source.read(None, cancel)? != self.tree {
            return Err(changed());
        }
        self.recheck(cancel)
    }

    pub fn extract(
        &self,
        parent: Option<MemberId>,
        ids: &[MemberId],
        password: Option<&SessionPassword>,
        cancel: &Cancellation,
    ) -> Result<Selection> {
        cancel.check()?;
        let plan = Plan::new(&self.index, parent, ids, cancel)?;
        self.source.recheck(&self.tree, cancel)?;
        let room = Room::new(&self.scratch, &self.scratch_origin)?;
        // Input copies and selected output coexist during extraction.
        // Continue checking real filesystem free space as data is written.
        let mut pending = ids.to_vec();
        let mut peak = self.input_bytes();
        while let Some(id) = pending.pop() {
            cancel.check()?;
            if let Some(bytes) = self.index.member(id)?.bytes {
                peak = peak.saturating_add(bytes);
            } else {
                pending.extend(self.index.children(Some(id))?.iter().map(|m| m.id));
            }
        }
        check_space(&room.dir, peak, self.source.limits.keep_free_bytes)?;
        let (_, output) = self.source.decode(
            &self.backend,
            &room.dir,
            Some((&self.tree, &plan)),
            password,
            cancel,
        )?;
        let root = RootIdentity::from_dir(&output)?;
        let folder = Folder::scan(
            &self.scratch.join(&room.name).join("output"),
            &root,
            self.source.limits,
            cancel,
        )?;
        let ids = plan.check(&self.index, parent, folder.index(), cancel)?;
        self.source.recheck(&self.tree, cancel)?;
        Ok(Selection {
            folder,
            ids,
            _room: room,
        })
    }
}

impl Source {
    fn decode(
        &self,
        backend: &RarBackend,
        room: &Dir,
        selection: Option<(&Tree, &Plan)>,
        password: Option<&SessionPassword>,
        cancel: &Cancellation,
    ) -> Result<(Tree, Dir)> {
        let input = room.mkdir(OsStr::new("input"), 0o700)?;
        let output = room.mkdir(OsStr::new("output"), 0o700)?;
        let tree = self.read(Some(&input), cancel)?;
        let slots = self.recheck(&tree, cancel)?;
        let first = slots.first().ok_or_else(invalid)?;
        if let Some((expected, plan)) = selection {
            if expected != &tree {
                return Err(changed());
            }
            plan.write(&input)?;
        }
        let reserve = if selection.is_none() {
            catalog::max_bytes(self.limits)
        } else {
            1
        };
        check_space(room, reserve, self.limits.keep_free_bytes)?;
        let watch = (slots.len() > 1)
            .then(|| rar::ReadVolumes::watch(&input))
            .transpose()?;
        let options = WorkOptions {
            limits: self.limits,
            ..Default::default()
        };
        rar::run_decoder(
            backend,
            &input,
            &output,
            first,
            &options,
            cancel,
            rar::Decoder::Patch(password),
        )
        .map_err(|e| match crate::issue(&e) {
            Issue::NeedPassword => e.context(PasswordError::Required),
            Issue::BadPassword => e.context(PasswordError::Incorrect),
            _ => e,
        })?;
        if let Some(watch) = watch {
            let read = watch.finish()?;
            if !slots.iter().all(|name| read.contains(name)) {
                return Err(invalid());
            }
        }
        remove_child(room, OsStr::new("input"), 1)?;
        cancel.check()?;
        Ok((tree, output))
    }
}
